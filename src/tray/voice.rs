use howlpc::{
    commands,
    core::contract::StepOutcome,
    llm::server::IDLE_UNLOAD,
    overlay::contract::WolfState,
    skills::session::Journal,
    uia::contract::{Bounds, Snapshot, TreeQuality},
    voice::{contract::VoiceUnavailable, diag, windows::DesktopVoice},
};
use std::{
    env,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_MENU, VK_SPACE,
};

use crate::{
    activity_log::Entry,
    live::{self, TargetWindow},
    planner::{self, Question},
    push_to_talk::IdleVoice,
    safety_controls::{GuardedPresenter, PREVIEW_DWELL, TaskControls},
    shell::{ConfirmationDetail, PendingClarification, Presenter, Preview, StepResult},
    skills::{self, Recorder},
    skills_confirm::SavedStepQuestion,
};

const STOP_POLL: Duration = Duration::from_millis(15);
const LOADING_VOICE: &str = "Loading voice...";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HoldMode {
    Hotkey,
    Button,
}

pub(super) enum Job {
    /// Listen while the shortcut or button is held, then run what was heard.
    Listen(HoldMode),
    /// Run a typed instruction.
    Typed(String),
    /// Run the one action the user has just approved.
    Approved(Box<ConfirmationDetail>),
    /// Replay the saved task with this name.
    Replay(String),
}

pub(super) struct Request {
    pub id: u64,
    pub target: Option<TargetWindow>,
    pub pending: Option<PendingClarification>,
    /// The instruction answers the planner's open question in this window.
    pub answer: bool,
    pub job: Job,
}

pub(super) struct Update {
    /// The request this update belongs to.
    pub id: u64,
    pub kind: UpdateKind,
}

pub(super) enum UpdateKind {
    CaptureStarted,
    Released,
    Preview(Preview),
    /// What a saved-task replay is doing, with the wolf to show.
    Wolf(WolfState, String),
    /// A saved-task replay asks about a risky step; the window thread answers.
    Confirm(Box<SavedStepQuestion>),
    /// A step of a multi-step task waits for the user's yes or no.
    Ask(planner::Ask),
    /// A sentence to say aloud before a box the worker opens itself.
    Say(&'static str),
    Finished(Box<Finished>),
}

pub(super) struct Finished {
    pub outcome: Option<StepOutcome>,
    pub detail: String,
    pub clarification: Option<PendingClarification>,
    pub confirmation: Option<ConfirmationDetail>,
    pub bounds: Option<Bounds>,
    pub target: Option<TargetWindow>,
    /// Speech could not be captured at all, so typing is the way to give the instruction.
    pub voice_unavailable: bool,
    /// The wolf to show with the result, when the hint alone does not say.
    pub wolf: Option<WolfState>,
    /// The planner's model asked the user a question in `target`.
    pub question: bool,
    /// A step of the command already acted before it finished.
    pub executed_any: bool,
}

impl Finished {
    fn without_action(target: Option<TargetWindow>, detail: impl Into<String>) -> Self {
        Self {
            outcome: None,
            detail: detail.into(),
            clarification: None,
            confirmation: None,
            bounds: None,
            target,
            voice_unavailable: false,
            wolf: None,
            question: false,
            executed_any: false,
        }
    }

    fn from_step(target: TargetWindow, result: StepResult) -> Self {
        Self {
            executed_any: result.executed_any,
            outcome: Some(result.outcome),
            detail: result.message,
            clarification: result.clarification,
            confirmation: result.confirmation,
            bounds: result.bounds,
            target: Some(target),
            voice_unavailable: false,
            wolf: None,
            question: false,
        }
    }

    fn from_task(target: TargetWindow, result: StepResult, question: bool) -> Self {
        Self {
            question,
            ..Self::from_step(target, result)
        }
    }
}

enum WorkerMessage {
    Start(Box<Request>),
    Unload(mpsc::SyncSender<()>),
}

/// The tray's one command thread. Spoken, typed and approved requests run here in turn,
/// so two commands never drive a window at the same time.
pub(super) struct Worker {
    start: Sender<WorkerMessage>,
    updates: Receiver<Update>,
    stopping: Arc<AtomicBool>,
    release_button: Arc<AtomicBool>,
    stopped_through: Arc<AtomicU64>,
}

impl Worker {
    pub fn new(controls: Arc<TaskControls>) -> std::io::Result<Self> {
        let (start, requests) = mpsc::channel();
        let (sender, updates) = mpsc::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let release_button = Arc::new(AtomicBool::new(false));
        let stopped_through = controls.stopped_through.clone();
        let stop = stopping.clone();
        let release = release_button.clone();
        let stopped = stopped_through.clone();
        thread::Builder::new()
            .name("howl-tray-voice".into())
            .spawn(move || work(requests, sender, &stop, &release, &stopped, &controls))?;
        Ok(Self {
            start,
            updates,
            stopping,
            release_button,
            stopped_through,
        })
    }

