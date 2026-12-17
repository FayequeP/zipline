use crate::{
    activity_log::{ActivityLog, Answer, Entry},
    instance::Instance,
    live::{self, TargetWindow},
    models_window, planner,
    push_to_talk::{DoubleTap, Event, Status},
    reply_speech::{self, Queued, ReplyVoice},
    safety_controls::{
        CONFIRM_TIMEOUT, PAUSED_HINT, StopCheck, TaskControls,
        native::{self as safety, SafetyControls},
    },
    shell::{self, ConfirmationDetail, PendingClarification},
    skills::{self as saved, MenuChoice},
    skills_confirm::SavedStepQuestion,
    speaker,
    voice::{self, Finished, HoldMode, Job, Request, UpdateKind, Worker},
    wizard::{
        self, LaunchOptions, MicTestOutcome, PracticeState, VoiceDownloadState, WizardState,
        WizardStep,
    },
    wolf,
};
use howlpc::{
    actions::{FixtureExecutor, contract::Operation},
    core::contract::{SplitScope, StepOutcome},
    overlay::{
        WindowsOverlay,
        contract::{Overlay, TargetRect, WolfState},
    },
    uia::{
        FixtureUi,
        contract::{Bounds, Element, ElementRef, Role, Snapshot, TreeQuality},
    },
    verification::contract::Verification,
    voice::{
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
                NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_SETVERSION,
                NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
                ShellExecuteW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{Error, PCWSTR, Result, w},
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
const WORKER_EVENT: u32 = WM_APP + 6;
const STOP_EVENT: u32 = WM_APP + 7;
const HOTKEY: i32 = 1;
const STOP_WHILE_HELD_HOTKEY: i32 = 3;
/// A press of the shortcut released within this time opens the typed box instead of
/// being treated as push to talk.
const TAP_LIMIT: Duration = Duration::from_millis(350);
const STILL_WORKING: &str = "Still working on the last command. Press Esc twice to stop it.";
const TYPING_PROMPT: &str = "Type what to do, then press Enter. Esc closes this box.";
const VOICE_TIMER: usize = 1;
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
const SPEAK_REPLIES: usize = 114;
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
    DownloadProgress(DownloadProgress),
    DownloadFinished(std::result::Result<VoicePaths, SetupError>),
    MicLevel(u8),
    MicFinished(std::result::Result<u8, MicStatus>),
    PracticeStarted,
    PracticePartial(String),
    PracticeFinished(std::result::Result<Option<String>, String>),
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
    tray: NOTIFYICONDATAW,
    hotkey: bool,
    voice: Option<Worker>,
    overlay: Option<WindowsOverlay>,
    voice_status: Status,
    voice_hint_detail: Option<String>,
    hint_target: Option<TargetRect>,
    /// The wolf for a request that stopped for input: how it ended, or Asking while
    /// the confirmation box is open.
    ended_wolf: WolfState,
    hide_hint_at: Option<Instant>,
    target: Option<TargetWindow>,
    pending_clarification: Option<(isize, PendingClarification)>,
    /// The window where the planner's model asked a question, and when.
    task_question: Option<(isize, Instant)>,
    /// The request whose updates are shown. Updates from any other request are dropped.
    active_request: u64,
    last_request: u64,
    /// When the shortcut went down, until it is known to be a tap or a hold.
    shortcut_pressed_at: Option<Instant>,
    /// Why speech could not be captured, held back until the press is known to be a hold.
    voice_note: Option<String>,
    /// The command that is running or just finished was typed.
    typed: bool,
    stop_keys: Option<StopKeys>,
    /// A finished command's step question is open, so Stop still applies to it.
    asking: bool,
    /// Pause and log state shared with the command thread.
    controls: Arc<TaskControls>,
    /// The Stop bar and the input hooks that pause a command.
    safety: SafetyControls,
    /// The wolf a running saved-task replay asked for, such as Asking while its
    /// confirmation box is open; shown instead of the status's wolf.
    wolf: Option<WolfState>,
    /// The saved task names in the tray menu that is open.
    menu_tasks: Vec<String>,
    /// Says each reply aloud while "Speak replies" is on.
    replies: ReplyVoice<Queued>,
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

            let mut tray = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: command,
                uID: 1,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
                uCallbackMessage: TRAY_CALLBACK,
                hIcon: icon,
                ..Default::default()
            };
            let tooltip = wide(if hotkey {
                "Howl · Ctrl+Alt+Space: tap to type, hold to talk"
            } else {
                "Howl"
            });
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

            let app = Self {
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
                ended_wolf: WolfState::Idle,
                hide_hint_at: None,
                target: None,
                pending_clarification: None,
                task_question: None,
                active_request: 0,
                last_request: 0,
                shortcut_pressed_at: None,
                voice_note: None,
                typed: false,
                stop_keys: None,
                asking: false,
                safety: SafetyControls::new(command, STOP_EVENT, controls.clone()),
                controls,
                wolf: None,
                menu_tasks: Vec::new(),
                replies: ReplyVoice::new(
                    speaker::start(),
                    reply_speech::load_setting(reply_speech::setting_path().as_deref()),
                ),
                _fonts: fonts,
                first_run_marker,
                voice_root,
                wizard: RefCell::new(wizard_state),
                mic_cancel: RefCell::new(Arc::new(AtomicBool::new(false))),
                voice_release: RefCell::new(Arc::new(AtomicBool::new(false))),
                voice_cancel: RefCell::new(Arc::new(AtomicBool::new(false))),
                worker_tx,
                worker_rx,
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
                    CONTROL_EVENT => self.control_event(msg.wParam.0, msg.lParam.0),
                    _ if self.keyboard(&msg) => {}
                    _ => {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                self.show_safety_changes();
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
            None => "Target: No active app window found.".into(),
        };
        unsafe { set_text(self.target_label, &text) };
    }

    fn pending_for(&self, hwnd: isize) -> Option<PendingClarification> {
        pending_for(self.pending_clarification.as_ref(), hwnd)
    }

    /// Give the worker a new request and make it the one whose updates are shown.
    fn send(&mut self, target: Option<TargetWindow>, job: Job) -> bool {
        if self.voice.is_none() {
            self.voice = Worker::new(self.controls.clone()).ok();
        }
        self.last_request += 1;
        self.active_request = self.last_request;
        self.controls
            .active
            .store(self.active_request, Ordering::SeqCst);
        let pending = target
            .as_ref()
            .and_then(|target| self.pending_for(target.hwnd));
        let answer = planner_answer(self.task_question.take(), target.as_ref());
        let timer = unsafe { SetTimer(Some(self.command), VOICE_TIMER, 15, None) } != 0;
        timer
            && self.voice.as_ref().is_some_and(|worker| {
                worker.start(Request {
                    id: self.active_request,
                    target,
                    pending,
                    answer,
                    job,
                })
            })
    }

    /// Stop following the active request and make sure it runs nothing further.
    fn abandon_request(&mut self) {
        if let Some(voice) = &self.voice {
            voice.stop(self.active_request);
        }
        self.active_request = 0;
        self.shortcut_pressed_at = None;
        self.voice_note = None;
    }

    fn clear_hint(&mut self) {
        self.wolf = None;
        self.hide_hint_at = None;
        self.voice_hint_detail = None;
        self.hint_target = None;
    }

    fn start_voice(&mut self, hold_mode: HoldMode) {
        if hold_mode == HoldMode::Button && self.voice_status == Status::Listening {
            if let Some(voice) = &self.voice {
                voice.release_button();
            }
            return;
        }
        if !self.voice_status.update(Event::Pressed) {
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
        self.abandon_request();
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
        self.task_question = None;
        if self.voice_status == Status::Typing && self.voice_status.update(Event::Dismissed) {
            self.render_voice_status();
        }
    }

    fn submit_typed(&mut self) {
        let text = unsafe { window_text(self.command_edit) };
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if self.voice_status != Status::Typing && !self.voice_status.update(Event::TypingOpened) {
            unsafe {
                set_text(
                    self.result,
                    "Still working on the last command. Press Esc twice to stop it.",
                )
            };
            return;
        }
        let Some(target) = self.user_window() else {
            unsafe {
                set_text(
                    self.result,
                    "No app window to act on. Click the app, then press Ctrl+Alt+Space.",
                )
            };
            return;
        };
        self.abandon_request();
        self.voice_status.update(Event::Submitted);
        self.clear_hint();
        self.typed = true;
        unsafe { hand_back(self.command, Some(&target)) };
        if self.overlay.is_none() {
            self.overlay = WindowsOverlay::new().ok();
        }
        self.render_voice_status();
        if !self.send(Some(target), Job::Typed(text.to_string())) {
            self.finish_unstarted();
        }
    }

    fn poll_voice(&mut self) {
        if let Some(deadline) = self.hide_hint_at {
            if Instant::now() >= deadline {
                self.hide_hint_at = None;
                let _ = unsafe { KillTimer(Some(self.command), VOICE_TIMER) };
                if self.voice_status.update(Event::Dismissed) {
                    self.voice_hint_detail = None;
                    self.hint_target = None;
                    self.render_voice_status();
                }
            }
            return;
        }
        if let Some(pressed) = self.shortcut_pressed_at {
            let tap = pressed.elapsed() < TAP_LIMIT;
            if tap && !voice::shortcut_held() {
                self.open_typing(None);
                return;
            }
            if !tap {
                self.shortcut_pressed_at = None;
                if let Some(note) = self.voice_note.take() {
                    self.open_typing(Some(&note));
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
                        self.wolf = None;
                        unsafe { set_text(self.result, &preview.text) };
                        self.voice_hint_detail = Some(preview.text);
                        self.hint_target = preview.bounds.map(target_rect);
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
                        self.wolf = Some(wolf);
                        self.render_voice_status();
                    }
                }
                UpdateKind::Confirm(question) => self.confirm_saved_step(*question),
                UpdateKind::Ask(ask) => self.answer_step(ask),
                UpdateKind::Say(sentence) => self.replies.reply(Some(sentence)),
                UpdateKind::Finished(finished) => {
                    self.finish(*finished);
                    return;
                }
            }
        }
    }

    fn finish(&mut self, finished: Finished) {
        if finished.voice_unavailable {
            // A tap asks for the typed box, so it needs no word about the microphone.
            if self.shortcut_pressed_at.is_some() {
                self.voice_note = Some(finished.detail);
            } else {
                self.open_typing_on(Event::VoiceFailed, Some(&finished.detail));
            }
            return;
        }
        self.shortcut_pressed_at = None;
        if !self.voice_status.update(Event::Finished(finished.outcome)) {
            return;
        }
        self.ended_wolf = finished
            .wolf
            .unwrap_or_else(|| wolf::finished(finished.outcome));
        self.wolf = None;
        // The question is spoken only when its box will show.
        let asks = finished
            .confirmation
            .as_ref()
            .filter(|_| finished.target.is_some());
        self.replies.reply(
            reply_speech::finished(finished.outcome, finished.wolf, finished.question, asks)
                .as_deref(),
        );
        unsafe { set_text(self.result, &finished.detail) };
        self.hint_target = finished.bounds.map(target_rect);
        self.task_question = finished
            .question
            .then(|| {
                finished
                    .target
                    .as_ref()
                    .map(|window| (window.hwnd, Instant::now()))
            })
            .flatten();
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
            self.replies.reply(reply_speech::answered(answer));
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
                self.ended_wolf = if answer == Answer::Stopped {
                    WolfState::Stopped
                } else {
                    WolfState::NotConfirmed
                };
                self.render_voice_status();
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
            self.open_typing(Some(&finished.detail));
            return;
        }
        self.voice_hint_detail = Some(finished.detail);
        self.render_voice_status();
        self.schedule_hide(if self.voice_status == Status::Done {
            3
        } else {
            6
        });
    }

    /// A multi-step task waits for a yes or no before a step runs.
    fn answer_step(&mut self, ask: planner::Ask) {
        self.voice_hint_detail = Some("Waiting for your answer".into());
        self.render_voice_status();
        self.replies
            .reply(Some(&reply_speech::step_question(ask.reason)));
        let stop = self.controls.stop_check(self.active_request);
        let answer = unsafe {
            safety::confirm_timed(self.command, &ask.question, CONFIRM_TIMEOUT, &stop, || {
                await_second_escape(&stop)
            })
        };
        // The task's own result is said when it ends.
        self.replies.reply(None);
        if answer == Answer::Stopped {
            self.controls.log.record(Entry::stopped_step_question());
        }
        ask.answer(answer);
    }

    fn schedule_hide(&mut self, seconds: u64) {
        self.hide_hint_at = Some(Instant::now() + Duration::from_secs(seconds));
        let _ = unsafe { SetTimer(Some(self.command), VOICE_TIMER, seconds as u32 * 1000, None) };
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
        self.task_question = None;
        if self.voice_status.is_active() {
            self.safety.stopping();
            self.controls.log.record(Entry::note("stopped by you"));
        }
        match self.voice_status {
            Status::Starting | Status::Listening => {
                self.abandon_request();
                self.voice_status.update(Event::Stopped);
                self.ended_wolf = WolfState::Stopped;
                self.replies.reply(reply_speech::answered(Answer::Stopped));
                let detail = "Stopped. Nothing was run.";
                unsafe { set_text(self.result, detail) };
                self.voice_hint_detail = Some(detail.into());
                self.hint_target = None;
                self.render_voice_status();
                self.schedule_hide(3);
            }
            Status::Working => {
                if let Some(voice) = &self.voice {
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
        self.render_voice_status();
        self.replies.reply(Some(&reply_speech::step_question(
            reply_speech::impact_reason(question.request.impact),
        )));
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
        self.controls
            .log
            .record(question.entry(answer, CONFIRM_TIMEOUT.as_secs()));
        // The replay's own result is said when it ends.
        self.replies.reply(None);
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
                let owner = self.command;
                let replies = &mut self.replies;
                let reply = saved::delete_asking(Some(owner), &name, &mut |sentence| {
                    replies.reply(Some(sentence))
                });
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
            self.replies.reply(
                reply_speech::finished(None, Some(WolfState::Error), false, None).as_deref(),
            );
            let detail = "Howl could not start the command. Try again.";
            unsafe { set_text(self.result, detail) };
            self.voice_hint_detail = Some(detail.into());
            self.hint_target = None;
            self.render_voice_status();
            self.schedule_hide(6);
        }
    }

    fn render_voice_status(&mut self) {
        let button_label = match self.voice_status {
            Status::Listening => "Stop &listening (click when done)",
            Status::Working => "&Working...",
            _ => "&Push to talk (hold Ctrl+Alt+Space)",
        };
        unsafe { set_text(self.talk_button, button_label) };
        let stop_applies = self.voice_status.stop_applies(self.asking);
        self.set_stop_keys(stop_applies);
        self.safety.sync(
            stop_applies,
            self.voice_status == Status::Working,
            &self.controls.pause,
        );
        if let Some(overlay) = &mut self.overlay {
            match self.voice_status.hint(self.voice_hint_detail.as_deref()) {
                Some(hint) => {
                    let target = self.hint_target;
                    let shown = self.wolf.unwrap_or_else(|| {
                        wolf::shown(self.voice_status, target.is_some(), self.ended_wolf)
                    });
                    overlay.show_wolf(shown, hint, target);
                }
                None => overlay.hide(),
            }
        }
    }

    /// The stop keys are watched only while a command is listening or running, or its step
    /// question is open.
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
                    self.stop_active_audio();
                    if foreground == self.command {
                        self.close_typing();
                    }
                    let _ = ShowWindow(foreground, SW_HIDE);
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
                let speak_state = if self.replies.is_on() {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                AppendMenuW(menu, speak_state, SPEAK_REPLIES, w!("Speak replies"))?;
                AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
                let stop_state = if self.voice_status.is_active() {
                    MF_STRING
                } else {
                    MF_STRING | MF_GRAYED
                };
                AppendMenuW(menu, stop_state, STOP, w!("Stop current command"))?;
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
                TALK => self.start_voice(HoldMode::Button),
                RUN => self.submit_typed(),
                STOP => self.stop_command(),
                ACTIVITY_LOG => self.open_activity_log(),
                CLEAR_LOG => self.clear_activity_log(),
                SPEAK_REPLIES => self.toggle_speak_replies(),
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
                    self.stop_active_audio();
                    if !IsWindowVisible(self.command).as_bool() {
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
                show(self.command, self.command_edit);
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

    /// Turn "Speak replies" on or off. The change holds now even if it cannot be saved.
    unsafe fn toggle_speak_replies(&mut self) {
        let on = !self.replies.is_on();
        self.replies.set_on(on);
        let saved = reply_speech::setting_path()
            .is_some_and(|path| reply_speech::save_setting(&path, on).is_ok());
        if !saved {
            unsafe {
                MessageBoxW(
                    Some(self.command),
                    w!("Howl could not save this setting. It applies until Howl closes."),
                    w!("Howl · Speak replies"),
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

    unsafe fn open_wizard(&self, step: Option<WizardStep>) {
        unsafe {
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

    unsafe fn wizard_primary_action(&self) {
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
                WizardStep::Welcome
                | WizardStep::TryIt
                | WizardStep::QuickGuide
                | WizardStep::Models => {}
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

    unsafe fn wizard_back(&self) {
        unsafe {
            self.stop_active_audio();
            if self.wizard.borrow_mut().go_back() {
                self.render_wizard();
            }
        }
    }

    unsafe fn wizard_next(&self) {
        unsafe {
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

    unsafe fn finish_wizard(&self, _skipped: bool) {
        unsafe {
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

/// Whether a request to `target` answers the planner's open question.
fn planner_answer(question: Option<(isize, Instant)>, target: Option<&TargetWindow>) -> bool {
    question.zip(target).is_some_and(|((hwnd, at), target)| {
        hwnd == target.hwnd && at.elapsed() < planner::ANSWER_WINDOW
    })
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
            original_command: "click Delete".into(),
            spoken: false,
            remaining: String::new(),
            guide: None,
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
}
