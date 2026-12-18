use howlpc::{
    commands,
    core::contract::{Proceed, StepOutcome},
    llm::server::{IDLE_UNLOAD, SharedModel},
    overlay::contract::WolfState,
    planner::{
        Clock, SystemClock,
        early::{self, Early, EarlyLaunches, EarlyStart},
    },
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
    activity_log::{Answer, Entry},
    again::{Again, Last},
    correction::CorrectionLine,
    guide::Tour,
    jobs::{self, JobEnd},
    live::{self, TargetWindow},
    planner::{self, Question},
    push_to_talk::IdleVoice,
    reply_speech,
    reply_speech::Speaking,
    safety_controls::{GuardedPresenter, PREVIEW_DWELL, PREVIEW_LIMIT, StopCheck, TaskControls},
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
    /// Run what the hands-free microphone heard, as push-to-talk would run it.
    Heard(String),
    /// Run the one action the user has just approved.
    Approved(Box<ConfirmationDetail>),
    /// Replay the saved task with this name.
    Replay(String),
    /// Start a Howl Jr background job toward this goal in the request's window.
    Background(String),
    /// The wizard's Try it demo: the built-in rules alone run its instruction in the
    /// scratch note it opened, which is the request's target.
    Demo,
}

/// What a Howl Jr background job tells the tray window, from the job's own thread.
pub(super) enum JobEvent {
    /// The job waits on a yes or no. The box closes when the job is stopped.
    Ask {
        number: u64,
        ask: planner::Ask,
        stop: StopCheck,
    },
    /// The job took a step or its question opened or closed: the job list changed.
    Changed,
    /// The job finished, failed, stopped, reached a limit, or paused needing the
    /// user's screen.
    Ended { number: u64, end: JobEnd },
}

/// Hands a [`JobEvent`] to the tray window and wakes it; false once the window is gone.
pub(super) type JobNotify = Arc<dyn Fn(JobEvent) -> bool + Send + Sync>;

pub(super) struct Request {
    pub id: u64,
    /// The line the user can correct this request on while it runs, shared with the
    /// window that shows the box.
    pub corrections: CorrectionLine,
    pub target: Option<TargetWindow>,
    pub pending: Option<PendingClarification>,
    /// The instruction answers the planner's open question in this window.
    pub answer: bool,
    /// Run in preview: each step waits for the user's Go, Skip or Stop. Saying "show me
    /// what you'd do" before an instruction also asks for it.
    pub preview: bool,
    /// Drive mode: text is typed in front, one character at a time.
    pub drive: bool,
    pub job: Job,
}

impl Request {
    /// Whether the request types in front. The Try it demo never does: it sets its text
    /// in the background, on Howl's own scratch note.
    fn drives(&self) -> bool {
        self.drive && !matches!(self.job, Job::Demo)
    }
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
    /// Say this fixed sentence aloud, from [`crate::reply_speech`].
    Speech(&'static str),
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
    /// A guide answer's steps, for the overlay to annotate.
    pub tour: Option<Tour>,
    /// The request ran in preview, so an approval or answer that follows it does too.
    pub preview: bool,
    /// What to say aloud instead of the outcome's own sentence: a fixed sentence from
    /// [`crate::reply_speech`], never text from a window, model or instruction.
    pub speech: Option<&'static str>,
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
            tour: None,
            preview: false,
            speech: None,
        }
    }

    fn from_step(target: Option<TargetWindow>, result: StepResult) -> Self {
        Self {
            executed_any: result.executed_any,
            outcome: Some(result.outcome),
            detail: result.message,
            clarification: result.clarification,
            confirmation: result.confirmation,
            bounds: result.bounds,
            target,
            voice_unavailable: false,
            wolf: None,
            question: false,
            tour: result.tour,
            preview: false,
            speech: reply_speech::step_outcome(result.outcome, result.executed_any),
        }
    }

    fn from_task(target: Option<TargetWindow>, result: StepResult, question: bool) -> Self {
        Self {
            question,
            ..Self::from_step(target, result)
        }
    }

    /// Say `speech` aloud instead of the outcome's own sentence. A reply that says
    /// nothing never clears a sentence the step already set.
    fn with_speech(mut self, speech: Option<&'static str>) -> Self {
        self.speech = reply_speech::delivered(self.speech, speech);
        self
    }

    /// Names an app an early step opened, or may still, when this result stopped
    /// before doing anything else, so Stop never says nothing ran after an open.
    fn noting_early_open(self, found: &early::Found) -> Self {
        match early::stop_result(self.outcome, self.executed_any, found) {
            Some(detail) => Self {
                executed_any: true,
                detail,
                ..self
            },
            None => self,
        }
    }
}