    pub fn start(&self, request: Request) -> bool {
        self.release_button.store(false, Ordering::Relaxed);
        self.start
            .send(WorkerMessage::Start(Box::new(request)))
            .is_ok()
    }

    pub fn release_button(&self) {
        self.release_button.store(true, Ordering::Relaxed);
    }

    /// Stop the request with this id, and any earlier one, before its next action.
    pub fn stop(&self, id: u64) {
        self.stopped_through.fetch_max(id, Ordering::Relaxed);
    }

    pub fn unload(&self) {
        self.release_button.store(true, Ordering::Relaxed);
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        if self.start.send(WorkerMessage::Unload(done_tx)).is_ok() {
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
        }
    }

    pub fn update(&self) -> Result<Update, TryRecvError> {
        self.updates.try_recv()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        self.release_button.store(true, Ordering::Relaxed);
    }
}

/// Shows each action on the tray's overlay before it runs, and lets the stop key
/// cancel it while it is only being shown. An approved action is shown for the same
/// second: it is the last chance to stop it, and the window's text read before that
/// second is what keeps a ticking clock from counting as the action's effect.
/// A command paused because the user touched the mouse or keyboard waits here before
/// its next action, and each step is written to the activity log.
struct LivePresenter<'a> {
    show: &'a dyn Fn(Preview),
    stopped: &'a dyn Fn() -> bool,
    controls: &'a TaskControls,
}

impl Presenter for LivePresenter<'_> {
    fn about_to_act(&mut self, preview: &Preview) -> bool {
        self.guarded().about_to_act(preview)
    }

    fn step_done(&mut self, clause: &str, report: &howlpc::core::contract::Report) {
        self.guarded().step_done(clause, report);
    }

    fn step_done_naming(
        &mut self,
        clause: &str,
        report: &howlpc::core::contract::Report,
        control: &str,
    ) {
        self.guarded().step_done_naming(clause, report, control);
    }

    fn stopped(&self) -> bool {
        (self.stopped)()
    }

    fn paused(&self) -> bool {
        self.controls.pause.is_paused()
    }
}

impl LivePresenter<'_> {
    fn guarded(&self) -> GuardedPresenter<'_> {
        GuardedPresenter {
            show: self.show,
            stopped: self.stopped,
            controls: self.controls,
            dwell: PREVIEW_DWELL,
            poll: STOP_POLL,
        }
    }
}

fn voice_paths(
    local_app_data: Option<PathBuf>,
    dll: Option<PathBuf>,
    model: Option<PathBuf>,
) -> Option<(PathBuf, PathBuf)> {
    let home = local_app_data.map(|root| root.join("HowlPC").join("voice"));
    let default = |name| home.as_ref().map(|root| root.join(name));
    Some((
        dll.or_else(|| default("libvosk.dll"))?,
        model.or_else(|| default("vosk-model-small-en-us-0.15"))?,
    ))
}

const SETUP_UNAVAILABLE: &str =
    "Offline voice model not found. Install Vosk into %LOCALAPPDATA%\\HowlPC\\voice.";
const MICROPHONE_UNAVAILABLE: &str =
    "Could not capture speech. Check your microphone and try again.";
const NO_TARGET: &str = "No active app window found. Click an app window and try again.";

fn microphone_unavailable(error: &dyn std::error::Error) -> String {
    let detail = diag::last_error().unwrap_or_else(|| {
        let message = error.to_string();
        diag::record_error("tray.voice", &message);
        message
    });
    diag::format_capture_failure(MICROPHONE_UNAVAILABLE, Some(&detail))
}

