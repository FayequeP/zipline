use crate::{
    activity_log::{ActivityLog, Answer, Entry},
    correction::{self, CorrectionEnd, CorrectionLine, Hints, QUICK_COMMAND},
    demo_note::DemoNote,
    guide::Tour,
    instance::Instance,
    jobs::JobEnd,
    listen::{HandsFree, Heard},
    live::{self, TargetWindow},
    models_window,
    open_mic::{self, OpenMic, ReplyMute},
    planner,
    push_to_talk::{DoubleTap, Event, Status},
    reply_speech::{self, ReplyVoice, SpeakSetting, SpeakingWindow},
    safety_controls::{
        CONFIRM_TIMEOUT, PAUSED_HINT, PauseHold, StopCheck, TaskControls,
        native::{self as safety, SafetyControls},
    },
    settings::Settings,
    shell::{self, ConfirmationDetail, PendingClarification},
    skills::{self as saved, MenuChoice},
    skills_confirm::SavedStepQuestion,
    voice::{self, Finished, HoldMode, Job, JobEvent, JobNotify, Request, UpdateKind, Worker},
    wizard::{
        self, DemoState, LaunchOptions, MicTestOutcome, PracticeState, VoiceDownloadState,
        WizardState, WizardStep,
    },
    wolf,
};
use howlpc::{
    actions::{FixtureExecutor, contract::Operation},
    core::contract::{SplitScope, StepOutcome},
    llm::server::SharedModel,
    overlay::{
        WindowsOverlay,
        contract::{GuideStep, Hint, HintKind, Overlay, TargetRect, WolfState},
    },
    uia::{
        FixtureUi,
        contract::{Bounds, Element, ElementRef, Role, Snapshot, TreeQuality},
    },
    verification::contract::Verification,
    voice::{
        handsfree::Mode as ListenMode,
        mic_check::{MicStatus, SPEECH_LEVEL_THRESHOLD},
        setup::{
            self, DownloadProgress, SetupError, VoiceInstallStatus, VoicePaths, default_voice_root,
            detect_configured_voice_install,
        },
        windows::{listen_until_released, probe_microphone, test_microphone_levels},
    },
};
use std::{
    cell::RefCell,
    env,
    mem::size_of,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicIsize, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{COLORREF, E_FAIL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateFontW,
            DEFAULT_CHARSET, DEFAULT_PITCH, DeleteObject, FW_NORMAL, FW_SEMIBOLD, GetSysColor,
            GetSysColorBrush, HDC, HFONT, OUT_DEFAULT_PRECIS, SetBkColor, SetTextColor,
        },
        System::{LibraryLoader::GetModuleHandleW, SystemInformation::GetTickCount},
        UI::{
            Controls::{
                EM_LIMITTEXT, EM_SETSEL, ICC_PROGRESS_CLASS, INITCOMMONCONTROLSEX,
                InitCommonControlsEx, PBM_SETPOS, PBM_SETRANGE32, PROGRESS_CLASSW,
            },
            HiDpi::GetDpiForSystem,
            Input::KeyboardAndMouse::{
                EnableWindow, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, SetFocus,
                UnregisterHotKey, VK_ESCAPE, VK_SPACE,
            },
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIIF_WARNING,
                NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT, NOTIFYICON_VERSION_4,
                NOTIFYICONDATAW, Shell_NotifyIconW, ShellExecuteW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{Error, HSTRING, PCWSTR, Result, w},
};

const INSTANCE_NAME: &str = "Local\\HowlPC.Tray";
const CLASS: PCWSTR = w!("HowlPCTrayInstanceWindow");
const COMMAND_TITLE: PCWSTR = w!("Howl");
const WIZARD_TITLE: PCWSTR = w!("Howl · First-run setup");
const STARTUP_TIMEOUT: Duration = Duration::from_secs(2);
const STARTUP_POLL: Duration = Duration::from_millis(25);
const MIC_TEST_DURATION: Duration = Duration::from_secs(5);
const TRAY_CALLBACK: u32 = WM_APP + 1;
const TRAY_EVENT: u32 = WM_APP + 2;
const CONTROL_EVENT: u32 = WM_APP + 3;
const RESTORE_TRAY: u32 = WM_APP + 4;
/// A Howl Jr background job has news; the events wait in `App::job_rx`.
const JOB_EVENT: u32 = WM_APP + 5;
const WORKER_EVENT: u32 = WM_APP + 6;
const STOP_EVENT: u32 = WM_APP + 7;
const HOTKEY: i32 = 1;
const STOP_WHILE_HELD_HOTKEY: i32 = 3;
/// A press of the shortcut released within this time opens the typed box instead of
/// being treated as push to talk.
const TAP_LIMIT: Duration = Duration::from_millis(350);
/// How often the tray looks at the open microphone when no command runs. The listener
/// thread hears a stop phrase itself, so this only picks up its reports.
const OPEN_MIC_POLL_MS: u32 = 250;
/// Shown while the hands-free microphone is open and nothing else is.
const OPEN_MIC_HINT: &str = "Mic open (hands-free). Speak, or press Esc twice to close it.";

/// What the listener hears: only a running command can hear a stop, and only an idle
/// open microphone hears instructions. Push-to-talk listening is neither, so saying
/// "stop" while holding the shortcut is still just an instruction.
fn listening_mode(working: bool, asking: bool, mic_open: bool) -> ListenMode {
    if working || asking {
        ListenMode::Stop
    } else if mic_open {
        ListenMode::Open
    } else {
        ListenMode::Off
    }
}

const STILL_WORKING: &str = "Still working on the last command. Press Esc twice to stop it.";
const CORRECTION_PROMPT: &str =
    "Type a correction for the running task, then press Enter. Esc closes this box.";
const LISTENING_FOR_CORRECTION: &str = "Listening for a correction...";
const TYPING_PROMPT: &str = "Type what to do, then press Enter. Esc closes this box.";
const VOICE_TIMER: usize = 1;
const SPEECH_TIMER: usize = 2;
/// The result hint's deadline, kept apart from the voice polling and the reply's
/// window so a hide never stops either from being polled.
const HINT_TIMER: usize = 3;
/// The reply mute's own short poll: a reply's end must be noticed within it, not
/// when the 8 s Esc-twice window fires.
const MUTE_TIMER: usize = 4;
const SETTINGS: usize = 102;
const OPEN: usize = 104;
const EXIT: usize = 105;
const TALK: usize = 106;
const SETUP: usize = 107;
const WINDOW_CLOSED: usize = 108;
const RUN: usize = 110;
const STOP: usize = 111;
const ACTIVITY_LOG: usize = 112;
const CLEAR_LOG: usize = 113;
const PREVIEW_FIRST: usize = 114;
const RUN_BACKGROUND: usize = 116;
const STOP_JOB: usize = 117;
const DRIVE_MODE: usize = 115;
const SPEAK_REPLIES: usize = 120;
const OPEN_MIC: usize = 135;
const WIZ_PRIMARY: usize = 201;
const WIZ_SECONDARY: usize = 202;
const WIZ_SETTINGS: usize = 203;
const WIZ_BACK: usize = 204;
const WIZ_SKIP: usize = 205;
const WIZ_NEXT: usize = 206;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const SS_ICON: u32 = 0x03;
const SS_REALSIZECONTROL: u32 = 0x40;
const FRAME: WINDOW_STYLE = WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0);
const FRAME_EX: WINDOW_EX_STYLE = WS_EX_TOOLWINDOW;
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

enum WorkerEvent {
    /// A correction capture ended and what came of it.
    CorrectionFinished(CorrectionEnd),
    DownloadProgress(DownloadProgress),
    DownloadFinished(std::result::Result<VoicePaths, SetupError>),
    MicLevel(u8),
    MicFinished(std::result::Result<u8, MicStatus>),
    PracticeStarted,
    PracticePartial(String),
    PracticeFinished(std::result::Result<Option<String>, String>),
}

/// Shows a notice about a correction as the overlay's hint, where the user sees it
/// even while the command window is hidden.
struct TrayHints<'a> {
    app: &'a mut App,
}

impl Hints for TrayHints<'_> {
    fn hint(&mut self, text: &str, hide: Option<Duration>) {
        self.app.show_hint(text, hide);
    }
}

/// A push-to-talk capture for a correction, from the press until it is let go.
struct CorrectionCapture {
    pressed_at: Instant,
    /// Set when the shortcut is let go.
    release: Arc<AtomicBool>,
    /// Set when the capture is no longer wanted, such as after Stop.
    cancel: Arc<AtomicBool>,
}