enum WorkerMessage {
    Start(Box<Request>),
    Unload(mpsc::SyncSender<()>),
}

/// The tray's one command thread. Spoken, typed and approved requests run here in turn,
/// so two commands never drive a window at the same time. A Howl Jr background job
/// runs on a thread of its own and acts only through UI Automation patterns and window
/// messages, never the pointer, keyboard or focus a command here may use.
pub(super) struct Worker {
    start: Sender<WorkerMessage>,
    updates: Receiver<Update>,
    stopping: Arc<AtomicBool>,
    release_button: Arc<AtomicBool>,
    stopped_through: Arc<AtomicU64>,
    early_launches: Arc<EarlyLaunches>,
}

impl Worker {
    pub fn new(
        controls: Arc<TaskControls>,
        local: SharedModel,
        notify: JobNotify,
    ) -> std::io::Result<Self> {
        let (start, requests) = mpsc::channel();
        let (sender, updates) = mpsc::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let release_button = Arc::new(AtomicBool::new(false));
        let stopped_through = controls.stopped_through.clone();
        let early_launches = Arc::new(EarlyLaunches::default());
        let stop = stopping.clone();
        let release = release_button.clone();
        let stopped = stopped_through.clone();
        let early = early_launches.clone();
        thread::Builder::new()
            .name("howl-tray-voice".into())
            .spawn(move || {
                work(
                    requests, sender, &stop, &release, &stopped, &early, &controls, local, &notify,
                )
            })?;
        Ok(Self {
            start,
            updates,
            stopping,
            release_button,
            stopped_through,
            early_launches,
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

    /// Call off an app that the spoken request with this id, or an earlier one,
    /// started opening early, and say what it had done. A launch already in flight
    /// is waited for, so the answer is true rather than "nothing ran".
    pub fn call_off_early(&self, id: u64) -> early::Found {
        self.early_launches.call_off(id)
    }

    /// Forget the early launch of request `id`, once its result is shown or moot.
    pub fn clear_early(&self, id: u64) {
        self.early_launches.clear(id);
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
    /// Each action waits for the user's Go or Skip first.
    preview: bool,
    /// The user turned on Drive mode for this command.
    drive: bool,
}

impl Presenter for LivePresenter<'_> {
    fn about_to_act(&mut self, preview: &Preview) -> Proceed {
        self.guarded().about_to_act(preview)
    }

    fn step_done(
        &mut self,
        clause: &str,
        report: &howlpc::core::contract::Report,
        typed: &crate::activity_log::Typed,
    ) {
        self.guarded().step_done(clause, report, typed);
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
        self.guarded().paused()
    }

    fn drive(&self) -> bool {
        self.drive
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
            preview: self.preview.then_some(PREVIEW_LIMIT),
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

pub(super) const SETUP_UNAVAILABLE: &str =
    "Offline voice model not found. Install Vosk into %LOCALAPPDATA%\\HowlPC\\voice.";
const MICROPHONE_UNAVAILABLE: &str =
    "Could not capture speech. Check your microphone and try again.";
const NO_TARGET: &str = "No active app window found. Click an app window and try again.";

/// Start a Howl Jr job toward `goal` in `target` and say so, or say why it did not
/// start. The job runs on its own thread with its own model, so this request ends now
/// and the next command can start while the job works. A request in preview starts no
/// job, since a job's steps never wait for Go.
fn start_job(
    controls: &Arc<TaskControls>,
    notify: &JobNotify,
    target: Option<TargetWindow>,
    goal: &str,
    preview: bool,
) -> Finished {
    if preview {
        return Finished::without_action(target, jobs::NOT_IN_PREVIEW);
    }
    let Some(target) = target else {
        return Finished::without_action(None, NO_TARGET)
            .with_speech(Some(reply_speech::NO_TARGET));
    };
    let window = target.clone();
    let job_goal = goal.to_owned();
    let job_controls = controls.clone();
    let asks = notify.clone();
    let changes = notify.clone();
    let ends = notify.clone();
    // Read when the job starts, so a limit edited in the settings file counts for the
    // next job without a restart.
    let limits = crate::settings::Settings::load().job_limits;
    let started = controls.jobs.start(
        goal,
        move |context| {
            let stopped = || context.stopped();
            let mut ask = |question: &str, reason: &'static str| {
                let post = |ask| {
                    asks(JobEvent::Ask {
                        number: context.number,
                        ask,
                        stop: StopCheck::job(context.stop()),
                    })
                };
                planner::ask_text_on_ui(&post, &stopped, question.to_owned(), reason)
            };
            planner::run_background(
                context,
                &job_goal,
                &target,
                &mut ask,
                &|entry| job_controls.log.record(entry),
                limits,
                &|| {
                    changes(JobEvent::Changed);
                },
            )
        },
        {
            let controls = controls.clone();
            move |entry| controls.log.record(entry)
        },
        move |number, end| {
            ends(JobEvent::Ended { number, end });
        },
    );
    let detail = match started {
        Ok(number) => jobs::started_message(number, goal),
        Err(message) => message,
    };
    Finished::without_action(Some(window), detail)
}

/// The install the setup wizard found, if it is complete.
fn detected_voice() -> Option<howlpc::voice::setup::VoicePaths> {
    let root = howlpc::voice::setup::default_voice_root();
    match howlpc::voice::setup::detect_configured_voice_install(root.as_deref()) {
        howlpc::voice::setup::VoiceInstallStatus::Ready(paths) => Some(paths),
        _ => None,
    }
}

/// The flat profile folder, or the environment's overrides.
fn environment_voice() -> Option<(PathBuf, PathBuf)> {
    voice_paths(
        env::var_os("LOCALAPPDATA").map(PathBuf::from),
        env::var_os("VOSK_DLL").map(PathBuf::from),
        env::var_os("VOSK_MODEL").map(PathBuf::from),
    )
}

/// Every place the offline voice engine and its model may be, best first.
fn voice_attempts() -> Vec<(PathBuf, PathBuf)> {
    howlpc::voice::setup::voice_sources(detected_voice(), environment_voice())
}

/// Where the offline voice engine and its model are: the wizard's install when there
/// is one, else the environment's overrides or the default profile paths.
pub(super) fn voice_files() -> Option<(PathBuf, PathBuf)> {
    voice_attempts().into_iter().next()
}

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
    howlpc::voice::setup::load_first_working(
        voice_attempts(),
        || SETUP_UNAVAILABLE.to_string(),
        |dll, model| {
            DesktopVoice::load(dll, model, &vocabulary).map_err(|error| {
                if error.is::<VoiceUnavailable>() {
                    howlpc::voice::setup::LoadFailure::Microphone(microphone_unavailable(
                        error.as_ref(),
                    ))
                } else {
                    diag::record_error("tray.load", &error.to_string());
                    howlpc::voice::setup::LoadFailure::Files(SETUP_UNAVAILABLE.to_string())
                }
            })
        },
    )
}

pub(super) fn shortcut_held() -> bool {
    [VK_CONTROL, VK_MENU, VK_SPACE]
        .into_iter()
        .all(|key| unsafe { GetAsyncKeyState(key.0.into()) }.is_negative())
}

#[allow(clippy::too_many_arguments)]
fn work(
    requests: Receiver<WorkerMessage>,
    updates: Sender<Update>,
    stopping: &AtomicBool,
    release_button: &AtomicBool,
    stopped_through: &AtomicU64,
    early_launches: &EarlyLaunches,
    controls: &Arc<TaskControls>,
    local: SharedModel,
    notify: &JobNotify,
) {
    let mut voice = IdleVoice::new(IDLE_UNLOAD);
    let mut journal = Journal::default();
    let mut tasks = planner::Tasks::new(local);
    let mut again = Again::default();
    let clock = SystemClock::default();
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
            preview: request.preview,
            drive: request.drives(),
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
        // A typed or spoken instruction: a saved-task command, or else a task. A new one
        // is remembered for "again", which runs the last command, a menu replay included.
        let mut instruct = |text: &str,
                            spoken: bool,
                            presenter: &mut LivePresenter<'_>,
                            journal: &mut Journal,
                            tasks: &mut planner::Tasks,
                            again: &mut Again|
         -> Finished {
            let fresh = !request.answer && request.pending.is_none();
            let (text, spoken) = match fresh.then(|| again.take(text, spoken)) {
                None => (text.to_owned(), spoken),
                Some(Ok(Last::Said { text, spoken })) => (text, spoken),
                Some(Ok(Last::Replay(name))) => {
                    let ran = skills::replay_by_name(
                        &name,
                        presenter.preview,
                        journal,
                        presenter,
                        &controls.log,
                        &post_skill,
                        &stopped,
                    );
                    let say = |text: &'static str| post_skill(UpdateKind::Speech(text));
                    return finish_replay(
                        ran,
                        tasks,
                        presenter,
                        &say,
                        &mut ask,
                        &log,
                        &stopped,
                        &status,
                        &request.corrections,
                    );
                }
                Some(Err(nothing)) => return Finished::without_action(target.clone(), nothing),
            };
            if let Some(goal) = jobs::background_goal(&text) {
                return start_job(controls, notify, target.clone(), goal, presenter.preview);
            }
            if let Some(ran) = skills::handle(
                &text,
                presenter.preview,
                journal,
                presenter,
                &controls.log,
                &post_skill,
                &stopped,
            ) {
                let say = |text: &'static str| post_skill(UpdateKind::Speech(text));
                return finish_replay(
                    ran,
                    tasks,
                    presenter,
                    &say,
                    &mut ask,
                    &log,
                    &stopped,
                    &status,
                    &request.corrections,
                );
            }
            journal.begin(Instant::now());
            let say = |text: &'static str| post_skill(UpdateKind::Speech(text));
            let (target, result, question) = {
                let mut speaking = Speaking::new(presenter, &say);
                tasks.run(
                    target.as_ref(),
                    &text,
                    spoken,
                    request.pending.as_ref(),
                    request.answer,
                    &mut Recorder::new(&mut speaking, journal),
                    &mut ask,
                    &log,
                    &stopped,
                    &status,
                    &request.corrections,
                )
            };
            if let Some(note) = tasks.take_note() {
                controls.log.record(Entry::note(&note));
            }
            Finished::from_task(target, result, question).with_speech(tasks.take_reply())
        };
        let finished = match request.job {
            Job::Background(typed) => {
                let text = previewed(&typed, &mut presenter);
                let goal = jobs::background_goal(text).unwrap_or(text);
                start_job(controls, notify, target, goal, presenter.preview)
            }
            Job::Typed(typed) => {
                let text = previewed(&typed, &mut presenter);
                instruct(
                    text,
                    false,
                    &mut presenter,
                    &mut journal,
                    &mut tasks,
                    &mut again,
                )
            }
            Job::Heard(heard) => {
                let text = previewed(&heard, &mut presenter);
                instruct(
                    text,
                    true,
                    &mut presenter,
                    &mut journal,
                    &mut tasks,
                    &mut again,
                )
            }
            Job::Approved(confirmed) => match target {
                Some(target) => {
                    let say = |text: &'static str| {
                        let _ = post(UpdateKind::Speech(text));
                    };
                    let mut speaking = Speaking::new(&mut presenter, &say);
                    let (target, result) = live::run_approved(
                        &target,
                        &confirmed,
                        &mut Recorder::new(&mut speaking, &mut journal),
                    );
                    Finished::from_step(Some(target), result)
                }
                None => Finished::without_action(None, NO_TARGET)
                    .with_speech(Some(reply_speech::NO_TARGET)),
            },
            Job::Demo => match target {
                Some(target) => {
                    let say = |text: &'static str| {
                        let _ = post(UpdateKind::Speech(text));
                    };
                    let mut speaking = Speaking::new(&mut presenter, &say);
                    let (target, result) = live::run_on_window(
                        &target,
                        crate::wizard::DEMO_INSTRUCTION,
                        false,
                        None,
                        &mut speaking,
                    );
                    Finished::from_step(Some(target), result)
                }
                None => Finished::without_action(None, NO_TARGET)
                    .with_speech(Some(reply_speech::NO_TARGET)),
            },
            Job::Replay(name) => {
                again.replayed(&name);
                let ran = skills::replay_by_name(
                    &name,
                    presenter.preview,
                    &mut journal,
                    &mut presenter,
                    &controls.log,
                    &post_skill,
                    &stopped,
                );
                let say = |text: &'static str| {
                    let _ = post(UpdateKind::Speech(text));
                };
                finish_replay(
                    ran,
                    &mut tasks,
                    &mut presenter,
                    &say,
                    &mut ask,
                    &log,
                    &stopped,
                    &status,
                    &request.corrections,
                )
            }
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
                // Only a new instruction may start early: an answer to a question and
                // anything in preview wait for the final words.
                let mut early = EarlyStart::for_request(
                    early::Request {
                        answers_a_question: request.pending.is_some() || request.answer,
                        preview: request.preview,
                    },
                    early::SETTLE,
                );
                let mut opened: Option<early::EarlyOpen> = None;
                let heard = listener.listen_while_held(
                    held,
                    || {
                        let _ = post(UpdateKind::CaptureStarted);
                    },
                    |words| {
                        let Some(early) = early.as_mut() else {
                            return;
                        };
                        let resolve =
                            |name: &str, switch_only: bool| planner::early_step(name, switch_only);
                        let Some(step) = early.hear(words, clock.now(), &resolve) else {
                            return;
                        };
                        // Register before the thread starts: a Stop that lands first
                        // finds the gate and calls it off.
                        let (gate, may_start) = early_launches.register(id, &step, &stopped);
                        if may_start {
                            opened = Some(planner::open_early(step, gate));
                        }
                    },
                    || {
                        let _ = post(UpdateKind::Released);
                    },
                );
                voice.listened(Instant::now());
                match heard {
                    _ if stopped() => {
                        // The worker, not the tray, waits for a launch in flight, so
                        // the answer it reports is true.
                        let found = opened
                            .as_mut()
                            .map(|open| open.call_off())
                            .unwrap_or(early::Found::Nothing);
                        Finished {
                            outcome: Some(StepOutcome::Stopped),
                            executed_any: matches!(found, early::Found::Started(_)),
                            ..Finished::without_action(target, early::stop_detail(&found))
                        }
                    }
                    Ok(Some(heard)) => {
                        // The early open stands only when the whole final words keep it.
                        // Wait for it so the final open finds its window instead of
                        // starting a second one, and call off anything else.
                        let kept = early
                            .is_some_and(|early| matches!(early.finish(&heard), Early::Kept(_)));
                        let found = opened
                            .as_mut()
                            .map(|open| early::settle(kept, open))
                            .unwrap_or(early::Found::Nothing);
                        drop(opened);
                        let text = previewed(&heard, &mut presenter);
                        let finished = instruct(
                            text,
                            true,
                            &mut presenter,
                            &mut journal,
                            &mut tasks,
                            &mut again,
                        );
                        match &found {
                            early::Found::Nothing => finished,
                            found => finished.noting_early_open(found),
                        }
                    }
                    Ok(None) => Finished::without_action(
                        target,
                        "No speech captured. Hold Ctrl+Alt+Space until you finish speaking.",
                    )
                    .with_speech(Some(reply_speech::NO_SPEECH)),
                    Err(error) => Finished {
                        voice_unavailable: true,
                        ..Finished::without_action(target, microphone_unavailable(error.as_ref()))
                    },
                }
            }
        };
        let finished = Finished {
            preview: presenter.preview,
            ..finished
        };
        if !post(UpdateKind::Finished(Box::new(finished))) {
            break;
        }
    }
}