fn load() -> Result<DesktopVoice, String> {
    let vocabulary = commands::vocabulary(&Snapshot {
        version: 0,
        quality: TreeQuality::Usable,
        elements: Vec::new(),
    });
    let root = howlpc::voice::setup::default_voice_root();
    if let howlpc::voice::setup::VoiceInstallStatus::Ready(paths) =
        howlpc::voice::setup::detect_configured_voice_install(root.as_deref())
    {
        match DesktopVoice::load(&paths.dll, &paths.model, &vocabulary) {
            Ok(voice) => return Ok(voice),
            Err(error) if error.is::<VoiceUnavailable>() => {
                return Err(microphone_unavailable(error.as_ref()));
            }
            Err(error) => {
                diag::record_error("tray.load", &error.to_string());
            }
        }
    }
    let (dll, model) = voice_paths(
        env::var_os("LOCALAPPDATA").map(PathBuf::from),
        env::var_os("VOSK_DLL").map(PathBuf::from),
        env::var_os("VOSK_MODEL").map(PathBuf::from),
    )
    .ok_or_else(|| SETUP_UNAVAILABLE.to_string())?;
    DesktopVoice::load(&dll, &model, &vocabulary).map_err(|error| {
        if error.is::<VoiceUnavailable>() {
            microphone_unavailable(error.as_ref())
        } else {
            diag::record_error("tray.load", &error.to_string());
            SETUP_UNAVAILABLE.to_string()
        }
    })
}

pub(super) fn shortcut_held() -> bool {
    [VK_CONTROL, VK_MENU, VK_SPACE]
        .into_iter()
        .all(|key| unsafe { GetAsyncKeyState(key.0.into()) }.is_negative())
}