pub fn run() {
    let launch = wizard::parse_tray_args(env::args().skip(1));
    // All handles and the message pump belong to this thread.
    unsafe {
        if let Err(error) = start(launch) {
            let text = wide(&format!("Howl could not run the tray app.\r\n\r\n{error}"));
            MessageBoxW(
                None,
                PCWSTR(text.as_ptr()),
                w!("Howl"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

fn start(launch: LaunchOptions) -> Result<()> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Some(_instance) = Instance::claim(INSTANCE_NAME)? {
            if let Err(problem) = howlpc::migrate::from_zipline() {
                let text = wide(&format!(
                    "Howl could not move all of your settings and data from Zipline, its former name.\r\n\r\n{problem}\r\n\r\nClose any program using those files. Howl tries again the next time it starts."
                ));
                unsafe {
                    MessageBoxW(
                        None,
                        PCWSTR(text.as_ptr()),
                        w!("Howl"),
                        MB_OK | MB_ICONWARNING,
                    );
                }
            }
            unsafe {
                let _ = SetProcessDPIAware();
                let icc = INITCOMMONCONTROLSEX {
                    dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                    dwICC: ICC_PROGRESS_CLASS,
                };
                let _ = InitCommonControlsEx(&icc);
                return App::new(launch).and_then(|app| app.pump());
            }
        }
        if activate_running_instance(launch.open_setup, launch.setup_step) {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(STARTUP_POLL.min(remaining));
    }
}

fn encode_setup_step(step: Option<WizardStep>) -> isize {
    step.map_or(0, |step| (step as isize) + 1)
}

fn decode_setup_step(param: isize) -> Option<WizardStep> {
    usize::try_from(param)
        .ok()
        .and_then(WizardStep::from_one_based)
}

fn activate_running_instance(open_setup: bool, setup_step: Option<WizardStep>) -> bool {
    unsafe {
        let Ok(window) = FindWindowW(CLASS, COMMAND_TITLE) else {
            return false;
        };
        let mut pid = 0;
        if GetWindowThreadProcessId(window, Some(&mut pid)) == 0 {
            return false;
        }
        let popup = GetLastActivePopup(window);
        if !open_setup
            && popup != window
            && IsWindowVisible(popup).as_bool()
            && SetForegroundWindow(popup).as_bool()
        {
            return true;
        }
        let _ = AllowSetForegroundWindow(pid);
        let event = if open_setup { SETUP } else { OPEN };
        let param = if open_setup {
            encode_setup_step(setup_step)
        } else {
            0
        };
        PostMessageW(Some(window), CONTROL_EVENT, WPARAM(event), LPARAM(param)).is_ok()
    }
}

struct WizardUi {
    window: HWND,
    badge: HWND,
    heading: HWND,
    body: HWND,
    primary: HWND,
    secondary: HWND,
    settings_link: HWND,
    progress: HWND,
    status: HWND,
    back: HWND,
    skip: HWND,
    next: HWND,
    layout: Layout,
}

struct App {
    command: HWND,
    wizard_ui: WizardUi,
    target_label: HWND,
    command_edit: HWND,
    talk_button: HWND,
    result: HWND,
    first_run_marker: Option<PathBuf>,
    voice_root: Option<PathBuf>,
    wizard: RefCell<WizardState>,
    mic_cancel: RefCell<Arc<AtomicBool>>,
    voice_release: RefCell<Arc<AtomicBool>>,
    voice_cancel: RefCell<Arc<AtomicBool>>,
    worker_tx: Sender<WorkerEvent>,
    worker_rx: Receiver<WorkerEvent>,
    /// News from the Howl Jr background job, read on the tray's own loop.
    job_tx: Sender<JobEvent>,
    job_rx: Receiver<JobEvent>,
    tray: NOTIFYICONDATAW,
    hotkey: bool,
    voice: Option<Worker>,
    overlay: Option<WindowsOverlay>,
    voice_status: Status,
    voice_hint_detail: Option<String>,
    hint_target: Option<TargetRect>,
    /// A guide answer's steps, annotated around `hint_target`.
    hint_tour: Option<Tour>,
    /// The wolf for a request that stopped for input: how it ended, or Asking while
    /// the confirmation box is open.
    ended_wolf: WolfState,
    hide_hint_at: Option<Instant>,
    target: Option<TargetWindow>,
    pending_clarification: Option<(isize, PendingClarification)>,
    /// The planner's open question.
    question: OpenQuestion,
    /// The request whose updates are shown. Updates from any other request are dropped.
    active_request: u64,
    last_request: u64,
    /// When the shortcut went down, until it is known to be a tap or a hold.
    shortcut_pressed_at: Option<Instant>,
    /// Why speech could not be captured, held back until the press is known to be a hold.
    voice_note: Option<String>,
    /// The command that is running or just finished was typed.
    typed: bool,
    /// The correction line of the request running now, shared with its task.
    corrections: CorrectionLine,
    /// The command box is open to type a correction to the running task.
    correcting: bool,
    /// The pause the correction box took when it opened, which alone it resumes.
    pause_hold: PauseHold,
    /// A push-to-talk capture for a correction, from the press until it is let go.
    correction_capture: Option<CorrectionCapture>,
    stop_keys: Option<StopKeys>,
    /// A finished command's step question is open, so Stop still applies to it.
    asking: bool,
    /// Pause and log state shared with the command thread.
    controls: Arc<TaskControls>,
    /// The local model, warmed up at start and kept for the command thread.
    local: SharedModel,
    /// The Stop bar and the input hooks that pause a command.
    safety: SafetyControls,
    /// The wolf a running saved-task replay asked for, such as Asking while its
    /// confirmation box is open; shown instead of the status's wolf.
    wolf: Option<WolfState>,
    /// The saved task names in the tray menu that is open.
    menu_tasks: Vec<String>,
    /// "Preview first" in the tray menu: every request runs in preview, each step
    /// waiting for Go, Skip or Stop.
    preview_first: bool,
    /// "Drive mode" in the tray menu: commands type text in front, one character at a
    /// time. Off at every start.
    drive_mode: bool,
    /// The "Hands-free mic" setting and the microphone it opens on a tap.
    mic: OpenMic,
    /// The saved settings, so a change to them is written back.
    settings: Settings,
    /// The thread that listens while the open microphone is on or a command runs.
    hands_free: Option<HandsFree>,
    /// Spoken replies, off unless the user turned them on in the tray menu.
    speech: ReplyVoice,
    /// Whether a reply may still be playing, so Esc twice stays watched.
    speech_window: SpeakingWindow,
    /// The Howl Jr job the open tray menu lists, which its Stop item stops.
    menu_job: Option<u64>,
    /// What the microphone must not hear: Howl's own reply, until it really ends.
    reply_mute: ReplyMute,
    /// Where the spoken-replies switch is saved.
    speak_setting: SpeakSetting,
    /// The last request ran in preview, so its approval or answer runs in preview too.
    last_preview: bool,
    /// The Try it demo's scratch note, open from Run demo until the user leaves the step.
    demo_note: Option<DemoNote>,
    /// The request running the Try it demo; 0 when none is.
    demo_request: u64,
    _fonts: Fonts,
}

impl App {
    unsafe fn new(launch: LaunchOptions) -> Result<Self> {
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let icon = match wolf::load_icon(
                wolf::tray_icon_name(wolf::light_taskbar()),
                GetSystemMetrics(SM_CXSMICON),
            ) {
                Some(icon) => icon,
                None => LoadIconW(None, IDI_APPLICATION)?,
            };
            let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
            let window_class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                hIcon: icon,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hbrBackground: GetSysColorBrush(COLOR_WINDOW),
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassW(&window_class) == 0 {
                return Err(Error::from_thread());
            }

            let layout = Layout {
                instance,
                dpi: GetDpiForSystem() as i32,
            };
            let fonts = Fonts {
                body: layout.font(15, FW_NORMAL.0 as i32),
                subheading: layout.font(15, FW_SEMIBOLD.0 as i32),
                heading: layout.font(25, FW_SEMIBOLD.0 as i32),
            };
            let (command, wizard_win) = (
                layout.window(COMMAND_TITLE, 520, 298)?,
                layout.window(WIZARD_TITLE, 560, 398)?,
            );
            let controls = Arc::new(TaskControls::new(ActivityLog::new(
                ActivityLog::default_path(),
            )));
            let speak_setting = SpeakSetting::default_location();
            let speech =
                ReplyVoice::new(speak_setting.load(), howlpc::voice::windows::Speech::new());
            let local = SharedModel::default();
            planner::warm_up(&local);
            let hotkey = RegisterHotKey(
                Some(command),
                HOTKEY,
                MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                VK_SPACE.0.into(),
            )
            .is_ok();

            layout.label(command, w!("Howl"), [24, 16, 472, 34], fonts.heading)?;
            let target_label = layout.label(
                command,
                w!("Target: active desktop window"),
                [24, 54, 472, 22],
                fonts.body,
            )?;
            let command_edit = layout.control(
                command,
                w!("EDIT"),
                w!(""),
                WS_EX_CLIENTEDGE,
                WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                [24, 84, 372, 30],
                0,
                fonts.body,
            )?;
            SendMessageW(command_edit, EM_LIMITTEXT, Some(WPARAM(512)), None);
            layout.button(
                command,
                w!("&Run"),
                [404, 84, 92, 30],
                RUN,
                fonts.body,
                true,
            )?;
            let talk_button = layout.button(
                command,
                w!("&Push to talk (hold Ctrl+Alt+Space)"),
                [24, 124, 472, 30],
                TALK,
                fonts.body,
                false,
            )?;
            let result = layout.label(
                command,
                PCWSTR(wide(TYPING_PROMPT).as_ptr()),
                [24, 164, 472, 60],
                fonts.body,
            )?;
            let shortcut = if hotkey {
                w!("Ctrl+Alt+Space: tap to type, hold to talk. Esc twice stops a command.")
            } else {
                w!("Shortcut unavailable. Open Howl from the tray icon.")
            };
            layout.label(command, shortcut, [24, 230, 472, 21], fonts.body)?;
            layout.button(
                command,
                w!("Run in &background"),
                [24, 258, 228, 28],
                RUN_BACKGROUND,
                fonts.body,
                false,
            )?;
            layout.button(
                command,
                w!("&Setup guide"),
                [260, 258, 98, 28],
                SETUP,
                fonts.body,
                false,
            )?;
            layout.button(
                command,
                w!("&Models..."),
                [366, 258, 130, 28],
                SETTINGS,
                fonts.body,
                false,
            )?;

            // First-run setup wizard controls
            let wiz_badge = layout.label(wizard_win, w!(""), wizard::BADGE, fonts.subheading)?;
            let wiz_heading = layout.label(wizard_win, w!(""), wizard::HEADING, fonts.heading)?;
            let wiz_wolf_art = layout.control(
                wizard_win,
                w!("STATIC"),
                w!(""),
                WINDOW_EX_STYLE(0),
                WINDOW_STYLE(SS_ICON | SS_REALSIZECONTROL),
                wizard::WOLF_ART,
                0,
                fonts.body,
            )?;
            match wolf::load_icon(wizard::WOLF_ART_FILE, layout.scale(wizard::WOLF_ART[2])) {
                Some(art) => {
                    SendMessageW(
                        wiz_wolf_art,
                        STM_SETICON,
                        Some(WPARAM(art.0 as usize)),
                        None,
                    );
                }
                None => {
                    let _ = ShowWindow(wiz_wolf_art, SW_HIDE);
                }
            }
            let wiz_body = layout.label(wizard_win, w!(""), [24, 80, 512, 118], fonts.body)?;
            let wiz_primary = layout.button(
                wizard_win,
                w!("&Download free voice model (~54 MB)"),
                [24, 206, 248, 30],
                WIZ_PRIMARY,
                fonts.body,
                false,
            )?;
            let wiz_secondary = layout.button(
                wizard_win,
                w!("&Check again"),
                [282, 206, 112, 30],
                WIZ_SECONDARY,
                fonts.body,
                false,
            )?;
            let wiz_settings = layout.button(
                wizard_win,
                w!("Open Settings"),
                [404, 206, 132, 30],
                WIZ_SETTINGS,
                fonts.body,
                false,
            )?;
            let wiz_progress = layout.control(
                wizard_win,
                PROGRESS_CLASSW,
                w!(""),
                WINDOW_EX_STYLE(0),
                WINDOW_STYLE(0),
                [24, 246, 512, 18],
                0,
                fonts.body,
            )?;
            SendMessageW(
                wiz_progress,
                PBM_SETRANGE32,
                Some(WPARAM(0)),
                Some(LPARAM(100)),
            );
            let wiz_status = layout.label(wizard_win, w!(""), [24, 274, 512, 64], fonts.body)?;
            let wiz_back = layout.button(
                wizard_win,
                w!("&Back"),
                [24, 348, 86, 30],
                WIZ_BACK,
                fonts.body,
                false,
            )?;
            let wiz_skip = layout.button(
                wizard_win,
                w!("&Skip setup"),
                [326, 348, 98, 30],
                WIZ_SKIP,
                fonts.body,
                false,
            )?;
            let wiz_next = layout.button(
                wizard_win,
                w!("&Next"),
                [434, 348, 102, 30],
                WIZ_NEXT,
                fonts.body,
                true,
            )?;

            let wizard_ui = WizardUi {
                window: wizard_win,
                badge: wiz_badge,
                heading: wiz_heading,
                body: wiz_body,
                primary: wiz_primary,
                secondary: wiz_secondary,
                settings_link: wiz_settings,
                progress: wiz_progress,
                status: wiz_status,
                back: wiz_back,
                skip: wiz_skip,
                next: wiz_next,
                layout,
            };

            let settings = Settings::load();
            let mic = OpenMic::new(settings.hands_free);
            let mut tray = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: command,
                uID: 1,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
                uCallbackMessage: TRAY_CALLBACK,
                hIcon: icon,
                ..Default::default()
            };
            let tooltip = wide(mic.tooltip(hotkey));
            tray.szTip[..tooltip.len()].copy_from_slice(&tooltip);
            tray.Anonymous.uVersion = NOTIFYICON_VERSION_4;

            let voice_root = default_voice_root();
            let voice_status = detect_configured_voice_install(voice_root.as_deref());
            let mic_status = probe_microphone();
            let mut wizard_state = WizardState::new(voice_status, mic_status);
            if let Some(step) = launch.setup_step {
                wizard_state.step = step;
            }
            let first_run_marker = wizard::first_run_marker_path();
            let (worker_tx, worker_rx) = mpsc::channel();
            let (job_tx, job_rx) = mpsc::channel();

            let mut app = Self {
                command,
                wizard_ui,
                target_label,
                command_edit,
                talk_button,
                result,
                tray,
                hotkey,
                voice: None,
                overlay: None,
                voice_status: Status::default(),
                voice_hint_detail: None,
                hint_target: None,
                hint_tour: None,
                ended_wolf: WolfState::Idle,
                hide_hint_at: None,
                target: None,
                pending_clarification: None,
                question: OpenQuestion::default(),
                active_request: 0,
                last_request: 0,
                shortcut_pressed_at: None,
                voice_note: None,
                typed: false,
                corrections: CorrectionLine::default(),
                correcting: false,
                pause_hold: PauseHold::default(),
                correction_capture: None,
                stop_keys: None,
                menu_job: None,
                asking: false,
                safety: SafetyControls::new(command, STOP_EVENT, controls.clone()),
                controls,
                local,
                wolf: None,
                menu_tasks: Vec::new(),
                preview_first: false,
                drive_mode: false,
                mic,
                settings,
                hands_free: None,
                speech,
                speech_window: SpeakingWindow::default(),
                reply_mute: ReplyMute::default(),
                speak_setting,
                last_preview: false,
                demo_note: None,
                demo_request: 0,
                _fonts: fonts,
                first_run_marker,
                voice_root,
                wizard: RefCell::new(wizard_state),
                mic_cancel: RefCell::new(Arc::new(AtomicBool::new(false))),
                voice_release: RefCell::new(Arc::new(AtomicBool::new(false))),
                voice_cancel: RefCell::new(Arc::new(AtomicBool::new(false))),
                worker_tx,
                worker_rx,
                job_tx,
                job_rx,
            };
            if !app.add_tray() {
                return Err(Error::new(
                    E_FAIL,
                    "Could not add the notification area icon.",
                ));
            }
            app.render_wizard();
            if launch.open_setup || wizard::is_first_run(app.first_run_marker.as_deref()) {
                app.open_wizard(launch.setup_step);
            }
            Ok(app)
        }
    }

    unsafe fn add_tray(&self) -> bool {
        unsafe {
            Shell_NotifyIconW(NIM_ADD, &self.tray).as_bool()
                && Shell_NotifyIconW(NIM_SETVERSION, &self.tray).as_bool()
        }
    }

    unsafe fn pump(mut self) -> Result<()> {
        unsafe {
            let mut msg = MSG::default();
            loop {
                match GetMessageW(&mut msg, None, 0, 0).0 {
                    -1 => return Err(Error::from_thread()),
                    0 => return Ok(()),
                    _ => {}
                }
                match msg.message {
                    WM_HOTKEY if msg.hwnd == self.command && msg.wParam.0 == HOTKEY as usize => {
                        self.start_voice(HoldMode::Hotkey);
                    }
                    WM_TIMER if msg.hwnd == self.command && msg.wParam.0 == VOICE_TIMER => {
                        self.poll_voice();
                    }
                    WM_TIMER if msg.hwnd == self.command && msg.wParam.0 == SPEECH_TIMER => {
                        self.poll_speech_window();
                    }
                    WM_TIMER if msg.hwnd == self.command && msg.wParam.0 == HINT_TIMER => {
                        self.hide_hint();
                    }
                    WM_TIMER if msg.hwnd == self.command && msg.wParam.0 == MUTE_TIMER => {
                        self.poll_reply_mute();
                    }
                    TRAY_EVENT if msg.hwnd == self.command => {
                        match (msg.lParam.0 as u32) & 0xffff {
                            NIN_SELECT | NIN_KEYSELECT => self.open_command(),
                            WM_CONTEXTMENU => {
                                let xy = msg.wParam.0;
                                self.menu(POINT {
                                    x: xy as i16 as i32,
                                    y: (xy >> 16) as i16 as i32,
                                })?;
                            }
                            _ => {}
                        }
                    }
                    RESTORE_TRAY if msg.hwnd == self.command => {
                        self.add_tray();
                    }
                    WORKER_EVENT => self.drain_worker_events(),
                    // Read below, with any event a box's own loop woke for.
                    JOB_EVENT => {}
                    CONTROL_EVENT => self.control_event(msg.wParam.0, msg.lParam.0),
                    _ if self.keyboard(&msg) => {}
                    _ => {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                self.show_safety_changes();
                self.drain_job_events();
            }
        }
    }

    fn capture_target(&mut self) -> Option<TargetWindow> {
        let fresh = live::find_target_window(std::process::id());
        if let Some(target) = fresh {
            if self
                .pending_clarification
                .as_ref()
                .is_some_and(|(hwnd, _)| *hwnd != target.hwnd)
            {
                self.pending_clarification = None;
            }
            self.target = Some(target.clone());
            self.update_target_label();
            return Some(target);
        }
        if let Some(existing) = &mut self.target
            && existing.is_alive()
        {
            existing.title = existing.refreshed_title();
            let target = existing.clone();
            self.update_target_label();
            return Some(target);
        }
        self.target = None;
        self.pending_clarification = None;
        self.update_target_label();
        None
    }

    /// The window the user was in: the one captured when they opened the typed box or the
    /// tray menu, if it is still open, or else the app window in front now.
    fn user_window(&mut self) -> Option<TargetWindow> {
        self.target
            .clone()
            .filter(TargetWindow::is_alive)
            .or_else(|| self.capture_target())
    }

    fn update_target_label(&self) {
        let text = match &self.target {
            Some(target) => format!("Target: {}", target.title),
            None => "Target: none. Howl can open an app for you.".into(),
        };
        unsafe { set_text(self.target_label, &text) };
    }

    fn pending_for(&self, hwnd: isize) -> Option<PendingClarification> {
        pending_for(self.pending_clarification.as_ref(), hwnd)
    }

    /// Give the worker a new request and make it the one whose updates are shown.
    fn send(&mut self, target: Option<TargetWindow>, job: Job) -> bool {
        // A hint left over from the last command no longer hides on its old deadline.
        self.hide_hint_at = None;
        if self.voice.is_none() {
            self.voice =
                Worker::new(self.controls.clone(), self.local.clone(), self.job_notify()).ok();
        }
        if let Some(voice) = &self.voice {
            voice.clear_early(self.active_request);
        }
        self.last_request += 1;
        self.active_request = self.last_request;
        // Each request has its own line, so a correction never runs with the next one.
        self.corrections = CorrectionLine::default();
        self.controls
            .active
            .store(self.active_request, Ordering::SeqCst);
        let pending = target
            .as_ref()
            .and_then(|target| self.pending_for(target.hwnd));
        let answer = self
            .question
            .take_for(target.as_ref(), matches!(job, Job::Listen(_)));
        let follows_up = pending.is_some() || answer || matches!(job, Job::Approved(_));
        let preview =
            matches!(job, Job::Demo) || self.preview_first || (self.last_preview && follows_up);
        let timer = unsafe { SetTimer(Some(self.command), VOICE_TIMER, 15, None) } != 0;
        timer
            && self.voice.as_ref().is_some_and(|worker| {
                worker.start(Request {
                    id: self.active_request,
                    corrections: self.corrections.clone(),
                    target,
                    pending,
                    answer,
                    preview,
                    drive: self.drive_mode,
                    job,
                })
            })
    }

    /// Stop following the active request and make sure it runs nothing further.
    fn abandon_request(&mut self) {
        if let Some(voice) = &self.voice {
            voice.stop(self.active_request);
            voice.clear_early(self.active_request);
        }
        self.corrections.end();
        self.active_request = 0;
        self.shortcut_pressed_at = None;
        self.voice_note = None;
    }

    fn clear_hint(&mut self) {
        self.hush();
        self.wolf = None;
        self.hide_hint_at = None;
        self.voice_hint_detail = None;
        self.hint_target = None;
        self.hint_tour = None;
    }

    /// The tray menu's "Speak replies": turn spoken replies on or off and remember it.
    /// Turning them on says so; turning them off stops the reply being spoken.
    fn toggle_speak_replies(&mut self) {
        let on = !self.speech.enabled();
        let _ = self.speak_setting.save(on);
        if on {
            self.speech.set_enabled(true);
            self.say(reply_speech::REPLIES_ON);
        } else {
            self.speech.switched_off(&mut self.speech_window);
            // The cut audio still rings in the room: mute for its tail too.
            self.silence_reply_mute();
            let _ = unsafe { KillTimer(Some(self.command), SPEECH_TIMER) };
            self.render_voice_status();
        }
    }

    /// Say one fixed sentence and keep the Esc-twice watch on for as long as it may
    /// play. A reply is never spoken when the user turned spoken replies off.
    fn say(&mut self, text: &'static str) {
        if !self.speech.enabled() {
            return;
        }
        self.begin_reply();
        self.speech.reply(text);
        self.watch_speech();
    }

    /// Stop the reply being spoken and release the Esc-twice watch it armed.
    fn hush(&mut self) {
        self.speech.stop();
        self.speech_window.silenced();
        self.silence_reply_mute();
        let _ = unsafe { KillTimer(Some(self.command), SPEECH_TIMER) };
    }

    /// Keep Esc twice watched for as long as a reply may play, with a timer to release
    /// it. Does nothing while spoken replies are off.
    fn watch_speech(&mut self) {
        if !self.speech.enabled() {
            return;
        }
        let now = Instant::now();
        self.speech_window.started(now, true);
        self.set_stop_keys(true);
        if let Some(left) = self.speech_window.left(now) {
            let _ = unsafe {
                SetTimer(
                    Some(self.command),
                    SPEECH_TIMER,
                    u32::try_from(left.as_millis()).unwrap_or(u32::MAX).max(1),
                    None,
                )
            };
        }
    }

    /// Start the mute for a reply that is about to be spoken, and its short poll.
    fn begin_reply(&mut self) {
        if let Some(after) = open_mic::reply_started(&mut self.reply_mute, Instant::now()) {
            self.arm_mute_timer(after);
        }
    }

    /// A reply was silenced: keep its tail muted and the poll running until it is over.
    fn silence_reply_mute(&mut self) {
        let now = Instant::now();
        self.reply_mute.silenced(now);
        self.poll_mute_timer(now);
    }

    fn arm_mute_timer(&mut self, after: Duration) {
        let _ = unsafe {
            SetTimer(
                Some(self.command),
                MUTE_TIMER,
                u32::try_from(after.as_millis()).unwrap_or(u32::MAX).max(1),
                None,
            )
        };
    }

    /// The mute poll fired: ask the voice whether the reply is over, and keep asking
    /// while it or its tail may still play.
    fn poll_reply_mute(&mut self) {
        let now = Instant::now();
        self.reply_mute.poll(now, self.speech.speaking());
        self.poll_mute_timer(now);
    }

    /// Keep the poll armed while the reply or its tail may still play, and stop it
    /// when nothing is left.
    fn poll_mute_timer(&mut self, now: Instant) {
        match self.reply_mute.poll_in(now) {
            Some(after) => self.arm_mute_timer(after),
            None => {
                let _ = unsafe { KillTimer(Some(self.command), MUTE_TIMER) };
            }
        }
    }

    /// The reply window ran out: release the Esc-twice watch if nothing re-armed it.
    fn poll_speech_window(&mut self) {
        let now = Instant::now();
        if let Some(left) = self.speech_window.left(now) {
            // The timer fired a little early: wait out what is left.
            let _ = unsafe {
                SetTimer(
                    Some(self.command),
                    SPEECH_TIMER,
                    u32::try_from(left.as_millis()).unwrap_or(u32::MAX).max(1),
                    None,
                )
            };
            return;
        }
        self.speech_window.silenced();
        let _ = unsafe { KillTimer(Some(self.command), SPEECH_TIMER) };
        self.render_voice_status();
    }

    fn start_voice(&mut self, hold_mode: HoldMode) {
        if self.mic.is_open() {
            self.close_mic();
            return;
        }
        if hold_mode == HoldMode::Button && self.voice_status == Status::Listening {
            if let Some(voice) = &self.voice {
                voice.release_button();
            }
            return;
        }
        if !self.voice_status.update(Event::Pressed) {
            if hold_mode == HoldMode::Hotkey
                && self.voice_status == Status::Working
                && !self.correcting
                && !self.asking
                && !self.controls.step.is_waiting()
            {
                // A task takes the correction; a quick command says why it cannot, as
                // a hint on the overlay: the command window is hidden while a command
                // runs, so a label there would never be seen.
                let takes = self.corrections.takes();
                let mut hints = TrayHints { app: self };
                if correction::pressed(takes, &mut hints) {
                    hints.app.start_correction_capture();
                }
            }
            return;
        }
        let target = if hold_mode == HoldMode::Hotkey {
            self.capture_target()
        } else {
            self.user_window()
        };

        self.clear_hint();
        self.typed = false;
        if self.overlay.is_none() {
            self.overlay = WindowsOverlay::new().ok();
        }
        self.render_voice_status();

        if !self.send(target, Job::Listen(hold_mode)) {
            self.open_typing(Some(
                "Voice capture unavailable. Type the instruction instead.",
            ));
            return;
        }
        if hold_mode == HoldMode::Hotkey {
            self.shortcut_pressed_at = Some(Instant::now());
        }
    }

    /// Show the typed box. A quick tap of the shortcut, a missing voice setup and the
    /// tray icon all lead here.
    fn open_typing(&mut self, note: Option<&str>) {
        self.open_typing_on(Event::TypingOpened, note);
    }

    fn open_typing_on(&mut self, event: Event, note: Option<&str>) {
        if !self.voice_status.update(event) {
            return;
        }
        self.close_mic();
        self.abandon_request();
        self.question.listen_became_typing();
        self.clear_hint();
        let _ = unsafe { KillTimer(Some(self.command), VOICE_TIMER) };
        self.render_voice_status();
        unsafe {
            set_text(self.result, note.unwrap_or(TYPING_PROMPT));
            SendMessageW(
                self.command_edit,
                EM_SETSEL,
                Some(WPARAM(0)),
                Some(LPARAM(-1)),
            );
            show(self.command, self.command_edit);
        }
    }

    fn close_typing(&mut self) {
        self.question.clear();
        if self.voice_status == Status::Typing && self.voice_status.update(Event::Dismissed) {
            self.render_voice_status();
        }
    }

    /// Open the command box to type a correction for the running task. Nothing is
    /// abandoned, Esc only closes the box, and the task waits while it is open.
    fn open_correction(&mut self, note: Option<&str>) {
        // A question, an approval or a preview step decides first: the text answers
        // it, so it is never taken as a correction.
        if !self.corrections.takes() || self.asking || self.controls.step.is_waiting() {
            return;
        }
        self.correcting = true;
        // The task waits while the box is open: its next key press must not take the
        // box's focus, and the box's text must not go to the task's window. A pause
        // the user made before the box opened is not the box's to resume.
        self.pause_hold.took(&self.controls.pause);
        unsafe {
            set_text(self.result, note.unwrap_or(CORRECTION_PROMPT));
            set_text(self.command_edit, "");
            SendMessageW(
                self.command_edit,
                EM_SETSEL,
                Some(WPARAM(0)),
                Some(LPARAM(-1)),
            );
            show(self.command, self.command_edit);
        }
    }

    /// Show `text` on the overlay hint, as the tray shows a status: the user sees it
    /// even while the command window is hidden. It is hidden after `hide` only when
    /// there is a deadline: while a command runs, its window's timer polls the request,
    /// and a hint must never replace that timer, or the tray would stop seeing the
    /// command finish. Such a hint clears when the command does.
    fn show_hint(&mut self, text: &str, hide: Option<Duration>) {
        if self.overlay.is_none() {
            self.overlay = WindowsOverlay::new().ok();
        }
        self.voice_hint_detail = Some(text.to_owned());
        self.render_voice_status();
        if let Some(hide) = hide {
            self.schedule_hide(hide.as_secs());
        }
    }

    /// Let the command go on after a correction. Giving one is a touch of the
    /// keyboard, which pauses a command that acts, but the user meant to correct it,
    /// not to stop it. Only a pause the box took is resumed, through the same native
    /// Continue path the bar's button uses, so the bar shows it and the next touch can
    /// pause again. The log keeps both lines.
    fn resume_after_correction(&mut self) {
        if self.pause_hold.mine() {
            self.controls.log.record(Entry::note("continued by you"));
            if !safety::continue_command() {
                self.controls.pause.resume();
            }
        }
    }

    /// Listen for a spoken correction to the running task. The capture runs on its own
    /// thread, since the task is using the command thread; what it hears goes to the
    /// task's correction line.
    fn start_correction_capture(&mut self) {
        if self.correction_capture.is_some() {
            return;
        }
        let paths = match detect_configured_voice_install(self.voice_root.as_deref()) {
            VoiceInstallStatus::Ready(paths) => paths,
            _ => {
                self.open_correction(Some("Voice is not set up. Type the correction instead."));
                return;
            }
        };
        let release = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        self.correction_capture = Some(CorrectionCapture {
            pressed_at: Instant::now(),
            release: Arc::clone(&release),
            cancel: Arc::clone(&cancel),
        });
        unsafe { set_text(self.result, LISTENING_FOR_CORRECTION) };
        let line = self.corrections.clone();
        let tx = self.worker_tx.clone();
        let notify_hwnd = self.command.0 as usize;
        thread::spawn(move || {
            let heard =
                listen_until_released(&paths.dll, &paths.model, &release, &cancel, || {}, |_| {});
            // After Stop, or a tap for the typed box, the result already says what
            // happened: nothing is submitted.
            if let Some(end) = line.captured(cancel.load(Ordering::Relaxed), heard) {
                let _ = tx.send(WorkerEvent::CorrectionFinished(end));
            }
            post_worker_event(notify_hwnd);
        });
    }

    /// Run the typed instruction, or start it as a Howl Jr background job.
    fn submit_typed(&mut self, background: bool) {
        let text = unsafe { window_text(self.command_edit) };
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if self.correcting {
            let sent = self.corrections.push(text);
            self.correcting = false;
            let target = self.target.clone().filter(TargetWindow::is_alive);
            unsafe {
                hand_back(self.command, target.as_ref());
                set_text(
                    self.result,
                    if sent {
                        "Correction sent. The task takes it on its next turn."
                    } else {
                        "The task has finished. Nothing was sent."
                    },
                );
            }
            self.resume_after_correction();
            if sent {
                self.voice_hint_detail = Some("Correction sent.".into());
                self.render_voice_status();
            }
            return;
        }
        if self.voice_status != Status::Typing && !self.voice_status.update(Event::TypingOpened) {
            let refused = if self.corrections.takes() {
                STILL_WORKING
            } else {
                QUICK_COMMAND
            };
            unsafe { set_text(self.result, refused) };
            return;
        }
        let target = self.user_window();
        self.abandon_request();
        self.voice_status.update(Event::Submitted);
        self.clear_hint();
        self.typed = true;
        unsafe { hand_back(self.command, target.as_ref()) };
        if self.overlay.is_none() {
            self.overlay = WindowsOverlay::new().ok();
        }
        self.render_voice_status();
        let job = if background {
            Job::Background(text.to_owned())
        } else {
            Job::Typed(text.to_owned())
        };
        if !self.send(target, job) {
            self.finish_unstarted();
        }
    }

    /// The result hint's deadline passed: hide it, and keep polling only while
    /// something still needs the poll.
    fn hide_hint(&mut self) {
        let _ = unsafe { KillTimer(Some(self.command), HINT_TIMER) };
        if self.hide_hint_at.take().is_none() {
            return;
        }
        if self.mic.is_open() {
            let _ = unsafe { SetTimer(Some(self.command), VOICE_TIMER, OPEN_MIC_POLL_MS, None) };
        } else if !self.voice_status.is_active() {
            let _ = unsafe { KillTimer(Some(self.command), VOICE_TIMER) };
        }
        if self.voice_status.update(Event::Dismissed) {
            self.voice_hint_detail = None;
            self.hint_target = None;
            self.hint_tour = None;
        }
        // Render even when the status had already moved on, so the stop keys
        // watched for the reply are released.
        self.render_voice_status();
    }

    fn poll_voice(&mut self) {
        if self.correction_capture.is_some() && !voice::shortcut_held() {
            let capture = self.correction_capture.take().expect("just checked");
            // A tap asks for the box instead: what was heard is cancelled, not
            // submitted, and the box keeps the task waiting until it is sent or closed.
            if capture.pressed_at.elapsed() < TAP_LIMIT && self.corrections.takes() {
                capture.cancel.store(true, Ordering::Relaxed);
                self.open_correction(None);
            } else {
                capture.release.store(true, Ordering::Relaxed);
                self.resume_after_correction();
            }
        }
        self.drain_heard();
        if let Some(pressed) = self.shortcut_pressed_at {
            let tap = pressed.elapsed() < TAP_LIMIT;
            if tap && !voice::shortcut_held() {
                if self.mic.enabled() {
                    self.dismiss_unrun_listen();
                    self.toggle_mic();
                } else {
                    self.open_typing(None);
                }
                return;
            }
            if !tap {
                self.shortcut_pressed_at = None;
                if let Some(note) = self.voice_note.take() {
                    self.open_typing(Some(&note));
                    self.say(reply_speech::VOICE_UNAVAILABLE);
                    return;
                }
            }
        }
        loop {
            let update = match self.voice.as_ref().map(Worker::update) {
                Some(Ok(update)) => update,
                Some(Err(TryRecvError::Disconnected)) => {
                    self.voice = None;
                    self.finish_unstarted();
                    return;
                }
                Some(Err(TryRecvError::Empty)) | None => return,
            };
            if update.id != self.active_request {
                continue;
            }
            match update.kind {
                UpdateKind::CaptureStarted => {
                    if self.voice_status.update(Event::CaptureStarted) {
                        self.clear_hint();
                        self.render_voice_status();
                    }
                }
                UpdateKind::Released => {
                    self.shortcut_pressed_at = None;
                    if self.voice_status.update(Event::Released) {
                        self.render_voice_status();
                    }
                }
                UpdateKind::Preview(preview) => {
                    if self.voice_status == Status::Working {
                        // A step shown in preview waits for the user's answer.
                        self.wolf = self.controls.step.is_waiting().then_some(WolfState::Asking);
                        unsafe { set_text(self.result, &preview.text) };
                        self.voice_hint_detail = Some(preview.text);
                        self.hint_target = preview.bounds.map(target_rect);
                        self.hint_tour = None;
                        self.render_voice_status();
                    }
                }
                UpdateKind::Wolf(wolf, text) => {
                    if matches!(self.voice_status, Status::Starting | Status::Working) {
                        if self.voice_status == Status::Working {
                            unsafe { set_text(self.result, &text) };
                        }
                        self.voice_hint_detail = Some(text);
                        self.hint_target = None;
                        self.hint_tour = None;
                        self.wolf = Some(wolf);
                        self.render_voice_status();
                    }
                }
                UpdateKind::Confirm(question) => self.confirm_saved_step(*question),
                UpdateKind::Ask(ask) => self.answer_step(ask),
                UpdateKind::Speech(text) => self.say(text),
                UpdateKind::Finished(mut finished) => {
                    let demo = update.id == self.demo_request;
                    if demo {
                        self.demo_request = 0;
                        // A demo the user left stays left.
                        if self.demo_note.is_some() {
                            self.wizard.borrow_mut().demo = DemoState::ended(finished.outcome);
                        }
                        // Later requests never aim at the demo's note.
                        finished.target = None;
                    }
                    self.finish(*finished);
                    if let Some(voice) = &self.voice {
                        voice.clear_early(update.id);
                    }
                    if demo {
                        unsafe { self.render_wizard() };
                    }
                    return;
                }
            }
        }
    }

    fn finish(&mut self, finished: Finished) {
        self.corrections.end();
        if self.correcting {
            self.correcting = false;
            self.resume_after_correction();
            // The box stays for a question the task asked: it answers it as before.
            if !finished.question {
                let _ = unsafe { ShowWindow(self.command, SW_HIDE) };
            }
        }
        if let Some(capture) = self.correction_capture.take() {
            capture.cancel.store(true, Ordering::Relaxed);
        }
        if finished.voice_unavailable {
            // A tap asks for the typed box, so it needs no word about the microphone.
            match reply_speech::voice_failure(self.shortcut_pressed_at.is_some()) {
                Some(said) => {
                    self.open_typing_on(Event::VoiceFailed, Some(&finished.detail));
                    self.say(said);
                }
                None => self.voice_note = Some(finished.detail),
            }
            return;
        }
        self.shortcut_pressed_at = None;
        if !self.voice_status.update(Event::Finished(finished.outcome)) {
            return;
        }
        self.last_preview = finished.preview;
        self.ended_wolf = finished
            .wolf
            .unwrap_or_else(|| wolf::finished(finished.outcome));
        self.wolf = None;
        unsafe { set_text(self.result, &finished.detail) };
        self.hint_target = finished.bounds.map(target_rect);
        self.hint_tour = finished.tour;
        self.question
            .finished(finished.question, finished.target.as_ref());
        remember_finished(
            &mut self.target,
            &mut self.pending_clarification,
            finished.target.as_ref(),
            finished.clarification,
        );
        self.update_target_label();
        if let (Some(detail), Some(target)) = (finished.confirmation, finished.target) {
            self.voice_hint_detail = Some(finished.detail);
            self.ended_wolf = WolfState::Asking;
            self.asking = true;
            self.render_voice_status();
            let stop = self.controls.stop_check(self.active_request);
            let answer = unsafe { confirm(self.command, &target.title, &detail, &stop) };
            self.asking = false;
            self.hush();
            self.controls
                .log
                .record(Entry::answer(&detail, answer, CONFIRM_TIMEOUT.as_secs()));
            if answer == Answer::Approved {
                self.run_approved(target, detail);
            } else {
                let canceled = match answer {
                    Answer::TimedOut => format!(
                        "No answer in {} s. Canceled \"{}\".",
                        CONFIRM_TIMEOUT.as_secs(),
                        detail.target
                    ),
                    Answer::Stopped => {
                        shell::stopped_at_question(&detail.target, finished.executed_any)
                    }
                    _ => format!("Canceled \"{}\".", detail.target),
                };
                unsafe { set_text(self.result, &canceled) };
                self.voice_hint_detail = Some(canceled);
                self.hint_target = None;
                self.hint_tour = None;
                self.ended_wolf = if answer == Answer::Stopped {
                    WolfState::Stopped
                } else {
                    WolfState::NotConfirmed
                };
                self.render_voice_status();
                self.say(match answer {
                    Answer::TimedOut => reply_speech::NO_ANSWER,
                    Answer::Stopped => reply_speech::STOPPED,
                    _ => reply_speech::CANCELED,
                });
                self.schedule_hide(4);
            }
            return;
        }
        let retype = self.typed
            && matches!(
                finished.outcome,
                Some(StepOutcome::Unmatched | StepOutcome::Ambiguous)
            );
        if retype {
            // The box takes over from the hint, so open it first: opening clears any
            // reply being spoken.
            self.open_typing(Some(&finished.detail));
            self.say(reply_speech::sentence(
                finished.outcome,
                finished.speech,
                finished.question,
            ));
            return;
        }
        self.voice_hint_detail = Some(finished.detail);
        self.say(reply_speech::sentence(
            finished.outcome,
            finished.speech,
            finished.question,
        ));
        self.render_voice_status();
        self.schedule_hide(if self.voice_status == Status::Done {
            3
        } else {
            6
        });
        self.run_waiting();
    }

    /// A multi-step task waits for a yes or no before a step runs.
    fn answer_step(&mut self, ask: planner::Ask) {
        self.voice_hint_detail = Some("Waiting for your answer".into());
        self.render_voice_status();
        self.say(reply_speech::step_question(ask.reason));
        let stop = self.controls.stop_check(self.active_request);
        let answer = unsafe {
            safety::confirm_timed(self.command, &ask.question, CONFIRM_TIMEOUT, &stop, || {
                await_second_escape(&stop)
            })
        };
        self.hush();
        if answer == Answer::Stopped {
            self.controls.log.record(Entry::stopped_step_question());
        }
        ask.answer(answer);
    }

    /// Hands a background job's news to this window, from the job's thread.
    fn job_notify(&self) -> JobNotify {
        let events = self.job_tx.clone();
        let window = self.command.0 as usize;
        Arc::new(move |event| {
            let sent = events.send(event).is_ok();
            if sent {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(window as *mut _)),
                        JOB_EVENT,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            sent
        })
    }

    /// Show the background job's questions and tell the user how jobs ended. A question
    /// waits on its own thread in a window that never takes the focus, so the tray's
    /// loop and the user's own commands keep going while it is open. A thread that
    /// cannot start drops the question, which the job counts as no.
    fn drain_job_events(&mut self) {
        while let Ok(event) = self.job_rx.try_recv() {
            match event {
                JobEvent::Ask { number, ask, stop } => {
                    let controls = self.controls.clone();
                    let _ = thread::Builder::new()
                        .name("howl-jr-question".into())
                        .spawn(move || {
                            let answer =
                                safety::ask_without_focus(&ask.question, CONFIRM_TIMEOUT, &stop);
                            if answer == Answer::Stopped {
                                controls
                                    .log
                                    .record(Entry::stopped_step_question().in_job(number));
                            }
                            ask.answer(answer);
                        });
                }
                JobEvent::Changed => {}
                JobEvent::Ended { number, end } => self.notify_job(number, &end),
            }
        }
        self.jobs_changed();
    }

    /// The job list changed: show it in the tray's tip, and watch Esc twice while a job
    /// runs or is paused, since Stop ends it too.
    fn jobs_changed(&mut self) {
        self.refresh_tip();
        self.render_voice_status();
    }

    /// The tray's tip: whether the microphone is open, then each Howl Jr job.
    fn refresh_tip(&mut self) {
        let mut tip = self.mic.tooltip(self.hotkey).to_owned();
        for row in self.controls.jobs.list(Instant::now()) {
            tip.push('\n');
            tip.push_str(&row.tip_text());
        }
        self.set_tray_tip(&tip);
    }

    /// The tray menu's Stop item for one job: end that job alone. A running job reports
    /// its own end; a job paused for the screen ends here.
    fn stop_job(&mut self) {
        let Some(number) = self.menu_job.take() else {
            return;
        };
        if !self.controls.jobs.stop(number) {
            return;
        }
        if let Some((number, end)) = self
            .controls
            .jobs
            .release_stopped(&|entry| self.controls.log.record(entry))
        {
            self.notify_job(number, &end);
        }
        self.jobs_changed();
    }

    /// Show how a background job ended in a notification from the tray icon.
    fn notify_job(&self, number: u64, end: &JobEnd) {
        let (title, text) = end.notice(number);
        let mut notice = self.tray;
        notice.uFlags = NIF_INFO;
        notice.dwInfoFlags = match end.kind {
            crate::jobs::EndKind::Finished | crate::jobs::EndKind::StoppedByYou => NIIF_INFO,
            _ => NIIF_WARNING,
        };
        fill_wide(&mut notice.szInfoTitle, &title);
        fill_wide(&mut notice.szInfo, &text);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &notice);
        }
    }

    fn schedule_hide(&mut self, seconds: u64) {
        self.hide_hint_at = Some(Instant::now() + Duration::from_secs(seconds));
        let _ = unsafe { SetTimer(Some(self.command), HINT_TIMER, seconds as u32 * 1000, None) };
    }

    fn run_approved(&mut self, target: TargetWindow, confirmed: ConfirmationDetail) {
        if !self.voice_status.update(Event::Approved) {
            return;
        }
        unsafe { set_text(self.result, "Working...") };
        self.hide_hint_at = None;
        self.voice_hint_detail = None;
        self.render_voice_status();
        if !self.send(Some(target), Job::Approved(Box::new(confirmed))) {
            self.finish_unstarted();
        }
    }

    /// The stop key: cancel what is listening or running. A command that is already
    /// working reports back what it had done, so the result shown stays true.
    fn stop_command(&mut self) {
        self.hush();
        self.question.clear();
        if let Some(capture) = self.correction_capture.take() {
            capture.cancel.store(true, Ordering::Relaxed);
        }
        self.close_mic();
        // Stop ends the background job too. A running job reports its own end; a
        // job paused for the user's screen ends here.
        self.controls.jobs.stop_all();
        if let Some((number, end)) = self
            .controls
            .jobs
            .release_stopped(&|entry| self.controls.log.record(entry))
        {
            self.notify_job(number, &end);
        }
        self.jobs_changed();
        if self.voice_status.is_active() {
            self.safety.stopping();
            self.controls.log.record(Entry::note("stopped by you"));
        }
        match self.voice_status {
            Status::Starting | Status::Listening => {
                // An app the words started opening early is called off; if it had
                // already opened, or may still, the result says so.
                let found = self
                    .voice
                    .as_ref()
                    .map(|voice| voice.call_off_early(self.active_request))
                    .unwrap_or(howlpc::planner::early::Found::Nothing);
                self.abandon_request();
                self.voice_status.update(Event::Stopped);
                self.ended_wolf = WolfState::Stopped;
                let detail = howlpc::planner::early::stop_detail(&found);
                unsafe { set_text(self.result, &detail) };
                self.voice_hint_detail = Some(detail);
                self.hint_target = None;
                self.hint_tour = None;
                self.render_voice_status();
                self.schedule_hide(3);
            }
            Status::Working => {
                if let Some(voice) = &self.voice {
                    // A launch still pending when the key was released is called off too.
                    voice.call_off_early(self.active_request);
                    voice.stop(self.active_request);
                }
                self.voice_hint_detail = Some("Stopping...".into());
                self.render_voice_status();
            }
            _ => {}
        }
    }

    /// Show what the Stop bar, the stop keys and the input hooks already did. They take
    /// effect in the window procedure, so they work even while a menu or box is open;
    /// this runs once the tray's own loop has the thread again.
    fn show_safety_changes(&mut self) {
        let pending = safety::take_pending();
        if pending.pause {
            self.pause_command();
        }
        if pending.resume {
            self.resume_command();
        }
        if pending.stop {
            self.stop_command();
        }
    }

    /// The user touched the mouse or keyboard while a command was acting: it waits
    /// before its next action until they choose Continue or Stop on the Stop bar.
    fn pause_command(&mut self) {
        if self.voice_status == Status::Working {
            self.controls
                .log
                .record(Entry::note("paused: you used the mouse or keyboard"));
            self.voice_hint_detail = Some(PAUSED_HINT.into());
            self.render_voice_status();
        }
    }

    fn resume_command(&mut self) {
        if self.voice_status == Status::Working {
            self.controls.log.record(Entry::note("continued by you"));
            self.voice_hint_detail = Some("Continuing...".into());
            self.render_voice_status();
        }
    }

    /// Ask about a risky step of a saved-task replay with the live path's timed box, log
    /// the answer, and hand it back to the replay. The click that answers it does not
    /// pause the replay, and a pause from before the question still holds the step.
    fn confirm_saved_step(&mut self, question: SavedStepQuestion) {
        if self.voice_status != Status::Working {
            return;
        }
        self.wolf = Some(WolfState::Asking);
        self.voice_hint_detail = Some(format!(
            "Confirm step {} of \"{}\"",
            question.request.step + 1,
            question.task
        ));
        self.hint_target = None;
        self.hint_tour = None;
        self.render_voice_status();
        self.say(reply_speech::approval(question.request.impact));
        let stop = self.controls.stop_check(self.active_request);
        let answer = unsafe {
            self.safety.confirm_replay_step(
                &question.question(),
                CONFIRM_TIMEOUT,
                &self.controls.pause,
                &stop,
                || await_second_escape(&stop),
            )
        };
        self.hush();
        self.controls
            .log
            .record(question.entry(answer, CONFIRM_TIMEOUT.as_secs()));
        let _ = question.reply.send(answer);
        self.wolf = None;
        self.voice_hint_detail = None;
        self.render_voice_status();
    }

    /// Run or delete a saved task picked from the tray menu.
    fn saved_task(&mut self, id: usize) {
        match saved::menu_choice(id, &std::mem::take(&mut self.menu_tasks)) {
            Some(MenuChoice::Run(name)) => self.run_saved(name),
            Some(MenuChoice::Delete(name)) => {
                if self.voice_status.is_active() {
                    unsafe { set_text(self.result, STILL_WORKING) };
                    return;
                }
                self.begin_reply();
                self.watch_speech();
                let stop = self.controls.fresh_any_stop_check();
                let speech = &self.speech;
                let reply = saved::delete_asking(
                    Some(self.command),
                    &name,
                    &|text| speech.reply(text),
                    &stop,
                );
                self.hush();
                if !self.begin_saved_task(None) {
                    unsafe { set_text(self.result, &reply.message) };
                    return;
                }
                self.finish(saved::finished(reply));
            }
            None => {}
        }
    }

    /// Replay a saved task as a working command, so the stop key and the wolf apply. It
    /// runs in the window the user was in, as a typed "run <name>" does.
    fn run_saved(&mut self, name: String) {
        if self.voice_status.is_active() {
            unsafe { set_text(self.result, STILL_WORKING) };
            return;
        }
        let target = self.user_window();
        if !self.begin_saved_task(target.as_ref()) {
            unsafe {
                set_text(
                    self.result,
                    "Howl could not start the saved task. Try again.",
                )
            };
            return;
        }
        self.render_voice_status();
        if !self.send(None, Job::Replay(name)) {
            self.finish_unstarted();
        }
    }

    /// Move to working for a saved-task command from the menu, whether or not the typed
    /// box is open, hide the box, and bring `target` back to the front.
    fn begin_saved_task(&mut self, target: Option<&TargetWindow>) -> bool {
        if self.voice_status != Status::Typing && !self.voice_status.update(Event::TypingOpened) {
            return false;
        }
        self.abandon_request();
        if !self.voice_status.update(Event::Submitted) {
            return false;
        }
        self.clear_hint();
        self.typed = false;
        unsafe { hand_back(self.command, target) };
        if self.overlay.is_none() {
            self.overlay = WindowsOverlay::new().ok();
        }
        true
    }

    /// The worker could not take the request, so nothing ran.
    fn finish_unstarted(&mut self) {
        self.active_request = 0;
        if self.voice_status.update(Event::Finished(None)) {
            self.ended_wolf = WolfState::Error;
            let detail = "Howl could not start the command. Try again.";
            unsafe { set_text(self.result, detail) };
            self.voice_hint_detail = Some(detail.into());
            self.hint_target = None;
            self.hint_tour = None;
            self.render_voice_status();
            self.say(reply_speech::NOT_STARTED);
            self.schedule_hide(6);
        }
    }

    fn render_voice_status(&mut self) {
        self.sync_listening();
        let button_label = match self.voice_status {
            Status::Listening => "Stop &listening (click when done)",
            Status::Working => "&Working...",
            _ if self.mic.is_open() => "Close hands-free &mic",
            _ => "&Push to talk (hold Ctrl+Alt+Space)",
        };
        unsafe { set_text(self.talk_button, button_label) };
        let stop_applies = self.voice_status.stop_applies(self.asking);
        self.set_stop_keys(
            self.mic.watches_stop(stop_applies)
                || reply_speech::watches_stop(&self.speech_window, stop_applies, Instant::now())
                || self.controls.jobs.busy(),
        );
        self.safety.sync(
            stop_applies,
            self.voice_status == Status::Working,
            &self.controls.pause,
        );
        if let Some(overlay) = &mut self.overlay {
            if let Some(hint) = self.voice_status.hint(self.voice_hint_detail.as_deref()) {
                let target = self.hint_target;
                let shown = self.wolf.unwrap_or_else(|| {
                    wolf::shown(self.voice_status, target.is_some(), self.ended_wolf)
                });
                match &self.hint_tour {
                    Some(tour) => {
                        let steps: Vec<GuideStep> = tour
                            .steps
                            .iter()
                            .map(|step| GuideStep {
                                target: step.bounds.map(target_rect),
                                note: &step.note,
                            })
                            .collect();
                        overlay.show_guide(shown, hint, &steps, tour.current);
                    }
                    None => overlay.show_wolf(shown, hint, target),
                }
            } else if self.mic.is_open() {
                overlay.show_wolf(
                    WolfState::Listening,
                    Hint {
                        kind: HintKind::Progress,
                        text: OPEN_MIC_HINT,
                    },
                    None,
                );
            } else {
                overlay.hide();
            }
        }
    }

    /// What the listener should hear from now on.
    fn listening_mode(&self) -> ListenMode {
        listening_mode(
            self.voice_status == Status::Working,
            self.asking,
            self.mic.is_open(),
        )
    }

    /// Match the listener thread to [`App::listening_mode`].
    fn sync_listening(&mut self) {
        let mode = self.listening_mode();
        if self.hands_free.is_none() {
            if mode == ListenMode::Off {
                return;
            }
            self.hands_free = HandsFree::start(self.command, STOP_EVENT).ok();
        }
        if let Some(hands_free) = &self.hands_free {
            hands_free.set_mode(mode, self.mic.session());
        }
    }

    /// Act on what the listener thread reported. It runs while a command is active or
    /// the open microphone is on, which is exactly when the tray timer runs.
    fn drain_heard(&mut self) {
        loop {
            let heard = match self.hands_free.as_ref().map(HandsFree::heard) {
                Some(Ok(heard)) => heard,
                _ => return,
            };
            match heard {
                Heard::Utterance {
                    session,
                    text,
                    began,
                } => {
                    // Howl's own spoken reply comes back through the microphone: what
                    // overlaps it is dropped whole, never run as an instruction, even
                    // when it arrives after the reply ended.
                    if self.mic.accepts(session) && !self.reply_mute.muted_at(began) {
                        self.mic.queue(text);
                        self.run_waiting();
                    }
                }
                Heard::Idle => self.close_mic(),
                Heard::Failed => self.mic_failed(),
            }
        }
    }

    /// Run the utterances that waited: one at a time, while the microphone is open
    /// and no command runs.
    fn run_waiting(&mut self) {
        while self.mic.is_open() {
            let Some(text) = self.mic.next(self.voice_status.stop_applies(self.asking)) else {
                return;
            };
            self.run_heard(text);
        }
    }

    /// A complete hands-free utterance runs like a spoken push-to-talk one.
    fn run_heard(&mut self, text: String) {
        if self.voice_status.is_active() {
            return;
        }
        if self.voice_status != Status::Typing && !self.voice_status.update(Event::TypingOpened) {
            return;
        }
        let target = self.capture_target();
        self.abandon_request();
        self.voice_status.update(Event::Submitted);
        self.clear_hint();
        self.typed = false;
        if self.overlay.is_none() {
            self.overlay = WindowsOverlay::new().ok();
        }
        self.render_voice_status();
        if !self.send(target, Job::Heard(text)) {
            self.finish_unstarted();
        }
    }

    fn mic_failed(&mut self) {
        // A stop watch that could not start is not the user's business; the command
        // runs on without a spoken stop.
        if let Some(notice) = self.mic.failed(self.voice_status.is_active()) {
            // The microphone failed on its own: say so in the tray and take no focus.
            self.mic_changed();
            self.tray_notice(notice);
        }
    }

    /// A tray notice from the icon: no window, no focus, and it goes away by itself.
    fn tray_notice(&mut self, notice: &str) {
        let mut data = self.tray;
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_WARNING;
        let title = wide("Howl");
        let title_len = title.len().min(data.szInfoTitle.len());
        data.szInfoTitle[..title_len].copy_from_slice(&title[..title_len]);
        let text = wide(notice);
        let len = text.len().min(data.szInfo.len());
        data.szInfo[..len].copy_from_slice(&text[..len]);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    /// The listen a tap started is dropped before it ran, leaving no command and no
    /// box, so the tap can open the microphone instead.
    fn dismiss_unrun_listen(&mut self) {
        self.abandon_request();
        self.question.listen_became_typing();
        if self.voice_status.update(Event::Stopped) {
            self.voice_status.update(Event::Dismissed);
        }
    }

    fn toggle_mic(&mut self) {
        if self.mic.is_open() {
            self.close_mic();
            return;
        }
        if !self.mic.enabled() || self.voice_status.is_active() {
            return;
        }
        if voice::voice_files().is_none() {
            self.open_typing(Some(voice::SETUP_UNAVAILABLE));
            return;
        }
        self.mic.toggle();
        self.mic_changed();
    }

    fn close_mic(&mut self) {
        if !self.mic.is_open() {
            return;
        }
        self.mic.stopped();
        self.mic_changed();
    }

    /// The open microphone changed: say so in the tray, and listen accordingly.
    fn mic_changed(&mut self) {
        self.refresh_tip();
        if self.mic.is_open() {
            if self.overlay.is_none() {
                self.overlay = WindowsOverlay::new().ok();
            }
            let _ = unsafe { SetTimer(Some(self.command), VOICE_TIMER, OPEN_MIC_POLL_MS, None) };
        } else if !self.voice_status.is_active() && self.hide_hint_at.is_none() {
            let _ = unsafe { KillTimer(Some(self.command), VOICE_TIMER) };
        }
        self.render_voice_status();
    }

    fn set_tray_tip(&mut self, tip: &str) {
        set_tip(&mut self.tray, tip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &self.tray);
        }
    }

    /// The stop keys are watched only while a command is listening or running, or its step
    /// question is open, a reply may play, or a Howl Jr job runs or is paused.
    fn set_stop_keys(&mut self, wanted: bool) {
        if wanted != self.stop_keys.is_some() {
            self.stop_keys = wanted
                .then(|| unsafe { StopKeys::watch(self.command) })
                .flatten();
        }
    }

    unsafe fn keyboard(&mut self, msg: &MSG) -> bool {
        if models_window::dialog_message(msg) {
            return true;
        }
        unsafe {
            let foreground = GetForegroundWindow();
            if foreground != self.command && foreground != self.wizard_ui.window {
                return false;
            }
            if msg.message == WM_KEYDOWN {
                if msg.wParam.0 == VK_ESCAPE.0 as usize {
                    self.escape(foreground);
                    return true;
                }
                if foreground == self.wizard_ui.window
                    && msg.wParam.0 == VK_SPACE.0 as usize
                    && (msg.lParam.0 & (1 << 30)) == 0
                    && self.wizard.borrow().step == WizardStep::TryVoice
                    && !matches!(
                        self.wizard.borrow().practice,
                        PracticeState::Starting | PracticeState::Listening { .. }
                    )
                    && self.wizard.borrow().primary_button_enabled()
                {
                    self.start_practice_listening();
                    return true;
                }
            } else if msg.message == WM_KEYUP
                && foreground == self.wizard_ui.window
                && msg.wParam.0 == VK_SPACE.0 as usize
                && self.wizard.borrow().step == WizardStep::TryVoice
            {
                match self.wizard.borrow().practice {
                    PracticeState::Starting => {
                        self.voice_cancel.borrow().store(true, Ordering::Relaxed);
                        return true;
                    }
                    PracticeState::Listening { .. } => {
                        self.voice_release.borrow().store(true, Ordering::Relaxed);
                        return true;
                    }
                    _ => {}
                }
            }
            IsDialogMessageW(foreground, msg).as_bool()
        }
    }

    /// Esc in the typed box or the wizard hides it; hiding the wizard ends the demo.
    unsafe fn escape(&mut self, window: HWND) {
        unsafe {
            self.stop_active_audio();
            if window == self.command {
                if self.correcting {
                    self.correcting = false;
                    self.resume_after_correction();
                } else {
                    self.close_typing();
                }
            }
            if window == self.wizard_ui.window {
                self.leave_demo();
            }
            let _ = ShowWindow(window, SW_HIDE);
        }
    }

    unsafe fn menu(&mut self, at: POINT) -> Result<()> {
        unsafe {
            self.capture_target();
            let menu = CreatePopupMenu()?;
            let selection: Result<usize> = (|| {
                AppendMenuW(menu, MF_STRING, OPEN, w!("Type a command..."))?;
                self.menu_tasks = saved::append_menu(menu)?;
                AppendMenuW(menu, MF_STRING, TALK, w!("Push to talk"))?;
                AppendMenuW(menu, MF_STRING, SETUP, w!("Setup guide && voice..."))?;
                AppendMenuW(menu, MF_STRING, SETTINGS, w!("Models..."))?;
                let preview_state = if self.preview_first {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                AppendMenuW(menu, preview_state, PREVIEW_FIRST, w!("Preview first"))?;
                let drive_state = if self.drive_mode {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                AppendMenuW(
                    menu,
                    drive_state,
                    DRIVE_MODE,
                    w!("Drive mode: type in front, key by key"),
                )?;
                let mic_state = if self.mic.enabled() {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                AppendMenuW(menu, mic_state, OPEN_MIC, w!("Hands-free mic"))?;
                let speak_state = if self.speech.enabled() {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                AppendMenuW(menu, speak_state, SPEAK_REPLIES, w!("Speak replies"))?;
                AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
                // Each Howl Jr job, with an item that stops it alone.
                let jobs = self.controls.jobs.list(Instant::now());
                self.menu_job = jobs.first().map(|row| row.number);
                for row in &jobs {
                    let text = HSTRING::from(row.menu_text());
                    AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &text)?;
                    let stop = HSTRING::from(crate::jobs::stop_label(row.number));
                    let stop_state = if row.state == crate::jobs::JobState::Stopping {
                        MF_STRING | MF_GRAYED
                    } else {
                        MF_STRING
                    };
                    AppendMenuW(menu, stop_state, STOP_JOB, &stop)?;
                }
                let stop_state = if self.voice_status.is_active() || !jobs.is_empty() {
                    MF_STRING
                } else {
                    MF_STRING | MF_GRAYED
                };
                // The existing Stop ends the foreground command and every job.
                let stop_text = if jobs.is_empty() {
                    w!("Stop current command")
                } else {
                    w!("Stop everything")
                };
                AppendMenuW(menu, stop_state, STOP, stop_text)?;
                AppendMenuW(menu, MF_STRING, ACTIVITY_LOG, w!("Activity log"))?;
                AppendMenuW(menu, MF_STRING, CLEAR_LOG, w!("Clear activity log..."))?;
                AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
                AppendMenuW(menu, MF_STRING, EXIT, w!("Quit Howl"))?;
                let _ = SetForegroundWindow(self.command);
                // While the Stop bar shows, the menu opens above or beside it, never over
                // Continue and Stop.
                let bar = self.safety.bar_rect().map(|rect| TPMPARAMS {
                    cbSize: size_of::<TPMPARAMS>() as u32,
                    rcExclude: rect,
                });
                let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
                let selection = TrackPopupMenuEx(
                    menu,
                    if bar.is_some() {
                        flags | TPM_VERTICAL
                    } else {
                        flags
                    }
                    .0,
                    at.x,
                    at.y,
                    self.command,
                    bar.as_ref().map(|params| params as *const TPMPARAMS),
                );
                let _ = PostMessageW(Some(self.command), WM_NULL, WPARAM(0), LPARAM(0));
                Ok(selection.0 as usize)
            })();
            let _ = DestroyMenu(menu);
            self.control_event(selection?, 0);
            Ok(())
        }
    }

    unsafe fn control_event(&mut self, id: usize, param: isize) {
        unsafe {
            match id {
                TALK if self.mic.is_open() => self.close_mic(),
                TALK => self.start_voice(HoldMode::Button),
                RUN => self.submit_typed(false),
                RUN_BACKGROUND => self.submit_typed(true),
                STOP => self.stop_command(),
                STOP_JOB => self.stop_job(),
                ACTIVITY_LOG => self.open_activity_log(),
                PREVIEW_FIRST => self.preview_first = !self.preview_first,
                DRIVE_MODE => self.drive_mode = !self.drive_mode,
                OPEN_MIC => {
                    self.mic.set_enabled(!self.mic.enabled());
                    // Read the file again first, so limits edited in it since start
                    // are kept.
                    self.settings = Settings::load();
                    self.settings.hands_free = self.mic.enabled();
                    self.settings.save();
                    self.mic_changed();
                }
                SPEAK_REPLIES => self.toggle_speak_replies(),
                CLEAR_LOG => self.clear_activity_log(),
                OPEN => self.open_command(),
                SETTINGS => self.open_settings(),
                SETUP => self.open_wizard(decode_setup_step(param)),
                WIZ_PRIMARY => self.wizard_primary_action(),
                WIZ_SECONDARY => self.wizard_secondary_action(),
                WIZ_SETTINGS => self.open_mic_settings(),
                WIZ_BACK => self.wizard_back(),
                WIZ_SKIP => self.finish_wizard(true),
                WIZ_NEXT => self.wizard_next(),
                WINDOW_CLOSED => {
                    if !IsWindowVisible(self.wizard_ui.window).as_bool() {
                        self.leave_demo();
                    }
                    self.stop_active_audio();
                    if !IsWindowVisible(self.command).as_bool() {
                        if self.correcting {
                            self.correcting = false;
                            self.resume_after_correction();
                        }
                        self.close_typing();
                    }
                }
                EXIT => {
                    self.stop_active_audio();
                    PostQuitMessage(0);
                }
                id if id >= saved::MENU_FIRST => self.saved_task(id),
                _ => {}
            }
        }
    }

    unsafe fn open_command(&mut self) {
        unsafe {
            if self.voice_status.is_active() {
                if self.corrections.takes() {
                    self.open_correction(None);
                } else {
                    show(self.command, self.command_edit);
                }
                return;
            }
            self.capture_target();
            self.open_typing(None);
        }
    }

    unsafe fn open_activity_log(&self) {
        let opened = self.controls.log.ensure().and_then(safety::open_log);
        if opened.is_err() {
            unsafe {
                MessageBoxW(
                    Some(self.command),
                    w!("Howl could not open the activity log."),
                    w!("Howl · Activity log"),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
    }

    unsafe fn clear_activity_log(&self) {
        unsafe {
            if safety::confirm_clear(self.command) && self.controls.log.clear().is_err() {
                MessageBoxW(
                    Some(self.command),
                    w!("Howl could not clear the activity log."),
                    w!("Howl · Activity log"),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
    }

    unsafe fn open_wizard(&mut self, step: Option<WizardStep>) {
        unsafe {
            if step.is_some_and(|step| step != self.wizard.borrow().step) {
                self.leave_demo();
            }
            self.refresh_voice_status();
            {
                let mut wiz = self.wizard.borrow_mut();
                if let Some(target) = step {
                    wiz.step = target;
                }
                wiz.mic_status = probe_microphone();
                wiz.models = wizard::saved_models();
            }
            self.render_wizard();
            show(self.wizard_ui.window, self.wizard_ui.next);
        }
    }

    unsafe fn open_settings(&self) {
        models_window::open();
    }

    unsafe fn wizard_primary_action(&mut self) {
        unsafe {
            let step = self.wizard.borrow().step;
            match step {
                WizardStep::VoiceModel => self.start_voice_download(),
                WizardStep::MicCheck => {
                    if matches!(
                        self.wizard.borrow().mic_test,
                        MicTestOutcome::Running { .. }
                    ) {
                        self.mic_cancel.borrow().store(true, Ordering::Relaxed);
                    } else {
                        self.start_mic_test();
                    }
                }
                WizardStep::TryIt => {
                    if self.wizard.borrow().demo == DemoState::Running {
                        self.stop_command();
                    } else {
                        self.start_demo();
                    }
                }
                WizardStep::Welcome | WizardStep::QuickGuide | WizardStep::Models => {}
                WizardStep::TryVoice => {
                    let (is_starting, is_listening) = {
                        let wiz = self.wizard.borrow();
                        (
                            matches!(wiz.practice, PracticeState::Starting),
                            matches!(wiz.practice, PracticeState::Listening { .. }),
                        )
                    };
                    if is_starting {
                        self.voice_cancel.borrow().store(true, Ordering::Relaxed);
                    } else if is_listening {
                        self.voice_release.borrow().store(true, Ordering::Relaxed);
                    } else {
                        self.start_practice_listening();
                    }
                }
            }
        }
    }

    unsafe fn wizard_secondary_action(&self) {
        unsafe {
            let step = self.wizard.borrow().step;
            if step == WizardStep::MicCheck {
                self.stop_active_audio();
                {
                    let mut wiz = self.wizard.borrow_mut();
                    wiz.mic_status = probe_microphone();
                    wiz.mic_test = MicTestOutcome::NotRun;
                }
                self.render_wizard();
            }
        }
    }

    unsafe fn open_mic_settings(&self) {
        unsafe {
            let uri = self.wizard.borrow().mic_status.settings_uri();
            if let Some(uri) = uri {
                let target = wide(uri);
                let _ = ShellExecuteW(
                    Some(self.wizard_ui.window),
                    w!("open"),
                    PCWSTR(target.as_ptr()),
                    None,
                    None,
                    SW_SHOWNORMAL,
                );
            }
        }
    }

    /// Run the Try it demo: open a scratch note and have the built-in rules type a line
    /// into it, in preview, so the step waits for the user's Go on the Stop bar.
    fn start_demo(&mut self) {
        self.demo_note = None;
        let state = if self.voice_status.is_active() {
            DemoState::Busy
        } else {
            match DemoNote::open(Some(self.wizard_ui.window)) {
                Err(_) => DemoState::Failed,
                Ok(note) => {
                    let target = note.target();
                    self.demo_note = Some(note);
                    self.abandon_request();
                    self.voice_status.update(Event::TypingOpened);
                    self.voice_status.update(Event::Submitted);
                    self.clear_hint();
                    self.typed = false;
                    if self.overlay.is_none() {
                        self.overlay = WindowsOverlay::new().ok();
                    }
                    self.render_voice_status();
                    if self.send(Some(target), Job::Demo) {
                        self.demo_request = self.active_request;
                        DemoState::Running
                    } else {
                        self.finish_unstarted();
                        self.demo_note = None;
                        DemoState::Failed
                    }
                }
            }
        };
        self.wizard.borrow_mut().demo = state;
        unsafe { self.render_wizard() };
    }

    /// Leaving the Try it step or the wizard ends the demo and closes its note. A demo
    /// still waiting for Go is stopped; its request stays known until it finishes, so
    /// its end never leaves the note as the target of later requests.
    fn leave_demo(&mut self) {
        if self.demo_request != 0
            && let Some(voice) = &self.voice
        {
            voice.stop(self.demo_request);
        }
        self.demo_note = None;
        self.wizard.borrow_mut().demo = DemoState::Idle;
    }

    unsafe fn wizard_back(&mut self) {
        unsafe {
            self.leave_demo();
            self.stop_active_audio();
            if self.wizard.borrow_mut().go_back() {
                self.render_wizard();
            }
        }
    }

    unsafe fn wizard_next(&mut self) {
        unsafe {
            self.leave_demo();
            self.stop_active_audio();
            let advanced = {
                let mut wiz = self.wizard.borrow_mut();
                let moved = wiz.go_next();
                if moved && wiz.step == WizardStep::MicCheck {
                    wiz.mic_status = probe_microphone();
                }
                moved
            };
            if advanced {
                self.render_wizard();
            } else {
                self.finish_wizard(false);
            }
        }
    }

    unsafe fn finish_wizard(&mut self, _skipped: bool) {
        unsafe {
            self.leave_demo();
            self.stop_active_audio();
            if let Some(marker) = self.first_run_marker.as_deref() {
                let _ = wizard::mark_first_run_complete(marker);
            }
            let _ = ShowWindow(self.wizard_ui.window, SW_HIDE);
        }
    }

    unsafe fn start_voice_download(&self) {
        unsafe {
            let Some(root) = self.voice_root.clone() else {
                let mut wiz = self.wizard.borrow_mut();
                wiz.download = VoiceDownloadState::Failed(SetupError::DiskOrPermission(
                    "LOCALAPPDATA folder is unavailable".into(),
                ));
                drop(wiz);
                self.render_wizard();
                return;
            };
            let reinstall = self.wizard.borrow().voice_ready();
            if let Some(worker) = &self.voice {
                worker.unload();
            }
            {
                let mut wiz = self.wizard.borrow_mut();
                wiz.download = VoiceDownloadState::Downloading(DownloadProgress {
                    stage: "Starting download",
                    percent: 1,
                    detail: "Connecting to download free offline voice files...".into(),
                });
            }
            self.render_wizard();
            let tx = self.worker_tx.clone();
            let notify_hwnd = self.command.0 as usize;
            thread::spawn(move || {
                let report = |progress| {
                    let _ = tx.send(WorkerEvent::DownloadProgress(progress));
                    post_worker_event(notify_hwnd);
                };
                let outcome = if reinstall {
                    setup::reinstall_default_voice(&root, report)
                } else {
                    setup::install_default_voice(&root, report)
                };
                let _ = tx.send(WorkerEvent::DownloadFinished(outcome));
                post_worker_event(notify_hwnd);
            });
        }
    }

    unsafe fn start_mic_test(&self) {
        unsafe {
            self.stop_active_audio();
            let cancel = Arc::new(AtomicBool::new(false));
            *self.mic_cancel.borrow_mut() = Arc::clone(&cancel);
            {
                let mut wiz = self.wizard.borrow_mut();
                wiz.mic_test = MicTestOutcome::Running { level: 0, peak: 0 };
            }
            self.render_wizard();
            let tx = self.worker_tx.clone();
            let notify_hwnd = self.command.0 as usize;
            thread::spawn(move || {
                let outcome = test_microphone_levels(MIC_TEST_DURATION, &cancel, |level| {
                    let _ = tx.send(WorkerEvent::MicLevel(level));
                    post_worker_event(notify_hwnd);
                });
                let _ = tx.send(WorkerEvent::MicFinished(outcome));
                post_worker_event(notify_hwnd);
            });
        }
    }

    unsafe fn start_practice_listening(&self) {
        unsafe {
            self.stop_active_audio();
            let paths = match &self.wizard.borrow().voice_status {
                VoiceInstallStatus::Ready(paths) => paths.clone(),
                _ => return,
            };
            let release = Arc::new(AtomicBool::new(false));
            let cancel = Arc::new(AtomicBool::new(false));
            *self.voice_release.borrow_mut() = Arc::clone(&release);
            *self.voice_cancel.borrow_mut() = Arc::clone(&cancel);
            {
                let mut wiz = self.wizard.borrow_mut();
                wiz.practice = PracticeState::Starting;
            }
            self.render_wizard();
            let tx = self.worker_tx.clone();
            let notify_hwnd = self.command.0 as usize;
            thread::spawn(move || {
                let outcome = listen_until_released(
                    &paths.dll,
                    &paths.model,
                    &release,
                    &cancel,
                    || {
                        let _ = tx.send(WorkerEvent::PracticeStarted);
                        post_worker_event(notify_hwnd);
                    },
                    |partial| {
                        let _ = tx.send(WorkerEvent::PracticePartial(partial.to_string()));
                        post_worker_event(notify_hwnd);
                    },
                );
                let _ = tx.send(WorkerEvent::PracticeFinished(outcome));
                post_worker_event(notify_hwnd);
            });
        }
    }

    fn stop_active_audio(&self) {
        self.mic_cancel.borrow().store(true, Ordering::Relaxed);
        self.voice_cancel.borrow().store(true, Ordering::Relaxed);
    }

    fn refresh_voice_status(&self) {
        let status = detect_configured_voice_install(self.voice_root.as_deref());
        self.wizard.borrow_mut().voice_status = status;
    }

    unsafe fn drain_worker_events(&self) {
        unsafe {
            let mut wizard_dirty = false;
            while let Ok(event) = self.worker_rx.try_recv() {
                match event {
                    WorkerEvent::CorrectionFinished(end) => {
                        let text = match end {
                            CorrectionEnd::Took => "Correction sent to the task.".to_owned(),
                            CorrectionEnd::Silent => "No correction was heard.".to_owned(),
                            CorrectionEnd::Late => {
                                "The task ended before your correction was heard.".to_owned()
                            }
                            CorrectionEnd::Failed(problem) => {
                                format!("Could not listen for a correction: {problem}")
                            }
                        };
                        // The box's own prompt stays while it is open.
                        if !self.correcting {
                            set_text(self.result, &text);
                        }
                    }
                    WorkerEvent::DownloadProgress(progress) => {
                        self.wizard.borrow_mut().download =
                            VoiceDownloadState::Downloading(progress);
                        wizard_dirty = true;
                    }
                    WorkerEvent::DownloadFinished(result) => {
                        {
                            let mut wiz = self.wizard.borrow_mut();
                            match result {
                                Ok(paths) => {
                                    wiz.voice_status = VoiceInstallStatus::Ready(paths);
                                    wiz.download = VoiceDownloadState::Idle;
                                }
                                Err(err) => {
                                    wiz.download = VoiceDownloadState::Failed(err);
                                }
                            }
                        }
                        wizard_dirty = true;
                    }
                    WorkerEvent::MicLevel(level) => {
                        let mut wiz = self.wizard.borrow_mut();
                        if let MicTestOutcome::Running { peak, .. } = wiz.mic_test {
                            wiz.mic_test = MicTestOutcome::Running {
                                level,
                                peak: peak.max(level),
                            };
                            wizard_dirty = true;
                        }
                    }
                    WorkerEvent::MicFinished(result) => {
                        let mut wiz = self.wizard.borrow_mut();
                        match result {
                            Ok(peak) if peak >= SPEECH_LEVEL_THRESHOLD => {
                                wiz.mic_test = MicTestOutcome::Passed { peak };
                            }
                            Ok(_) => {
                                wiz.mic_test = MicTestOutcome::NoSound;
                            }
                            Err(status) => {
                                wiz.mic_status = status.clone();
                                wiz.mic_test = MicTestOutcome::Error(status);
                            }
                        }
                        wizard_dirty = true;
                    }
                    WorkerEvent::PracticeStarted => {
                        self.wizard.borrow_mut().practice = PracticeState::Listening {
                            partial: String::new(),
                        };
                        wizard_dirty = true;
                    }
                    WorkerEvent::PracticePartial(partial) => {
                        self.wizard.borrow_mut().practice = PracticeState::Listening { partial };
                        wizard_dirty = true;
                    }
                    WorkerEvent::PracticeFinished(result) => {
                        let next_state = match result {
                            Ok(Some(transcript)) => {
                                let outcome = run_practice_demo(&transcript);
                                if outcome == StepOutcome::Completed(Verification::Verified) {
                                    PracticeState::Succeeded { transcript }
                                } else {
                                    PracticeState::Unmatched { transcript }
                                }
                            }
                            Ok(None) => PracticeState::Error(
                                "No speech was heard. Hold Space or click Start listening, speak clearly, then release.".into(),
                            ),
                            Err(message) => PracticeState::Error(message),
                        };
                        self.wizard.borrow_mut().practice = next_state;
                        wizard_dirty = true;
                    }
                }
            }
            if wizard_dirty {
                self.render_wizard();
            }
        }
    }

    unsafe fn render_wizard(&self) {
        unsafe {
            let wiz = self.wizard.borrow();
            let ui = &self.wizard_ui;
            set_text(ui.badge, wiz.step.badge());
            set_text(ui.heading, wiz.step.heading());
            let layout = wiz.step.layout();
            move_control(&ui.layout, ui.body, layout.body);
            move_control(&ui.layout, ui.status, layout.status);
            set_text(ui.body, wiz.step.body());
            set_text(ui.status, &wiz.status_text());
            set_text(ui.next, wiz.step.next_button_label());

            let _ = EnableWindow(ui.back, wiz.step.prev().is_some() && !wiz.is_busy());
            let _ = EnableWindow(ui.next, !wiz.is_busy());
            let _ = ShowWindow(
                ui.skip,
                if wiz.step == WizardStep::TryVoice {
                    SW_HIDE
                } else {
                    SW_SHOW
                },
            );
            let _ = EnableWindow(ui.skip, !wiz.is_busy());

            if let Some(label) = wiz.primary_button_label() {
                set_text(ui.primary, label);
                move_control(&ui.layout, ui.primary, layout.primary);
                let _ = ShowWindow(ui.primary, SW_SHOW);
                let _ = EnableWindow(ui.primary, wiz.primary_button_enabled());
            } else {
                let _ = ShowWindow(ui.primary, SW_HIDE);
            }

            if let Some(label) = wiz.secondary_button_label() {
                set_text(ui.secondary, label);
                let rect = match wiz.step {
                    WizardStep::MicCheck => [184, 206, 112, 30],
                    WizardStep::TryVoice => [184, 206, 196, 30],
                    _ => [282, 206, 112, 30],
                };
                move_control(&ui.layout, ui.secondary, rect);
                let _ = ShowWindow(ui.secondary, SW_SHOW);
                let _ = EnableWindow(ui.secondary, !wiz.is_busy());
            } else {
                let _ = ShowWindow(ui.secondary, SW_HIDE);
            }

            if let Some(label) = wiz.settings_button_label() {
                set_text(ui.settings_link, label);
                move_control(&ui.layout, ui.settings_link, [306, 206, 152, 30]);
                let _ = ShowWindow(ui.settings_link, SW_SHOW);
                let _ = EnableWindow(ui.settings_link, true);
            } else {
                let _ = ShowWindow(ui.settings_link, SW_HIDE);
            }

            if let Some(percent) = wiz.progress_percent() {
                let _ = ShowWindow(ui.progress, SW_SHOW);
                SendMessageW(
                    ui.progress,
                    PBM_SETPOS,
                    Some(WPARAM(usize::from(percent.min(100)))),
                    None,
                );
            } else {
                let _ = ShowWindow(ui.progress, SW_HIDE);
            }
        }
    }
}

fn run_practice_demo(transcript: &str) -> StepOutcome {
    let snapshot = Snapshot {
        version: 1,
        quality: TreeQuality::Usable,
        elements: vec![
            Element {
                reference: ElementRef { snapshot: 1, id: 1 },
                role: Role::Button,
                name: "Save".into(),
            },
            Element {
                reference: ElementRef { snapshot: 1, id: 2 },
                role: Role::Button,
                name: "Cancel".into(),
            },
        ],
    };
    let mut reader = FixtureUi::new(snapshot.clone(), []);
    let mut events = FixtureUi::new(snapshot.clone(), []);
    let mut actions = FixtureExecutor::new(snapshot, events.event_sink());
    shell::execute_command(
        &mut SplitScope {
            reader: &mut reader,
            events: &mut events,
            actions: &mut actions,
        },
        transcript,
        true,
        None,
        None,
        Duration::from_millis(200),
    )
    .outcome
}

impl Drop for App {
    fn drop(&mut self) {
        self.stop_keys = None;
        self.stop_active_audio();
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.tray);
            if self.hotkey {
                let _ = UnregisterHotKey(Some(self.command), HOTKEY);
            }
            let _ = DestroyWindow(self.command);
            let _ = DestroyWindow(self.wizard_ui.window);
        }
    }
}

static STOP_WINDOW: AtomicIsize = AtomicIsize::new(0);
static STOP_TAP: Mutex<DoubleTap> = Mutex::new(DoubleTap::new());

/// While a command is active: Esc twice within a second, watched without taking the key
/// from the app in front, or Ctrl+Alt+Esc while the shortcut is still held.
struct StopKeys {
    window: HWND,
    hook: Option<HHOOK>,
    held: bool,
}

impl StopKeys {
    unsafe fn watch(window: HWND) -> Option<Self> {
        *STOP_TAP.lock().unwrap_or_else(PoisonError::into_inner) = DoubleTap::new();
        STOP_WINDOW.store(window.0 as isize, Ordering::Relaxed);
        unsafe {
            let instance = GetModuleHandleW(None)
                .ok()
                .map(|module| HINSTANCE(module.0));
            let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(stop_key_hook), instance, 0).ok();
            let held = RegisterHotKey(
                Some(window),
                STOP_WHILE_HELD_HOTKEY,
                MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                VK_ESCAPE.0.into(),
            )
            .is_ok();
            (hook.is_some() || held).then_some(Self { window, hook, held })
        }
    }
}

impl Drop for StopKeys {
    fn drop(&mut self) {
        unsafe {
            if let Some(hook) = self.hook {
                let _ = UnhookWindowsHookEx(hook);
            }
            if self.held {
                let _ = UnregisterHotKey(Some(self.window), STOP_WHILE_HELD_HOTKEY);
            }
        }
        STOP_WINDOW.store(0, Ordering::Relaxed);
    }
}

/// A step question's box closed without OK. If that close was the first Esc of a double
/// tap, wait out the tap window, taking only the Stop it may post, so a second Esc counts
/// as Stop and not as a no. Every other message stays queued for the main loop.
unsafe fn await_second_escape(stop: &StopCheck) {
    let waiting = || {
        STOP_TAP
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .waiting(unsafe { GetTickCount() })
    };
    while !stop.stopped() && waiting() {
        unsafe {
            // Wakes for the keyboard hook too, which runs while messages are peeked.
            let _ = MsgWaitForMultipleObjects(None, false, 20, QS_ALLINPUT);
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, STOP_EVENT, STOP_EVENT, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
        }
    }
}

/// Sees every Esc and always passes it on, so the app in front still gets it.
unsafe extern "system" fn stop_key_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let key = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            if key.vkCode == u32::from(VK_ESCAPE.0) {
                let mut tap = STOP_TAP.lock().unwrap_or_else(PoisonError::into_inner);
                match wparam.0 as u32 {
                    WM_KEYDOWN | WM_SYSKEYDOWN if tap.key_down(key.time) => {
                        let window = STOP_WINDOW.load(Ordering::Relaxed);
                        if window != 0 {
                            let _ = PostMessageW(
                                Some(HWND(window as *mut _)),
                                STOP_EVENT,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                    WM_KEYUP | WM_SYSKEYUP => tap.key_up(),
                    _ => {}
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

/// Copy `text` into a fixed wide buffer, cut to fit and always ended with a nul.
fn fill_wide(buffer: &mut [u16], text: &str) {
    let room = buffer.len().saturating_sub(1);
    let mut length = 0;
    for unit in text.encode_utf16().take(room) {
        buffer[length] = unit;
        length += 1;
    }
    // Do not end on half of a surrogate pair.
    if length > 0 && (0xD800..0xDC00).contains(&buffer[length - 1]) {
        length -= 1;
    }
    buffer[length..].fill(0);
}

fn post_worker_event(hwnd_raw: usize) {
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut _)),
            WORKER_EVENT,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

unsafe fn move_control(layout: &Layout, hwnd: HWND, rect: [i32; 4]) {
    let [x, y, width, height] = rect.map(|value| layout.scale(value));
    unsafe {
        let _ = MoveWindow(hwnd, x, y, width, height, true);
    }
}

struct Fonts {
    body: HFONT,
    subheading: HFONT,
    heading: HFONT,
}

impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.body.into());
            let _ = DeleteObject(self.subheading.into());
            let _ = DeleteObject(self.heading.into());
        }
    }
}

#[derive(Clone, Copy)]
struct Layout {
    instance: HINSTANCE,
    dpi: i32,
}

impl Layout {
    fn scale(&self, value: i32) -> i32 {
        (value * self.dpi + 48) / 96
    }

    unsafe fn window(&self, title: PCWSTR, width: i32, height: i32) -> Result<HWND> {
        unsafe {
            let mut frame = RECT {
                right: self.scale(width),
                bottom: self.scale(height),
                ..Default::default()
            };
            AdjustWindowRectEx(&mut frame, FRAME, false, FRAME_EX)?;
            let width = frame.right - frame.left;
            let height = frame.bottom - frame.top;
            let mut work = RECT::default();
            SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some((&mut work as *mut RECT).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )?;
            CreateWindowExW(
                FRAME_EX,
                CLASS,
                title,
                FRAME,
                work.left + ((work.right - work.left - width) / 2).max(0),
                work.top + ((work.bottom - work.top - height) / 2).max(0),
                width,
                height,
                None,
                None,
                Some(self.instance),
                None,
            )
        }
    }

    unsafe fn font(&self, height: i32, weight: i32) -> HFONT {
        unsafe {
            CreateFontW(
                -self.scale(height),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                DEFAULT_PITCH.0.into(),
                w!("Segoe UI"),
            )
        }
    }

    unsafe fn label(
        &self,
        parent: HWND,
        text: PCWSTR,
        rect: [i32; 4],
        font: HFONT,
    ) -> Result<HWND> {
        unsafe {
            self.control(
                parent,
                w!("STATIC"),
                text,
                WINDOW_EX_STYLE(0),
                WINDOW_STYLE(0),
                rect,
                0,
                font,
            )
        }
    }

    unsafe fn button(
        &self,
        parent: HWND,
        text: PCWSTR,
        rect: [i32; 4],
        id: usize,
        font: HFONT,
        default: bool,
    ) -> Result<HWND> {
        unsafe {
            let style = if default {
                BS_DEFPUSHBUTTON
            } else {
                BS_PUSHBUTTON
            };
            self.control(
                parent,
                w!("BUTTON"),
                text,
                WINDOW_EX_STYLE(0),
                WS_TABSTOP | WINDOW_STYLE(style as u32),
                rect,
                id,
                font,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn control(
        &self,
        parent: HWND,
        class: PCWSTR,
        text: PCWSTR,
        ex: WINDOW_EX_STYLE,
        style: WINDOW_STYLE,
        rect: [i32; 4],
        id: usize,
        font: HFONT,
    ) -> Result<HWND> {
        unsafe {
            let [x, y, width, height] = rect.map(|value| self.scale(value));
            let hwnd = CreateWindowExW(
                ex,
                class,
                text,
                WS_CHILD | WS_VISIBLE | style,
                x,
                y,
                width,
                height,
                Some(parent),
                Some(HMENU(id as *mut _)),
                Some(self.instance),
                None,
            )?;
            SendMessageW(
                hwnd,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );
            Ok(hwnd)
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        // Stop, pause and Continue take effect here, even inside a menu or box's loop.
        if safety::handle_message(message) {
            return LRESULT(0);
        }
        match message {
            WM_HOTKEY if wparam.0 == STOP_WHILE_HELD_HOTKEY as usize => {
                safety::handle_message(STOP_EVENT);
            }
            WM_CLOSE => {
                let _ = ShowWindow(hwnd, SW_HIDE);
                let _ = PostMessageW(Some(hwnd), CONTROL_EVENT, WPARAM(WINDOW_CLOSED), LPARAM(0));
            }
            WM_CTLCOLORSTATIC => {
                let dc = HDC(wparam.0 as *mut _);
                SetTextColor(dc, COLORREF(GetSysColor(COLOR_WINDOWTEXT)));
                SetBkColor(dc, COLORREF(GetSysColor(COLOR_WINDOW)));
                return LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize);
            }
            DM_GETDEFID if GetDlgItem(Some(hwnd), RUN as i32).is_ok() => {
                return LRESULT(((DC_HASDEFID as isize) << 16) | RUN as isize);
            }
            DM_GETDEFID if GetDlgItem(Some(hwnd), WIZ_NEXT as i32).is_ok() => {
                return LRESULT(((DC_HASDEFID as isize) << 16) | WIZ_NEXT as isize);
            }
            WM_COMMAND => {
                if let Some(id) = control_notification(wparam) {
                    let _ = PostMessageW(Some(hwnd), CONTROL_EVENT, WPARAM(id), LPARAM(0));
                }
            }
            TRAY_CALLBACK => {
                let _ = PostMessageW(Some(hwnd), TRAY_EVENT, wparam, lparam);
            }
            other if TASKBAR_CREATED.get() == Some(&other) && other != 0 => {
                let _ = PostMessageW(Some(hwnd), RESTORE_TRAY, WPARAM(0), LPARAM(0));
            }
            _ => return DefWindowProcW(hwnd, message, wparam, lparam),
        }
        LRESULT(0)
    }
}

/// Hide the command box and bring `target`, the window the user was in, to the front, so
/// what runs next acts there. The tray's own thread does this right after the user clicked
/// in the box or the tray menu, while Windows still lets it set the foreground; the command
/// thread's later attempt can be refused, which failed a replay's first click.
unsafe fn hand_back(command: HWND, target: Option<&TargetWindow>) {
    unsafe {
        if let Some(target) = target {
            let _ = SetForegroundWindow(HWND(target.hwnd as *mut _));
        }
        let _ = ShowWindow(command, SW_HIDE);
    }
}

unsafe fn show(window: HWND, focus: HWND) {
    unsafe {
        let _ = ShowWindow(window, SW_SHOW);
        let _ = SetForegroundWindow(window);
        let _ = SetFocus(Some(focus));
    }
}

/// Ask before a sensitive action. No answer within `CONFIRM_TIMEOUT` counts as no, and
/// so does a Stop of the request that asks.
unsafe fn confirm(
    owner: HWND,
    window_title: &str,
    prompt: &ConfirmationDetail,
    stop: &StopCheck,
) -> Answer {
    let Some(question) = confirmation_question(window_title, prompt) else {
        return Answer::Declined;
    };
    unsafe {
        safety::confirm_timed(owner, &question, CONFIRM_TIMEOUT, stop, || {
            await_second_escape(stop)
        })
    }
}

fn confirmation_question(window_title: &str, prompt: &ConfirmationDetail) -> Option<String> {
    let target = &prompt.target;
    if let Some(approval) = &prompt.gesture {
        return Some(format!(
            "{} in “{window_title}”?\r\n\r\nThis asks about “{target}”. Safety category: {:?}. This will act on the live window.",
            approval.words.sentence, prompt.impact
        ));
    }
    let action = match &prompt.operation {
        Operation::Invoke => format!("Activate “{target}”"),
        Operation::DoubleClick => format!("Double-click “{target}”"),
        Operation::Focus => format!("Focus “{target}”"),
        Operation::SetValue(text) if text.is_empty() => format!("Clear “{target}”"),
        Operation::SetValue(text) => format!("Type “{text}” into “{target}”"),
        Operation::Append(text) | Operation::AppendSpoken(text) => {
            format!("Add “{text}” to “{target}”")
        }
        Operation::Toggle => format!("Toggle “{target}”"),
        Operation::Select => format!("Select “{target}”"),
        Operation::Scroll { .. } => format!("Scroll “{target}”"),
        Operation::Explorer(_) => return None,
    };
    Some(format!(
        "{action} in “{window_title}”?\r\n\r\nSafety category: {:?}. This will act on the live window.",
        prompt.impact
    ))
}

fn target_rect(bounds: Bounds) -> TargetRect {
    TargetRect {
        left: bounds.left,
        top: bounds.top,
        right: bounds.right,
        bottom: bounds.bottom,
    }
}

unsafe fn window_text(window: HWND) -> String {
    unsafe {
        let mut buffer = vec![0u16; GetWindowTextLengthW(window).max(0) as usize + 1];
        let len = GetWindowTextW(window, &mut buffer).max(0) as usize;
        String::from_utf16_lossy(&buffer[..len])
    }
}

unsafe fn set_text(window: HWND, value: &str) {
    unsafe {
        let value = wide(value);
        let _ = SetWindowTextW(window, PCWSTR(value.as_ptr()));
    }
}

/// Sets the tray's tooltip, keeping the icon, callback and version flags: after
/// Explorer restarts, the icon is re-added from this same struct.
fn set_tip(tray: &mut NOTIFYICONDATAW, tip: &str) {
    tray.szTip = [0; 128];
    let text = tip_units(tip, tray.szTip.len() - 1);
    tray.szTip[..text.len()].copy_from_slice(&text);
    tray.uFlags |= NIF_TIP | NIF_SHOWTIP;
}

/// `tip` in UTF-16 within `room` units, cut only between characters, so a long tip
/// keeps the field's closing zero and never ends in half a character.
fn tip_units(tip: &str, room: usize) -> Vec<u16> {
    let mut units = Vec::with_capacity(room);
    let mut buffer = [0; 2];
    for c in tip.chars() {
        let encoded = c.encode_utf16(&mut buffer);
        if units.len() + encoded.len() > room {
            break;
        }
        units.extend_from_slice(encoded);
    }
    units
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn control_notification(wparam: WPARAM) -> Option<usize> {
    let id = wparam.0 & 0xffff;
    let code = (wparam.0 >> 16) as u32;
    match (id, code) {
        (id, BN_CLICKED) => Some(id),
        _ => None,
    }
}

/// After a request ends, the window it ended in (a dialog an action opened, or the
/// window it started in) is where the typed box's clarification or retry goes next, and
/// a clarifying question is kept for that window.
fn remember_finished(
    target: &mut Option<TargetWindow>,
    pending: &mut Option<(isize, PendingClarification)>,
    ended_in: Option<&TargetWindow>,
    clarification: Option<PendingClarification>,
) {
    if let Some(ended_in) = ended_in {
        *target = Some(ended_in.clone());
    }
    *pending = clarification
        .zip(ended_in)
        .map(|(clarification, window)| (window.hwnd, clarification));
}

/// The planner's open question: the window it was asked in (0 with no app window in
/// front) and when. A request takes it. A listen that turns into the typed box before it
/// runs, as a tap of the shortcut does, gives it back, so the typed answer still answers it.
#[derive(Default)]
struct OpenQuestion {
    asked: Option<(isize, Instant)>,
    /// The question a listen that has not finished took.
    listening: Option<(isize, Instant)>,
}

impl OpenQuestion {
    /// A request ended, asking a question in `window` or not.
    fn finished(&mut self, question: bool, window: Option<&TargetWindow>) {
        self.listening = None;
        self.asked = question.then(|| (window.map_or(0, |window| window.hwnd), Instant::now()));
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whether a new request to `target` answers the question, which it takes. A question
    /// asked with no app window in front is answered by a request with none in front.
    fn take_for(&mut self, target: Option<&TargetWindow>, listen: bool) -> bool {
        let question = self.asked.take();
        self.listening = question.filter(|_| listen);
        question.is_some_and(|(hwnd, at)| {
            hwnd == target.map_or(0, |target| target.hwnd) && at.elapsed() < planner::ANSWER_WINDOW
        })
    }

    /// The listen was dropped for the typed box before it ran.
    fn listen_became_typing(&mut self) {
        if let Some(question) = self.listening.take() {
            self.asked = Some(question);
        }
    }
}

fn pending_for(
    pending: Option<&(isize, PendingClarification)>,
    hwnd: isize,
) -> Option<PendingClarification> {
    pending
        .filter(|(saved_hwnd, _)| *saved_hwnd == hwnd)
        .map(|(_, pending)| pending.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use howlpc::planner as planner_model;

    /// The Esc-twice hook reads process-wide state, so the tests that use it run one
    /// at a time.
    static STOP_TEST: Mutex<()> = Mutex::new(());

    fn stop_test() -> std::sync::MutexGuard<'static, ()> {
        STOP_TEST.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[test]
    fn a_tip_too_long_for_the_tray_is_cut_between_characters_and_keeps_its_end_zero() {
        let room = 127;
        let short = "Howl is listening\nHowl Jr job 1: running, 2 steps";
        assert_eq!(
            tip_units(short, room),
            short.encode_utf16().collect::<Vec<_>>()
        );
        let long = "a".repeat(200);
        assert_eq!(tip_units(&long, room).len(), room);
        // An emoji takes two units: one that would end half-way is left out.
        let edge = format!("{}\u{1F43A}", "a".repeat(126));
        assert_eq!(
            tip_units(&edge, room),
            "a".repeat(126).encode_utf16().collect::<Vec<_>>()
        );
        let mut tray = NOTIFYICONDATAW::default();
        set_tip(&mut tray, &long);
        assert_eq!(tray.szTip[127], 0);
    }

    #[test]
    fn a_tap_that_becomes_the_typed_box_keeps_the_planners_question_for_the_typed_answer() {
        let notepad = TargetWindow {
            hwnd: 100,
            title: "Untitled - Notepad".into(),
        };
        for window in [None, Some(&notepad)] {
            let mut question = OpenQuestion::default();
            // The planner asked "Which app?", with no window in front or in Notepad.
            question.finished(true, window);
            // A tap of Ctrl+Alt+Space starts listening, which takes the question...
            assert!(question.take_for(window, true), "{window:?}");
            // ...then the tap opens the typed box, and the listen is dropped unrun.
            question.listen_became_typing();
            // The typed answer still answers the question, so it inherits its preview.
            assert!(question.take_for(window, false), "{window:?}");
            // That answer took it: the next request starts afresh.
            assert!(!question.take_for(window, false), "{window:?}");
        }
    }

    #[test]
    fn a_listen_that_runs_or_is_stopped_gives_the_question_back_to_no_one() {
        let mut question = OpenQuestion::default();
        question.finished(true, None);
        assert!(question.take_for(None, true));
        question.finished(false, None);
        question.listen_became_typing();
        assert!(!question.take_for(None, false), "the spoken answer ran");

        question.finished(true, None);
        assert!(question.take_for(None, true));
        question.clear();
        question.listen_became_typing();
        assert!(!question.take_for(None, false), "the user stopped it");
    }

    #[test]
    fn a_clarification_asked_inside_a_followed_dialog_is_answered_in_that_dialog() {
        let parent = TargetWindow {
            hwnd: 100,
            title: "Files".into(),
        };
        let dialog = TargetWindow {
            hwnd: 200,
            title: "Clean up".into(),
        };
        let question = PendingClarification {
            earlier: Default::default(),
            original_command: "click Delete".into(),
            spoken: false,
            remaining: String::new(),
            guide: None,
            typed: crate::activity_log::Typed::default(),
        };
        let mut target = Some(parent.clone());
        let mut pending = None;

        // The instruction started on the parent and ended asking a question inside the
        // dialog its click opened.
        remember_finished(
            &mut target,
            &mut pending,
            Some(&dialog),
            Some(question.clone()),
        );

        // The typed answer goes to the dialog, and finds the question waiting there.
        let next = target.clone().expect("a window for the typed box");
        assert_eq!(next, dialog);
        assert_eq!(pending_for(pending.as_ref(), next.hwnd), Some(question));
        assert_eq!(pending_for(pending.as_ref(), parent.hwnd), None);

        // A request that ends with no window keeps the last one.
        remember_finished(&mut target, &mut pending, None, None);
        assert_eq!(target, Some(dialog));
        assert_eq!(pending, None);
    }

    unsafe extern "system" fn plain_window(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }

    /// Activate a window from the test. A fresh test process has no foreground rights, so
    /// this taps Alt first: Windows then allows activation.
    fn bring_to_front(window: HWND) {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
            SendInput, VIRTUAL_KEY, VK_MENU,
        };
        let key = |flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(VK_MENU.0),
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        };
        let start = Instant::now();
        while unsafe { GetForegroundWindow() } != window {
            unsafe {
                SendInput(
                    &[key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)],
                    size_of::<INPUT>() as i32,
                );
                let _ = SetForegroundWindow(window);
            }
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "the test can activate a window"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Pump the test thread's messages and the tray's updates until `done`.
    fn settle(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(app) {
            assert!(Instant::now() < deadline, "timed out: {what}");
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            app.poll_voice();
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// One Esc in the wizard and a `--setup-step` that moves the open wizard to another
    /// step both leave the Try it step: the note closes, the step waiting for Go is
    /// stopped without typing, and the note is never the target of a later request.
    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn leaving_the_try_it_step_by_esc_or_a_setup_step_ends_the_demo() {
        let _stop = stop_test();
        let mut app = unsafe {
            App::new(LaunchOptions {
                open_setup: true,
                setup_step: Some(WizardStep::TryIt),
            })
        }
        .expect("start the tray");
        for route in ["Esc", "--setup-step 3"] {
            unsafe { app.open_wizard(Some(WizardStep::TryIt)) };
            unsafe { app.wizard_primary_action() };
            assert_eq!(app.wizard.borrow().demo, DemoState::Running, "{route}");
            let note = app
                .demo_note
                .as_ref()
                .expect("the demo opened its note")
                .target();
            settle(&mut app, "the demo waits for Go", |app| {
                app.controls.step.is_waiting()
            });

            unsafe {
                match route {
                    "Esc" => app.escape(app.wizard_ui.window),
                    _ => app.control_event(SETUP, encode_setup_step(WizardStep::from_one_based(3))),
                }
            }
            assert!(
                !unsafe { IsWindow(Some(HWND(note.hwnd as *mut _))) }.as_bool(),
                "{route} closes the note"
            );
            assert_eq!(app.wizard.borrow().demo, DemoState::Idle, "{route}");
            settle(&mut app, "the demo's request ends", |app| {
                !app.voice_status.is_active()
            });
            assert!(
                !app.controls.step.is_waiting(),
                "{route} stopped the wait for Go"
            );
            assert_eq!(app.wizard.borrow().demo, DemoState::Idle, "{route}");
            assert_eq!(app.demo_request, 0, "{route}");
            assert_ne!(
                app.target.as_ref().map(|target| target.hwnd),
                Some(note.hwnd),
                "{route} leaves no request aimed at the note"
            );
            println!("  {route} closed the note and stopped the demo before it typed");
        }
        assert_eq!(app.wizard.borrow().step, WizardStep::QuickGuide);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn a_saved_task_run_from_the_tray_menu_starts_in_the_window_the_user_was_in() -> Result<()> {
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(plain_window),
                hInstance: instance,
                lpszClassName: w!("HowlPCHandBackTest"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let open = |title| {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class.lpszClassName,
                    title,
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    100,
                    100,
                    400,
                    300,
                    None,
                    None,
                    Some(instance),
                    None,
                )
            };
            let user = open(w!("Untitled - Notepad"))?;
            let other = open(w!("Another app"))?;
            let command = open(COMMAND_TITLE)?;
            // The user was in Notepad when they opened the tray menu, which captured it.
            // Another app sits next in line behind the command window, which the menu
            // brings to the front.
            bring_to_front(user);
            let target = TargetWindow {
                hwnd: user.0 as isize,
                title: "Untitled - Notepad".into(),
            };
            bring_to_front(other);
            bring_to_front(command);

            // Run picked in Saved tasks hands the foreground back before the replay starts.
            hand_back(command, Some(&target));
            let front = GetForegroundWindow();
            let command_hidden = !IsWindowVisible(command).as_bool();

            for window in [user, other, command] {
                DestroyWindow(window)?;
            }
            UnregisterClassW(class.lpszClassName, Some(instance))?;
            assert_eq!(
                front, user,
                "the replay starts in the window the user was in"
            );
            assert!(command_hidden);
            Ok(())
        }
    }

    /// A Windows Forms window with one text box, run in its own process. Each change
    /// to the box's text is written to `HOWL_FIXTURE_OUT`, so the test can read it
    /// without touching the window.
    const JOB_FIXTURE: &str = r#"
Add-Type -AssemblyName System.Windows.Forms
$form = New-Object Windows.Forms.Form
$form.Text = 'Howl Jr job fixture'
$form.Width = 400
$form.Height = 160
$edit = New-Object Windows.Forms.TextBox
$edit.AccessibleName = 'Customer name'
$edit.Dock = 'Top'
$edit.Add_TextChanged({ Set-Content -LiteralPath $env:HOWL_FIXTURE_OUT -Value $edit.Text -NoNewline })
$form.Controls.Add($edit)
[Windows.Forms.Application]::Run($form)
"#;

    /// Types the goal's name into the first text box the planner lists, then says done.
    struct FillFirstEdit {
        turn: usize,
    }

    impl planner_model::Model for FillFirstEdit {
        fn reply<'a>(
            &'a mut self,
            prompt: &planner_model::Prompt,
        ) -> Box<dyn Iterator<Item = std::result::Result<String, planner_model::ModelError>> + 'a>
        {
            self.turn += 1;
            let edit = prompt.user.lines().find_map(|row| {
                let mut cells = row.split('|');
                let id = cells.next()?.trim().parse::<u32>().ok()?;
                (cells.next()? == "edit").then_some(id)
            });
            let reply = match edit {
                Some(id) if self.turn == 1 => format!(
                    "{{\"step\":1,\"goal\":\"Customer name is Asha Rao\"}}\n{{\"act\":1,\"step\":1,\"do\":\"type\",\"control\":{id},\"text\":\"Asha Rao\"}}\n{{\"done\":\"Filled in.\"}}\n"
                ),
                Some(_) => "{\"done\":\"Filled in.\"}\n".to_owned(),
                None => "{\"ask\":\"No text box listed.\"}\n".to_owned(),
            };
            Box::new(std::iter::once(Ok(reply)))
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn a_background_job_sets_text_in_a_window_while_another_window_keeps_the_focus() -> Result<()> {
        use crate::jobs::{EndKind, JobLimits, JobPeople, Progress, run_job};
        use std::process::{Command, Stdio};

        let out = env::temp_dir().join(format!("howl-jr-fixture-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&out);
        /// Closes the fixture however the test ends.
        struct Fixture(std::process::Child);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let fixture = Fixture(
            Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-STA",
                    "-Command",
                    JOB_FIXTURE,
                ])
                .env("HOWL_FIXTURE_OUT", &out)
                .stdout(Stdio::null())
                .spawn()
                .expect("launch the Windows Forms fixture"),
        );
        let started = Instant::now();
        let form = loop {
            let found = unsafe { FindWindowW(None, w!("Howl Jr job fixture")) };
            if let Ok(form) = found
                && !form.is_invalid()
            {
                break form;
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "the fixture window opens"
            );
            thread::sleep(Duration::from_millis(100));
        };
        // The form exists before it is shown, and showing it activates it. Wait for that
        // to settle so the window below is in front before the job starts, not after.
        while !unsafe { IsWindowVisible(form) }.as_bool() {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "the fixture window shows"
            );
            thread::sleep(Duration::from_millis(100));
        }
        thread::sleep(Duration::from_millis(500));
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(plain_window),
                hInstance: instance,
                lpszClassName: w!("HowlPCJobFocusTest"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let other = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                w!("The window the user works in"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                500,
                100,
                400,
                300,
                None,
                None,
                Some(instance),
                None,
            )?;
            bring_to_front(other);
            thread::sleep(Duration::from_millis(300));
            assert_eq!(
                GetForegroundWindow(),
                other,
                "the window the user works in is in front before the job starts"
            );

            let target = TargetWindow {
                hwnd: form.0 as isize,
                title: "Howl Jr job fixture".into(),
            };
            let mut desk = planner::LiveDesk::for_target(&target).expect("read the fixture window");
            let mut questions = Vec::new();
            let end = run_job(
                1,
                "fill in the customer name Asha Rao",
                &mut FillFirstEdit { turn: 0 },
                &mut desk,
                JobPeople {
                    ask: &mut |question, _reason| {
                        questions.push(question.to_owned());
                        None
                    },
                    log: &|_| {},
                    stopped: &|| false,
                    model_on: &|| true,
                    limits: JobLimits::default(),
                    progress: &Progress::default(),
                    changed: &|| {},
                },
                &howlpc::planner::SystemClock::default(),
                Duration::from_millis(750),
            );
            let front = GetForegroundWindow();
            let front_title = window_text(front);
            let typed = std::fs::read_to_string(&out).unwrap_or_default();

            DestroyWindow(other)?;
            UnregisterClassW(class.lpszClassName, Some(instance))?;
            drop(fixture);
            let _ = std::fs::remove_file(&out);

            assert!(questions.is_empty(), "{questions:?}");
            assert_eq!(end.kind, EndKind::Finished, "{}", end.message);
            assert_eq!(typed, "Asha Rao", "the job set the text in its window");
            assert_eq!(
                front, other,
                "the window the user works in kept the focus, but {front_title:?} has it"
            );
            Ok(())
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn a_job_question_opens_without_taking_the_focus_and_stop_closes_it() -> Result<()> {
        use crate::safety_controls::StopCheck;
        use std::sync::{Arc, atomic::AtomicBool};

        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(plain_window),
                hInstance: instance,
                lpszClassName: w!("HowlPCJobQuestionFocusTest"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let other = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                w!("The window the user types in"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                500,
                100,
                400,
                300,
                None,
                None,
                Some(instance),
                None,
            )?;
            bring_to_front(other);
            thread::sleep(Duration::from_millis(300));
            assert_eq!(GetForegroundWindow(), other, "the test window is in front");

            let stop = Arc::new(AtomicBool::new(false));
            let asking = {
                let stop = StopCheck::job(stop.clone());
                thread::spawn(move || {
                    safety::ask_without_focus(
                        "Howl Jr job 1 (\"test\") wants to press Send. Run this step?",
                        CONFIRM_TIMEOUT,
                        &stop,
                    )
                })
            };
            let started = Instant::now();
            let question = loop {
                if let Ok(found) = FindWindowW(w!("HowlPCJobQuestion"), None)
                    && !found.is_invalid()
                    && IsWindowVisible(found).as_bool()
                {
                    break found;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "the question opens"
                );
                thread::sleep(Duration::from_millis(50));
            };
            thread::sleep(Duration::from_millis(300));
            let front = GetForegroundWindow();
            let front_title = window_text(front);
            stop.store(true, Ordering::SeqCst);
            let answer = asking.join().expect("the question's thread ends");
            let closed = !IsWindow(Some(question)).as_bool();
            let _ = DestroyWindow(other);
            let _ = UnregisterClassW(class.lpszClassName, Some(instance));

            assert_eq!(
                front, other,
                "the question left the focus where it was, but {front_title:?} has it"
            );
            assert_eq!(answer, Answer::Stopped);
            assert!(closed, "Stop closed the question");

            let quiet = StopCheck::job(Arc::new(AtomicBool::new(false)));
            assert_eq!(
                safety::ask_without_focus("Nobody answers this.", Duration::from_secs(1), &quiet),
                Answer::TimedOut,
                "an unanswered question is a no"
            );
        }
        Ok(())
    }

    #[test]
    fn only_button_clicks_become_control_events() {
        let change = (EN_CHANGE as usize) << 16;
        assert_eq!(control_notification(WPARAM(WIZ_NEXT)), Some(WIZ_NEXT));
        assert_eq!(control_notification(WPARAM(RUN)), Some(RUN));
        assert_eq!(control_notification(WPARAM(RUN | change)), None);
    }

    #[test]
    fn command_box_and_wizard_advertise_their_default_buttons() -> Result<()> {
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: CLASS,
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let layout = Layout { instance, dpi: 96 };
            let command = layout.window(w!("Howl test command"), 520, 100)?;
            let before = SendMessageW(command, DM_GETDEFID, None, None);
            layout.button(
                command,
                w!("&Run"),
                [8, 8, 100, 30],
                RUN,
                HFONT::default(),
                true,
            )?;
            let after_command = SendMessageW(command, DM_GETDEFID, None, None);

            let wizard = layout.window(w!("Howl test wizard"), 560, 100)?;
            layout.button(
                wizard,
                w!("&Next"),
                [8, 8, 100, 30],
                WIZ_NEXT,
                HFONT::default(),
                true,
            )?;
            let after_wizard = SendMessageW(wizard, DM_GETDEFID, None, None);

            DestroyWindow(command)?;
            DestroyWindow(wizard)?;
            UnregisterClassW(CLASS, Some(instance))?;

            assert_eq!(before.0, 0);
            assert_eq!(after_command.0 & 0xffff, RUN as isize);
            assert_eq!(after_command.0 >> 16, DC_HASDEFID as isize);
            assert_eq!(after_wizard.0 & 0xffff, WIZ_NEXT as isize);
            assert_eq!(after_wizard.0 >> 16, DC_HASDEFID as isize);
            Ok(())
        }
    }

    #[test]
    fn a_spoken_stop_is_heard_only_while_a_command_runs() {
        assert_eq!(listening_mode(false, false, false), ListenMode::Off);
        assert_eq!(listening_mode(true, false, false), ListenMode::Stop);
        assert_eq!(listening_mode(false, true, false), ListenMode::Stop);
        assert_eq!(listening_mode(false, false, true), ListenMode::Open);
        assert_eq!(listening_mode(true, false, true), ListenMode::Stop);
    }

    /// Two Esc taps, as the low-level keyboard hook sees them.
    unsafe fn double_escape() {
        let key = |time: u32| KBDLLHOOKSTRUCT {
            vkCode: u32::from(VK_ESCAPE.0),
            time,
            ..Default::default()
        };
        let now = unsafe { GetTickCount() };
        for (message, time) in [
            (WM_KEYDOWN, now),
            (WM_KEYUP, now),
            (WM_KEYDOWN, now + 100),
            (WM_KEYUP, now + 100),
        ] {
            let key = key(time);
            unsafe {
                stop_key_hook(
                    0,
                    WPARAM(message as usize),
                    LPARAM(&key as *const _ as isize),
                );
            }
        }
    }

    /// A spoken stop and Esc twice cancel the same way: the listener posts STOP_EVENT
    /// for a stop phrase, and this drives the real Esc-twice hook and finds that same
    /// message. The tray answers STOP_EVENT in one place, whatever posted it.
    #[test]
    #[ignore = "requires a Windows message queue: the Windows CI job runs it with --ignored"]
    fn a_spoken_stop_matches_esc_twice() {
        let _stop = stop_test();
        unsafe {
            let instance = GetModuleHandleW(None).expect("the test module");
            let class = w!("Howl stop test");
            let registered = WNDCLASSW {
                lpfnWndProc: Some(plain_window),
                hInstance: HINSTANCE(instance.0),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&registered);
            let window = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                w!("Howl stop test"),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(HINSTANCE(instance.0)),
                None,
            )
            .expect("a test window");

            *STOP_TAP.lock().unwrap_or_else(PoisonError::into_inner) = DoubleTap::new();
            STOP_WINDOW.store(window.0 as isize, Ordering::Relaxed);
            double_escape();
            STOP_WINDOW.store(0, Ordering::Relaxed);

            let mut msg = MSG::default();
            let posted =
                PeekMessageW(&mut msg, Some(window), STOP_EVENT, STOP_EVENT, PM_REMOVE).as_bool();
            assert!(posted, "Esc twice posted the stop message");
            assert_eq!(msg.message, STOP_EVENT);

            // The listener posts the very same message for a spoken stop.
            let _ = PostMessageW(Some(window), STOP_EVENT, WPARAM(0), LPARAM(0));
            let mut msg = MSG::default();
            assert!(
                PeekMessageW(&mut msg, Some(window), STOP_EVENT, STOP_EVENT, PM_REMOVE).as_bool()
            );
            assert_eq!(msg.message, STOP_EVENT);

            let _ = DestroyWindow(window);
            let _ = UnregisterClassW(class, Some(HINSTANCE(instance.0)));
        }
    }

    #[test]
    #[ignore = "requires Windows: the Windows CI job runs it with --ignored"]
    fn updating_the_tooltip_keeps_the_tray_icon_and_menu_after_explorer_restarts() {
        // Explorer's restart re-adds the icon from the same data, so a tooltip change
        // must keep the icon and callback flags.
        let mut tray = NOTIFYICONDATAW {
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            ..Default::default()
        };
        set_tip(&mut tray, "Howl is listening");
        for flag in [NIF_MESSAGE, NIF_ICON, NIF_TIP, NIF_SHOWTIP] {
            assert!(tray.uFlags.contains(flag), "kept {flag:?}");
        }
        let tip: String = tray
            .szTip
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| char::from(*c as u8))
            .collect();
        assert_eq!(tip, "Howl is listening");
    }

    #[test]
    #[ignore = "requires Windows: the Windows CI job runs it with --ignored"]
    fn done_status_is_not_speaking() {
        // SAPI reports a finished reply as SPRS_DONE (1), not as 0: only the
        // SPRS_IS_SPEAKING bit (2) means sound is still coming out.
        use howlpc::voice::windows::is_speaking;
        assert!(!is_speaking(0), "a silent voice");
        assert!(!is_speaking(1), "SPRS_DONE: the reply has finished");
        assert!(is_speaking(2), "SPRS_IS_SPEAKING");
        assert!(is_speaking(3), "speaking while the last words finish");
    }
}