/// A saved-task command's result. A replay that stopped at a step it could no longer
/// find is finished by the planner in the window in front now, or from no window when
/// none is open, as a fresh task that
/// asks again at every risky step, at least as the saved steps left would. Its steps
/// are not journaled, since saving them alone would save half the task.
#[allow(clippy::too_many_arguments)]
fn finish_replay(
    ran: skills::Ran,
    tasks: &mut planner::Tasks,
    presenter: &mut LivePresenter<'_>,
    say: &dyn Fn(&'static str),
    ask: &mut dyn FnMut(&Question) -> Option<Answer>,
    log: &dyn Fn(Entry),
    stopped: &dyn Fn() -> bool,
    status: &dyn Fn(&str),
    corrections: &CorrectionLine,
) -> Finished {
    let Some(rest) = ran.rest else {
        return ran.finished;
    };
    let target = live::find_target_window(std::process::id());
    let (target, result, question) = {
        let mut speaking = Speaking::new(presenter, say);
        tasks.finish_replay(
            target.as_ref(),
            rest,
            &mut speaking,
            ask,
            log,
            stopped,
            status,
            corrections,
        )
    };
    if let Some(note) = tasks.take_note() {
        log(Entry::note(&note));
    }
    Finished {
        wolf: ran.finished.wolf.filter(|_| !result.executed_any),
        ..Finished::from_task(target, result, question).with_speech(tasks.take_reply())
    }
}

/// `text` without any preview phrasing it starts with, which puts `presenter` in preview.
fn previewed<'t>(text: &'t str, presenter: &mut LivePresenter<'_>) -> &'t str {
    match commands::preview::requested(text) {
        Some(instruction) => {
            presenter.preview = true;
            instruction
        }
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_try_it_demo_never_drives_even_with_drive_mode_on() {
        let request = |job, drive| Request {
            id: 1,
            corrections: CorrectionLine::default(),
            target: None,
            pending: None,
            answer: false,
            preview: false,
            drive,
            job,
        };
        assert!(!request(Job::Demo, true).drives());
        assert!(request(Job::Typed("type Hello into Subject".into()), true).drives());
        assert!(!request(Job::Typed("type Hello into Subject".into()), false).drives());
    }
    use crate::safety_controls::native::hook_probe;
    use howlpc::actions::input::{self, InputSink, InputStep, PlayError};
    use std::sync::PoisonError;
    use std::time::Instant;

    /// A drag from Report to Archive played with the stop check a drag gets in the tray
    /// (`stopped` or `paused` from the tray's presenter), while the mouse hook sees each
    /// of Howl's moves tagged and then the untagged moves `untagged(previous, now)`
    /// lists. Returns how the drag ended and where its button came up.
    fn drag_through_the_tray(
        untagged: impl Fn(Option<(i32, i32)>, (i32, i32)) -> Vec<(i32, i32)>,
    ) -> (Result<(), PlayError>, Option<(i32, i32)>) {
        struct Pointer<F> {
            untagged: F,
            placed: Option<(i32, i32)>,
            at: (i32, i32),
            released_at: Option<(i32, i32)>,
        }
        impl<F: Fn(Option<(i32, i32)>, (i32, i32)) -> Vec<(i32, i32)>> InputSink for Pointer<F> {
            fn send(&mut self, step: InputStep) -> bool {
                match step {
                    InputStep::MoveTo { x, y } => {
                        hook_probe::pointer_at((x, y), true);
                        self.at = (x, y);
                        for point in (self.untagged)(self.placed, (x, y)) {
                            hook_probe::pointer_at(point, false);
                            self.at = point;
                        }
                        self.placed = Some((x, y));
                    }
                    InputStep::Release(input::Held::Mouse(_)) => self.released_at = Some(self.at),
                    _ => {}
                }
                true
            }
        }
        let _serial = hook_probe::SERIAL
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        hook_probe::watch();
        let controls = TaskControls::new(crate::activity_log::ActivityLog::new(None));
        controls.pause.arm();
        let show = |_| {};
        let never = || false;
        let presenter = LivePresenter {
            show: &show,
            stopped: &never,
            controls: &controls,
            preview: false,
            drive: false,
        };
        let (from, to) = ((-598, 385), (-400, 385));
        let mut pointer = Pointer {
            untagged,
            placed: None,
            at: (0, 0),
            released_at: None,
        };
        let ended = input::play_cancellable(
            &mut pointer,
            &input::drag_steps(from, to),
            &input::drag_cancel(from),
            &|| true,
            &|| presenter.stopped() || presenter.paused(),
            Instant::now() + Duration::from_secs(5),
        );
        hook_probe::stop_watching();
        (
            ended.map_err(|unplayed| unplayed.error),
            pointer.released_at,
        )
    }

    #[test]
    fn a_hand_back_on_the_last_glide_point_cancels_the_drag_in_the_tray() {
        let (ended, released_at) = drag_through_the_tray(|previous, now| match previous {
            Some(previous) if now == (-400, 385) => vec![previous],
            _ => Vec::new(),
        });
        assert_eq!(ended, Err(PlayError::Stopped));
        assert_eq!(
            released_at,
            Some((-598, 385)),
            "back where the drag started"
        );
    }

    #[test]
    fn a_drag_echoed_over_remote_desktop_drops_on_its_target_in_the_tray() {
        // Windows echoes each point after Howl moved on, and the last one in the hold.
        let (ended, released_at) = drag_through_the_tray(|previous, now| {
            let last = (now == (-400, 385)).then_some(now);
            previous.into_iter().chain(last).collect()
        });
        assert_eq!(ended, Ok(()));
        assert_eq!(released_at, Some((-400, 385)));
    }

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
            preview: false,
            drive: false,
        };
        assert_eq!(presenter.about_to_act(&preview), Proceed::Act);
        assert!(started.elapsed() >= PREVIEW_DWELL);

        let started = Instant::now();
        let after_a_moment = || started.elapsed() >= Duration::from_millis(200);
        let mut presenter = LivePresenter {
            show: &show,
            stopped: &after_a_moment,
            controls: &controls,
            preview: false,
            drive: false,
        };
        assert_eq!(presenter.about_to_act(&preview), Proceed::Stop);
    }
}