fn work(
    requests: Receiver<WorkerMessage>,
    updates: Sender<Update>,
    stopping: &AtomicBool,
    release_button: &AtomicBool,
    stopped_through: &AtomicU64,
    controls: &TaskControls,
) {
    let mut voice = IdleVoice::new(IDLE_UNLOAD);
    let mut journal = Journal::default();
    let mut tasks = planner::Tasks::default();
    loop {
        let message = match voice.wait(Instant::now()) {
            Some(left) => match requests.recv_timeout(left) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match requests.recv() {
                Ok(message) => message,
                Err(_) => break,
            },
        };
        if stopping.load(Ordering::Relaxed) {
            break;
        }
        let request = match message {
            WorkerMessage::Unload(done) => {
                voice.unload();
                let _ = done.send(());
                continue;
            }
            WorkerMessage::Start(request) => *request,
        };
        let id = request.id;
        let post = |kind| updates.send(Update { id, kind }).is_ok();
        let stopped =
            || stopping.load(Ordering::Relaxed) || stopped_through.load(Ordering::Relaxed) >= id;
        let show = |preview| {
            let _ = post(UpdateKind::Preview(preview));
        };
        let mut presenter = LivePresenter {
            show: &show,
            stopped: &stopped,
            controls,
        };
        let mut ask = |question: &Question| {
            planner::ask_on_ui(&|ask| post(UpdateKind::Ask(ask)), &stopped, question)
        };
        let log = |entry| controls.log.record(entry);
        let target = request.target;
        let post_skill = |kind| {
            let _ = post(kind);
        };
        let status = |text: &str| post_skill(UpdateKind::Wolf(WolfState::Working, text.to_owned()));
        let finished = match request.job {
            Job::Typed(text) => {
                match skills::handle(
                    &text,
                    &mut journal,
                    &mut presenter,
                    &controls.log,
                    &post_skill,
                    &stopped,
                ) {
                    Some(finished) => finished,
                    None => match target {
                        Some(target) => {
                            journal.begin(Instant::now());
                            let (target, result, question) = tasks.run(
                                &target,
                                &text,
                                false,
                                request.pending.as_ref(),
                                request.answer,
                                &mut Recorder::new(&mut presenter, &mut journal),
                                &mut ask,
                                &log,
                                &stopped,
                                &status,
                            );
                            if tasks.planned() {
                                journal.note_planned(Instant::now());
                            }
                            if let Some(note) = tasks.take_note() {
                                controls.log.record(Entry::note(&note));
                            }
                            Finished::from_task(target, result, question)
                        }
                        None => Finished::without_action(None, NO_TARGET),
                    },
                }
            }
            Job::Approved(confirmed) => match target {
                Some(target) => {
                    let (target, result) = live::run_approved(
                        &target,
                        &confirmed,
                        &mut Recorder::new(&mut presenter, &mut journal),
                    );
                    Finished::from_step(target, result)
                }
                None => Finished::without_action(None, NO_TARGET),
            },
            Job::Replay(name) => skills::replay_by_name(
                &name,
                &mut journal,
                &mut presenter,
                &controls.log,
                &post_skill,
                &stopped,
            ),
            Job::Listen(hold_mode) => {
                let loaded = voice.get_or_load(Instant::now(), || {
                    status(LOADING_VOICE);
                    load()
                });
                let listener = match loaded {
                    Ok(listener) => listener,
                    Err(detail) => {
                        if !post(UpdateKind::Finished(Box::new(Finished {
                            voice_unavailable: true,
                            ..Finished::without_action(target, detail)
                        }))) {
                            break;
                        }
                        continue;
                    }
                };
                let held = || {
                    !stopped()
                        && match hold_mode {
                            HoldMode::Hotkey => shortcut_held(),
                            HoldMode::Button => !release_button.load(Ordering::Relaxed),
                        }
                };
                let heard = listener.listen_while_held(
                    held,
                    || {
                        let _ = post(UpdateKind::CaptureStarted);
                    },
                    || {
                        let _ = post(UpdateKind::Released);
                    },
                );
                voice.listened(Instant::now());
                match heard {
                    _ if stopped() => Finished {
                        outcome: Some(StepOutcome::Stopped),
                        ..Finished::without_action(target, "Stopped. Nothing was run.")
                    },
                    Ok(Some(text)) => match skills::handle(
                        &text,
                        &mut journal,
                        &mut presenter,
                        &controls.log,
                        &post_skill,
                        &stopped,
                    ) {
                        Some(finished) => finished,
                        None => match target {
                            Some(target) => {
                                journal.begin(Instant::now());
                                let (target, result, question) = tasks.run(
                                    &target,
                                    &text,
                                    true,
                                    request.pending.as_ref(),
                                    request.answer,
                                    &mut Recorder::new(&mut presenter, &mut journal),
                                    &mut ask,
                                    &log,
                                    &stopped,
                                    &status,
                                );
                                if tasks.planned() {
                                    journal.note_planned(Instant::now());
                                }
                                if let Some(note) = tasks.take_note() {
                                    controls.log.record(Entry::note(&note));
                                }
                                Finished::from_task(target, result, question)
                            }
                            None => Finished::without_action(None, NO_TARGET),
                        },
                    },
                    Ok(None) => Finished::without_action(
                        target,
                        "No speech captured. Hold Ctrl+Alt+Space until you finish speaking.",
                    ),
                    Err(error) => Finished {
                        voice_unavailable: true,
                        ..Finished::without_action(target, microphone_unavailable(error.as_ref()))
                    },
                }
            }
        };
        if !post(UpdateKind::Finished(Box::new(finished))) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn overrides_either_vosk_path_independently_of_the_profile() {
        let profile = PathBuf::from("C:/Users/José/AppData/Local");
        let home = profile.join("HowlPC").join("voice");
        let default_dll = home.join("libvosk.dll");
        let default_model = home.join("vosk-model-small-en-us-0.15");
        let dll = PathBuf::from("C:/vosk/libvosk.dll");
        let model = PathBuf::from("C:/vosk/model");
        assert_eq!(
            voice_paths(Some(profile.clone()), None, None),
            Some((default_dll.clone(), default_model.clone()))
        );
        assert_eq!(
            voice_paths(Some(profile.clone()), None, Some(model.clone())),
            Some((default_dll, model.clone()))
        );
        assert_eq!(
            voice_paths(Some(profile), Some(dll.clone()), None),
            Some((dll.clone(), default_model))
        );
        assert_eq!(
            voice_paths(None, Some(dll.clone()), Some(model.clone())),
            Some((dll, model))
        );
        assert_eq!(voice_paths(None, None, None), None);
    }

    #[test]
    fn an_approved_action_is_shown_for_the_full_second_and_can_still_be_stopped() {
        let preview = Preview {
            text: "Clicking \"Delete draft\"".into(),
            bounds: None,
            approved: true,
        };
        let show = |_| {};
        let started = Instant::now();
        let never = || false;
        let controls = TaskControls::new(crate::activity_log::ActivityLog::new(None));
        let mut presenter = LivePresenter {
            show: &show,
            stopped: &never,
            controls: &controls,
        };
        assert!(presenter.about_to_act(&preview));
        assert!(started.elapsed() >= PREVIEW_DWELL);

        let started = Instant::now();
        let after_a_moment = || started.elapsed() >= Duration::from_millis(200);
        let mut presenter = LivePresenter {
            show: &show,
            stopped: &after_a_moment,
            controls: &controls,
        };
        assert!(!presenter.about_to_act(&preview));
    }
}
