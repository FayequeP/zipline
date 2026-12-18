//! Spoken replies: what Howl says aloud, and the speaker that says it.
//!
//! Speech is a closed set of fixed sentences. Nothing said here is read from a window,
//! a control's label, a model's answer or the instruction: a spoken reply names an
//! outcome, a risk class or a fixed reason, so text Howl typed, a field's contents, a
//! window caption or a mail draft can never reach the speaker. The activity log's rule,
//! that none of those are written down, is met here by never having them to mask.
//!
//! A reply is spoken only when the user turned spoken replies on (off by default). A
//! new reply replaces the one being spoken, and Stop silences it. Speaking is output
//! only: the speaker has no way to ask or answer, so every approval is still taken by
//! the existing box, click or typed answer.

use crate::shell::{Presenter, Preview};
use howlpc::{
    actions::contract::Operation,
    brain::models::{ModelFailure, ModelSettings},
    commands::guide,
    core::contract::{Proceed, Report, Scope, StepOutcome},
    overlay::contract::WolfState,
    planner::{ModelError, Stuck},
    safety::contract::Impact,
    skills::{record::Executed, session::SkillReply, task::WindowView},
    verification::contract::Verification,
};
use std::{
    fs, io,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// A speaker the reply voice drives. It can only say or stop, never ask.
pub trait Speaker: Send {
    fn say(&mut self, text: &str);
    fn stop(&mut self);
    /// Whether the voice may still be speaking, asked of the engine itself.
    fn speaking(&self) -> bool;
}

/// The reply voice: one speaker, whether the user turned spoken replies on, and
/// whether the user stopped the request now ending, which keeps it quiet.
#[derive(Clone)]
pub struct ReplyVoice {
    enabled: Arc<AtomicBool>,
    hushed: Arc<AtomicBool>,
    speaker: Arc<Mutex<Box<dyn Speaker>>>,
}

impl ReplyVoice {
    pub fn new(enabled: bool, speaker: impl Speaker + 'static) -> Self {
        Self {
            enabled: Arc::new(AtomicBool::new(enabled)),
            hushed: Arc::new(AtomicBool::new(false)),
            speaker: Arc::new(Mutex::new(Box::new(speaker))),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Turn spoken replies on or off. Turning them off silences the one being spoken.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if !enabled {
            self.stop();
        }
    }

    /// Say `text`, replacing any reply being spoken: the old one stops first, so two
    /// replies are never heard at once. Nothing is said for a request the user stopped.
    pub fn reply(&self, text: &str) {
        if !self.enabled() || self.hushed() || text.trim().is_empty() {
            return;
        }
        let mut speaker = self.speaker.lock().unwrap_or_else(PoisonError::into_inner);
        speaker.stop();
        speaker.say(text);
    }

    /// Turn spoken replies off: stop the reply being spoken and release the
    /// Esc-twice watch it set, so a later Esc twice is not taken as a Stop.
    pub fn switched_off(&self, window: &mut SpeakingWindow) {
        self.set_enabled(false);
        window.silenced();
    }

    /// Whether the reply may still be playing, from the engine, not a guess.
    pub fn speaking(&self) -> bool {
        self.speaker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .speaking()
    }

    /// The user pressed Stop (the Stop bar, Esc twice or a spoken stop): silence the
    /// reply and say nothing more until the next request starts, so a stopped request
    /// never answers back with "Stopped." or a question.
    pub fn stopped_by_user(&self) {
        self.hushed.store(true, Ordering::SeqCst);
        self.stop();
    }

    /// Whether a Stop is keeping the voice quiet until the next request.
    pub fn hushed(&self) -> bool {
        self.hushed.load(Ordering::SeqCst)
    }

    /// A new request starts, or the user turned replies on: speak again.
    pub fn next_request(&self) {
        self.hushed.store(false, Ordering::SeqCst);
    }

    /// Silence the reply being spoken, and any waiting behind it. Works even when
    /// replies are off, in case the setting changed while one was playing.
    pub fn stop(&self) {
        self.speaker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stop();
    }
}

/// A presenter that says the fixed approval question when a step needs the user's OK.
/// Every other call goes to the presenter it wraps, and it forwards the run's state -
/// `stopped`, `paused` and `drive` - so wrapping never changes what runs.
pub struct Speaking<'a> {
    inner: &'a mut dyn Presenter,
    say: &'a dyn Fn(&'static str),
}

impl<'a> Speaking<'a> {
    pub fn new(inner: &'a mut dyn Presenter, say: &'a dyn Fn(&'static str)) -> Self {
        Self { inner, say }
    }
}

impl Speaking<'_> {
    /// Say the approval question for a step that will open one. An Explorer change asks
    /// no question at all, so it is not spoken either.
    fn ask_aloud(&self, report: &Report) {
        if let StepOutcome::NeedsConfirmation(impact) = report.outcome
            && !matches!(report.operation, Some(Operation::Explorer(_)))
        {
            (self.say)(approval(impact));
        }
    }
}

impl Presenter for Speaking<'_> {
    fn about_to_act(&mut self, preview: &Preview) -> Proceed {
        self.inner.about_to_act(preview)
    }

    fn step_done(&mut self, clause: &str, report: &Report, typed: &crate::activity_log::Typed) {
        self.ask_aloud(report);
        self.inner.step_done(clause, report, typed);
    }

    fn step_done_naming(&mut self, clause: &str, report: &Report, control: &str) {
        self.ask_aloud(report);
        self.inner.step_done_naming(clause, report, control);
    }

    fn acting_in(&mut self, window: Option<(WindowView, usize)>) {
        self.inner.acting_in(window);
    }

    fn reported(&mut self, scope: &mut dyn Scope, report: &Report) {
        self.inner.reported(scope, report);
    }

    fn desk_step(&mut self, step: &Executed, outcome: &StepOutcome, impact: Impact) {
        self.inner.desk_step(step, outcome, impact);
    }

    fn stopped(&self) -> bool {
        self.inner.stopped()
    }

    fn paused(&self) -> bool {
        self.inner.paused()
    }

    fn drive(&self) -> bool {
        self.inner.drive()
    }
}

/// Where the spoken-replies switch is saved: %LOCALAPPDATA%\HowlPC\speak-replies,
/// a marker file that is there only while the switch is on. Missing means off.
#[derive(Clone, Debug)]
pub struct SpeakSetting {
    path: Option<PathBuf>,
}

impl SpeakSetting {
    pub fn default_location() -> Self {
        Self {
            path: std::env::var_os("LOCALAPPDATA")
                .map(|root| PathBuf::from(root).join("HowlPC").join("speak-replies")),
        }
    }

    #[cfg(test)]
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
        }
    }

    pub fn load(&self) -> bool {
        self.path.as_ref().is_some_and(|path| path.is_file())
    }

    /// Save the switch. Off removes the marker, so a missing file always means off.
    pub fn save(&self, on: bool) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if on {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, b"on\n")
        } else {
            match fs::remove_file(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            }
        }
    }
}

/// What says an outcome the caller knows better than the outcome alone does, such as
/// a no-target failure: a fixed sentence from this module, never built from data.
/// `question` is set while Howl waits for the user's answer: then a miss is the app
/// picker's question, not a failure.
pub fn sentence(
    outcome: Option<StepOutcome>,
    said: Option<&'static str>,
    question: bool,
) -> &'static str {
    said.unwrap_or_else(|| {
        if question
            && matches!(
                outcome,
                Some(StepOutcome::Unmatched | StepOutcome::Ambiguous)
            )
        {
            WHICH_ONE
        } else {
            outcome_sentence(outcome)
        }
    })
}

/// What a task delivers: its own reply, when it has one, replaces the sentence the
/// step already set. A reply that says nothing never clears one, so a grammar path
/// that leaves the task's reply empty keeps the step's true sentence.
pub fn delivered(step: Option<&'static str>, task: Option<&'static str>) -> Option<&'static str> {
    task.or(step)
}

/// The short sentence for how a request ended, always true of that outcome whatever
/// caused it: it never names an administrator refusal, a missing control or a model
/// error the outcome does not distinguish.
pub fn outcome_sentence(outcome: Option<StepOutcome>) -> &'static str {
    match outcome {
        Some(StepOutcome::Completed(Verification::Verified)) => DONE,
        Some(StepOutcome::Completed(Verification::Unknown)) => UNCONFIRMED,
        Some(StepOutcome::NeedsConfirmation(_)) => "I need your approval.",
        Some(StepOutcome::Blocked) => "I stopped. Nothing was run.",
        Some(StepOutcome::PasswordField) => PASSWORD,
        Some(StepOutcome::ActionFailed(_)) => FAILED,
        Some(StepOutcome::Stopped) => STOPPED,
        Some(StepOutcome::Skipped) => "Skipped.",
        Some(StepOutcome::UnreadWindow) => UNREAD_WINDOW,
        Some(StepOutcome::Shown) => "Here it is.",
        Some(StepOutcome::Unmatched) => "I couldn't do that.",
        Some(StepOutcome::Ambiguous) => "More than one control matched, so I asked which.",
        None => FAILED,
    }
}

/// The one-sentence question before a sensitive action, from its risk class alone.
pub fn approval(impact: Impact) -> &'static str {
    match impact {
        Impact::Routine => "This is routine, so may I go ahead?",
        Impact::Send => "This may send something, so may I go ahead?",
        Impact::Delete => "This may delete something, so may I go ahead?",
        Impact::Pay => "This may spend money, so may I go ahead?",
        Impact::Permissions => "This may change permissions or settings, so may I go ahead?",
        Impact::Install => "This may install or remove software, so may I go ahead?",
        Impact::Move => "This may move something, so may I go ahead?",
        Impact::Unknown => "I can't tell what this control does, so may I go ahead?",
        Impact::AdminOrUac => "This needs administrator rights. I can't do that.",
    }
}

/// The fixed sentence for a failure to open a model, by its kind.
pub fn model_failure(failure: ModelFailure) -> &'static str {
    match failure {
        ModelFailure::NotSignedIn => {
            "You're not signed in to the model. Sign in from model settings."
        }
        ModelFailure::SignInExpired => {
            "The model sign-in expired. Sign in again from model settings."
        }
        ModelFailure::NoPlanPermission => {
            "The model sign-in doesn't allow plan use. Sign in again and allow it."
        }
        ModelFailure::MissingKey => "No API key is saved for the model. Add one in model settings.",
        ModelFailure::WrongKey => {
            "The model didn't accept the API key. Check it in model settings."
        }
        ModelFailure::Quota => "The model's quota or rate limit is used up. Try again later.",
        ModelFailure::Network => {
            "I couldn't reach the model service. Check your internet connection."
        }
        ModelFailure::Unreachable => {
            "The model server on this PC isn't answering. Check that it's running."
        }
        ModelFailure::Refused => "The model service refused the request.",
        ModelFailure::ModelNotFound => "The model's name wasn't found. Check it in model settings.",
        ModelFailure::ServiceError => "The model service had a problem. Try again later.",
        ModelFailure::BadReply => "The model sent a reply Howl couldn't read.",
        ModelFailure::CutOff => "The model's reply was cut off.",
        ModelFailure::InvalidSettings => "The model settings aren't valid. Choose the model again.",
        ModelFailure::CredentialStore => "I couldn't read the saved key or sign-in.",
    }
}

/// The fixed sentence for a task that stopped on its own, by the kind of limit or
/// problem that stopped it.
pub fn stuck(stuck: &Stuck) -> &'static str {
    match stuck {
        Stuck::TurnLimit(_) => TURN_LIMIT,
        Stuck::StepLimit(_) => STEP_LIMIT,
        Stuck::ActionLimit(_) => ACTION_LIMIT,
        Stuck::TimeLimit(_) => TIME_LIMIT,
        Stuck::Repeated { .. } => REPEATED,
        Stuck::InvalidReplies(_) => INVALID_REPLIES,
        Stuck::Model(error) => model_error(error),
    }
}

/// What a model error says: its provider kind's own fixed sentence when the
/// provider knew it, else only that the model could not answer.
pub fn model_error(error: &ModelError) -> &'static str {
    error.failure.map(model_failure).unwrap_or(MODEL_ERROR)
}

/// How long a short reply may take to finish, so Esc twice is watched while it plays
/// even after the result hint goes away.
pub const SPEECH_WINDOW: Duration = Duration::from_secs(8);

/// Tracks a reply that may still be playing, so the tray knows when to watch for
/// Esc twice and when it may stop. It does nothing while spoken replies are off.
#[derive(Clone, Copy, Debug, Default)]
pub struct SpeakingWindow {
    until: Option<Instant>,
}

impl SpeakingWindow {
    /// A reply started: watch for Esc twice for as long as a short reply can take.
    pub fn started(&mut self, now: Instant, enabled: bool) {
        if enabled {
            self.until = Some(now + SPEECH_WINDOW);
        }
    }

    /// The reply was stopped, or nothing is playing any more.
    pub fn silenced(&mut self) {
        self.until = None;
    }

    pub fn speaking(&self, now: Instant) -> bool {
        self.left(now).is_some()
    }

    /// How long until the watch may be released, for the timer that releases it.
    pub fn left(&self, now: Instant) -> Option<Duration> {
        let left = self.until?.saturating_duration_since(now);
        (!left.is_zero()).then_some(left)
    }
}

/// Whether Esc twice is a Stop now: while a command runs, or a reply may still play.
/// Outside both, the keys are not watched, so Esc twice cannot clear a pending answer.
pub fn watches_stop(window: &SpeakingWindow, stop_applies: bool, now: Instant) -> bool {
    stop_applies || window.speaking(now)
}

/// Push-to-talk was pressed: the user is about to speak, so a reply still playing is
/// cut off at once, without waiting for it to end, and the words that follow run as a
/// new request. True when a reply was cut off. With spoken replies off nothing plays,
/// so the press touches nothing and push-to-talk behaves as it always did.
pub fn barge_in(voice: &ReplyVoice, window: &mut SpeakingWindow, now: Instant) -> bool {
    if !voice.enabled() || !(voice.speaking() || window.speaking(now)) {
        return false;
    }
    voice.stop();
    window.silenced();
    true
}

/// What a microphone failure says now: nothing while the shortcut press may still be a
/// tap (a tap wants the typed box, without a word), the fixed failure once it is a hold.
pub fn voice_failure(pressed: bool) -> Option<&'static str> {
    (!pressed).then_some(VOICE_UNAVAILABLE)
}

/// What to say when no app window is in front. A guide question has nothing to look
/// in; any other request can still open an app if a model is on.
pub fn no_window(text: &str) -> &'static str {
    if guide::parse(text).is_some() {
        NO_WINDOW_GUIDE
    } else {
        NO_WINDOW
    }
}

/// What to say when a task could not start for `message`, Howl's own fixed reason for
/// it. `window_in_front` and the saved cloud choice decide which reason it was.
pub fn not_started(
    message: &str,
    window_in_front: bool,
    cloud: &Result<ModelSettings, ModelFailure>,
) -> &'static str {
    if let Err(failure) = cloud {
        return model_failure(*failure);
    }
    if message == crate::planner::NEEDS_MODEL {
        if window_in_front { NO_MODEL } else { NO_WINDOW }
    } else if message == crate::planner::NOT_DOWNLOADED {
        LOCAL_NOT_DOWNLOADED
    } else if message.starts_with("No app window is in front") {
        NO_WINDOW
    } else {
        LOCAL_PROBLEM
    }
}

/// The fixed sentence for a step's outcome when the outcome alone does not say it,
/// such as a block after an earlier step ran.
pub fn step_outcome(outcome: StepOutcome, executed_any: bool) -> Option<&'static str> {
    match outcome {
        StepOutcome::Blocked => Some(blocked(executed_any)),
        _ => None,
    }
}

/// What to say about a block: a block after an earlier step ran never denies it.
pub fn blocked(after_a_step_ran: bool) -> &'static str {
    if after_a_step_ran {
        ADMIN_AFTER_RUN
    } else {
        ADMIN
    }
}

/// What a saved-task replay says when it stopped: a step that was not approved is a
/// stop, never the "Kept it" of declining to delete a saved task.
pub fn replay_reply(reply: &SkillReply) -> &'static str {
    match reply.wolf {
        WolfState::Done => DONE,
        WolfState::NotConfirmed => REPLAY_DECLINED,
        WolfState::Error => FAILED,
        _ => STOPPED,
    }
}

/// What deleting a saved task says: kept when the user said no, done when it went.
pub fn saved_reply(reply: &SkillReply) -> &'static str {
    match reply.wolf {
        WolfState::Done => DONE,
        WolfState::NotConfirmed => KEPT,
        _ => FAILED,
    }
}

/// The question for a task step that waits for yes or no, from the planner's fixed
/// reason for it. An unknown reason still asks, in words that claim nothing.
pub fn step_question(reason: &'static str) -> &'static str {
    match reason {
        "The model asked to check with you first." => {
            "The model wants to check with you, so may I go ahead?"
        }
        "This may send something." => "This may send something, so may I go ahead?",
        "This may delete something." => "This may delete something, so may I go ahead?",
        "This may spend money." => "This may spend money, so may I go ahead?",
        "This may install or remove software." => {
            "This may install or remove software, so may I go ahead?"
        }
        "This may change permissions or system settings." => {
            "This may change permissions or settings, so may I go ahead?"
        }
        "This may move something, such as a file into another folder." => {
            "This may move something, so may I go ahead?"
        }
        "Howl cannot tell what this control does." => {
            "I can't tell what this control does, so may I go ahead?"
        }
        "You did not give this text; the model chose it." => {
            "You didn't give this text, so may I go ahead?"
        }
        _ => "May I go ahead?",
    }
}

pub const DONE: &str = "Done.";
pub const UNCONFIRMED: &str = "Sent, but I couldn't confirm it.";
pub const FAILED: &str = "That didn't work.";
pub const STOPPED: &str = "Stopped.";
pub const CANCELED: &str = "Canceled.";
pub const NO_ANSWER: &str = "No answer, so I canceled it.";
pub const KEPT: &str = "Kept it.";
pub const PASSWORD: &str = "I don't type into password fields.";
pub const ADMIN: &str = "I never run administrator actions.";
pub const MODEL_OFF: &str = "The model is switched off.";
pub const MODEL_ERROR: &str = "The model couldn't answer.";
pub const DECLINED: &str = "You said no, so I stopped.";
pub const NO_ANSWER_STOP: &str = "You didn't answer in time, so I stopped.";
pub const ASKED: &str = "I need your answer in the box.";
pub const NO_TARGET: &str = "No app window is in front. Click a window and try again.";
pub const NO_SPEECH: &str = "I didn't hear anything. Hold the shortcut until you finish speaking.";
pub const VOICE_UNAVAILABLE: &str =
    "I couldn't hear you. Check your microphone, or type the command.";
pub const NOT_STARTED: &str = "Howl couldn't start that. Try again.";
pub const DELETE_SAVED: &str = "Delete the saved task? This cannot be undone. Answer in the box.";
pub const REPLIES_ON: &str = "Spoken replies on.";
pub const NO_WINDOW: &str =
    "No app window is in front. Open the app you want Howl to use, then try again.";
pub const NO_WINDOW_GUIDE: &str =
    "No app window is in front, so there's nothing to look in. Open the app, then ask again.";
pub const NO_MODEL: &str = "No model is switched on. Turn one on in model settings.";
pub const LOCAL_NOT_DOWNLOADED: &str =
    "The local model is on but not downloaded. Download it in model settings.";
pub const LOCAL_PROBLEM: &str = "The local model couldn't start. Check it in model settings.";
pub const UNREAD_WINDOW: &str = "I can't read that window yet. Try again.";
pub const TURN_LIMIT: &str = "The model's replies weren't getting anywhere, so I stopped.";
pub const STEP_LIMIT: &str = "The plan grew too long, so I stopped.";
pub const ACTION_LIMIT: &str = "I did too many actions, so I stopped.";
pub const TIME_LIMIT: &str = "The task took too long, so I stopped.";
pub const REPEATED: &str = "The same action kept changing nothing, so I stopped.";
pub const INVALID_REPLIES: &str = "The model's reply couldn't be used, so I stopped.";
pub const ADMIN_AFTER_RUN: &str =
    "I did the first part, then stopped: I never run administrator actions.";
pub const NOT_SENT: &str = "I didn't send that click.";
pub const REPLAY_DECLINED: &str = "Stopped: that step wasn't approved.";
pub const WHICH_ONE: &str = "Which one? Choose a number.";

/// Windows' own offline voice is the tray's speaker.
#[cfg(windows)]
impl Speaker for howlpc::voice::windows::Speech {
    fn say(&mut self, text: &str) {
        let _ = howlpc::voice::windows::Speech::say(self, text);
    }

    fn stop(&mut self) {
        let _ = howlpc::voice::windows::Speech::stop(self);
    }

    fn speaking(&self) -> bool {
        howlpc::voice::windows::Speech::speaking(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity_log::Typed;
    use howlpc::{
        actions::contract::Operation,
        uia::contract::{Element, ElementRef, Role, Snapshot, TreeQuality},
    };

    /// A presenter that records what the wrapper passes on, and reports the run state
    /// the wrapper must forward.
    struct Inner {
        stopped: bool,
        paused: bool,
        drive: bool,
        calls: Recorded,
    }

    impl Presenter for Inner {
        fn about_to_act(&mut self, preview: &Preview) -> Proceed {
            self.calls.note(&format!("act {}", preview.text));
            Proceed::Act
        }

        fn step_done(&mut self, clause: &str, report: &Report, _typed: &Typed) {
            self.calls
                .note(&format!("step {clause} {:?}", report.outcome));
        }

        fn step_done_naming(&mut self, clause: &str, report: &Report, control: &str) {
            self.calls
                .note(&format!("named {clause} {control} {:?}", report.outcome));
        }

        fn stopped(&self) -> bool {
            self.stopped
        }

        fn paused(&self) -> bool {
            self.paused
        }

        fn drive(&self) -> bool {
            self.drive
        }
    }

    impl Recorded {
        fn note(&self, line: &str) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(line.to_owned());
        }
    }

    fn report(outcome: StepOutcome, label: Option<&str>) -> Report {
        Report {
            outcome,
            before: Snapshot {
                version: 0,
                quality: TreeQuality::Usable,
                elements: Vec::new(),
            },
            target: label.map(|name| Element {
                reference: ElementRef { snapshot: 0, id: 1 },
                role: Role::Button,
                name: name.to_owned(),
            }),
            operation: label.map(|_| Operation::Invoke),
            gesture: None,
            impact: None,
            bounds: None,
            approved: false,
            suggested: false,
            dialog: None,
            menu_opened: false,
        }
    }

    #[test]
    fn a_step_that_needs_approval_asks_aloud_and_the_wrapper_forwards_the_run_state() {
        let said = Recorded::default();
        let mut inner = Inner {
            stopped: true,
            paused: true,
            drive: true,
            calls: Recorded::default(),
        };
        {
            let say = |text: &'static str| said.note(text);
            let mut speaking = Speaking::new(&mut inner, &say);
            assert!(speaking.stopped(), "stopped is forwarded");
            assert!(speaking.paused(), "paused is forwarded");
            assert!(speaking.drive(), "drive is forwarded");
            let preview = Preview {
                text: "Clicking \"Send\"".into(),
                bounds: None,
                approved: false,
            };
            assert_eq!(speaking.about_to_act(&preview), Proceed::Act);
            speaking.step_done(
                "click Send",
                &report(StepOutcome::NeedsConfirmation(Impact::Send), Some("Send")),
                &Typed::default(),
            );
            assert_eq!(said.take(), [approval(Impact::Send)]);
            speaking.step_done(
                "click Save",
                &report(StepOutcome::Completed(Verification::Verified), Some("Save")),
                &Typed::default(),
            );
            assert!(said.take().is_empty(), "a routine step says nothing");
            speaking.step_done_naming(
                "click Pay",
                &report(StepOutcome::NeedsConfirmation(Impact::Pay), Some("Pay")),
                "Pay",
            );
            assert_eq!(said.take(), [approval(Impact::Pay)]);
        }
        assert_eq!(
            inner.calls.take(),
            [
                "act Clicking \"Send\"".to_owned(),
                format!(
                    "step click Send {:?}",
                    StepOutcome::NeedsConfirmation(Impact::Send)
                ),
                format!(
                    "step click Save {:?}",
                    StepOutcome::Completed(Verification::Verified)
                ),
                format!(
                    "named click Pay Pay {:?}",
                    StepOutcome::NeedsConfirmation(Impact::Pay)
                ),
            ]
        );
    }

    /// A report whose button label echoes the typed text, as an app's Send button can.
    fn echoing(label: &str, typed_text: &str) -> (Report, Typed) {
        let mut typed = Typed::default();
        typed.note(Some(&Operation::SetValue(typed_text.to_owned())));
        (
            report(StepOutcome::NeedsConfirmation(Impact::Send), Some(label)),
            typed,
        )
    }

    #[test]
    fn confirmation_does_not_speak_typed_text_echoed_by_a_label() {
        let secret = "SECRET-7731";
        let (report, typed) = echoing(&format!("Send {secret}"), secret);
        let said = Recorded::default();
        let mut inner = Inner {
            stopped: false,
            paused: false,
            drive: false,
            calls: Recorded::default(),
        };
        let say = |text: &'static str| said.note(text);
        Speaking::new(&mut inner, &say).step_done("click Send", &report, &typed);
        let said = said.take();
        assert_eq!(said, [approval(Impact::Send)]);
        assert!(
            said.iter().all(|line| !line.contains(secret)),
            "the label's echo is never spoken: {said:?}"
        );
    }

    #[test]
    fn confirmation_does_not_speak_typed_text_echoed_with_other_spacing() {
        let secret = "SECRET-7731";
        let spaced = "Secret  7731";
        let (report, typed) = echoing(&format!("Send {spaced}"), secret);
        assert!(
            !typed.hide(&format!("Send {spaced}")).contains("7731"),
            "the log's masker hides it too"
        );
        let said = Recorded::default();
        let mut inner = Inner {
            stopped: false,
            paused: false,
            drive: false,
            calls: Recorded::default(),
        };
        let say = |text: &'static str| said.note(text);
        Speaking::new(&mut inner, &say).step_done("click Send", &report, &typed);
        assert_eq!(
            said.take(),
            [approval(Impact::Send)],
            "a different spacing or case never changes what is said"
        );
    }

    #[test]
    fn spoken_replies_never_contain_text_from_the_screen_or_the_user() {
        let secret = "SECRET-7731";
        let (report, typed) = echoing(&format!("Send {secret}"), secret);
        let said = Recorded::default();
        let mut inner = Inner {
            stopped: false,
            paused: false,
            drive: false,
            calls: Recorded::default(),
        };
        let say = |text: &'static str| said.note(text);
        Speaking::new(&mut inner, &say).step_done("click Send", &report, &typed);
        for text in said.take() {
            assert!(!text.contains(secret), "{text}");
        }
        let line = crate::activity_log::Entry::step_after("click Send", &report, &typed).line();
        assert!(
            !line.contains(secret),
            "the log masks the same text: {line}"
        );
        for impact in [
            Impact::Routine,
            Impact::Send,
            Impact::Delete,
            Impact::Pay,
            Impact::Permissions,
            Impact::Install,
            Impact::Move,
            Impact::Unknown,
            Impact::AdminOrUac,
        ] {
            assert!(!approval(impact).contains(secret));
        }
        for outcome in [
            StepOutcome::Unmatched,
            StepOutcome::Ambiguous,
            StepOutcome::Blocked,
            StepOutcome::Stopped,
        ] {
            assert!(!outcome_sentence(Some(outcome)).contains(secret));
        }
    }

    #[derive(Clone, Default)]
    struct Recorded(Arc<Mutex<Vec<String>>>);

    impl Recorded {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
        }
    }

    impl Speaker for Recorded {
        fn say(&mut self, text: &str) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("say {text}"));
        }
        fn stop(&mut self) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("stop".into());
        }
        fn speaking(&self) -> bool {
            false
        }
    }

    #[test]
    fn replies_are_off_until_turned_on_and_off_silences_the_one_playing() {
        let heard = Recorded::default();
        let speech = ReplyVoice::new(false, heard.clone());
        speech.reply(DONE);
        assert!(heard.take().is_empty(), "off says nothing");
        speech.set_enabled(true);
        speech.reply(DONE);
        assert_eq!(heard.take(), ["stop", "say Done."]);
        speech.set_enabled(false);
        assert_eq!(heard.take(), ["stop"], "turning it off cuts the reply off");
        speech.reply(DONE);
        assert!(heard.take().is_empty(), "off again says nothing");
    }

    #[test]
    fn a_new_reply_replaces_the_old_one() {
        let heard = Recorded::default();
        let speech = ReplyVoice::new(true, heard.clone());
        speech.reply(DONE);
        speech.reply(STOPPED);
        assert_eq!(
            heard.take(),
            ["stop", "say Done.", "stop", "say Stopped."],
            "the second reply stops the first before it speaks"
        );
        speech.reply("   ");
        assert!(heard.take().is_empty(), "nothing to say is no reply");
    }

    /// A voice that plays each reply for two seconds of a fake clock, and notes when
    /// it was asked to stop.
    #[derive(Clone)]
    struct Playing {
        now: Arc<Mutex<Instant>>,
        ends: Arc<Mutex<Option<Instant>>>,
        said: Recorded,
        stopped_at: Arc<Mutex<Vec<Instant>>>,
    }

    impl Playing {
        fn new(now: Instant) -> Self {
            Self {
                now: Arc::new(Mutex::new(now)),
                ends: Arc::default(),
                said: Recorded::default(),
                stopped_at: Arc::default(),
            }
        }

        fn at(&self) -> Instant {
            *self.now.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn wait(&self, by: Duration) {
            *self.now.lock().unwrap_or_else(PoisonError::into_inner) += by;
        }
    }

    impl Speaker for Playing {
        fn say(&mut self, text: &str) {
            *self.ends.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(self.at() + Duration::from_secs(2));
            self.said.note(&format!("say {text}"));
        }
        fn stop(&mut self) {
            *self.ends.lock().unwrap_or_else(PoisonError::into_inner) = None;
            let at = self.at();
            self.stopped_at
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(at);
        }
        fn speaking(&self) -> bool {
            self.ends
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some_and(|ends| self.at() < ends)
        }
    }

    #[test]
    fn push_to_talk_during_a_reply_cuts_it_off_within_300_ms() {
        let start = Instant::now();
        let engine = Playing::new(start);
        let voice = ReplyVoice::new(true, engine.clone());
        let mut window = SpeakingWindow::default();
        voice.reply(NO_ANSWER);
        window.started(start, true);
        engine.wait(Duration::from_millis(400));
        assert!(voice.speaking(), "the two-second reply is still playing");
        engine.stopped_at.lock().unwrap().clear();

        let pressed = engine.at();
        assert!(
            barge_in(&voice, &mut window, pressed),
            "the press cuts it off"
        );
        let stopped = engine.stopped_at.lock().unwrap().clone();
        assert_eq!(stopped.len(), 1, "the voice is told to stop once");
        assert!(stopped[0].duration_since(pressed) <= Duration::from_millis(300));
        assert!(!voice.speaking(), "nothing plays after the press");
        assert!(
            !window.speaking(pressed),
            "Esc twice is no longer held for it"
        );

        // The words said while the key is held run as a request, which answers aloud.
        engine.said.take();
        voice.next_request();
        voice.reply(DONE);
        assert_eq!(engine.said.take(), ["say Done."]);
    }

    #[test]
    fn push_to_talk_with_nothing_playing_touches_nothing() {
        let start = Instant::now();
        let engine = Playing::new(start);
        let mut window = SpeakingWindow::default();
        let off = ReplyVoice::new(false, engine.clone());
        assert!(
            !barge_in(&off, &mut window, start),
            "replies off: nothing to cut"
        );
        let on = ReplyVoice::new(true, engine.clone());
        on.reply(DONE);
        window.started(start, true);
        // The engine says it ended, but the start-up window may still be open: a press
        // then cuts the voice anyway, the safe side of not knowing.
        engine.wait(Duration::from_secs(3));
        assert!(barge_in(&on, &mut window, engine.at()));
        on.reply(DONE);
        window.started(engine.at(), true);
        engine.wait(SPEECH_WINDOW);
        engine.stopped_at.lock().unwrap().clear();
        assert!(
            !barge_in(&on, &mut window, engine.at()),
            "a reply long over is not stopped again"
        );
        assert!(engine.stopped_at.lock().unwrap().is_empty());
    }

    #[test]
    fn nothing_more_is_said_for_a_request_the_user_stopped() {
        let heard = Recorded::default();
        let voice = ReplyVoice::new(true, heard.clone());
        voice.reply(approval(Impact::Send));
        voice.stopped_by_user();
        assert_eq!(heard.take().last().map(String::as_str), Some("stop"));
        // Everything the stopped request could still end with stays unsaid.
        for later in [STOPPED, CANCELED, DONE, ASKED, REPLAY_DECLINED, NOT_STARTED] {
            voice.reply(later);
        }
        voice.reply(step_question("This may delete something."));
        assert!(heard.take().is_empty(), "a stopped request answers nothing");
        voice.next_request();
        voice.reply(DONE);
        assert_eq!(
            heard.take(),
            ["stop", "say Done."],
            "the next request speaks"
        );
    }

    #[test]
    fn with_replies_off_stop_is_unchanged() {
        let heard = Recorded::default();
        let voice = ReplyVoice::new(false, heard.clone());
        voice.stopped_by_user();
        assert_eq!(heard.take(), ["stop"], "the same stop the tray always sent");
        voice.next_request();
        voice.reply(DONE);
        assert!(heard.take().is_empty(), "off still says nothing");
    }

    #[test]
    fn stopping_cuts_off_speech() {
        let heard = Recorded::default();
        let speech = ReplyVoice::new(true, heard.clone());
        speech.reply(DONE);
        speech.stop();
        assert_eq!(heard.take(), ["stop", "say Done.", "stop"]);
    }

    #[test]
    fn the_microphone_failure_reply_is_not_cut_off_by_the_typing_box() {
        let heard = Recorded::default();
        let voice = ReplyVoice::new(true, heard.clone());
        // What the tray does: opening the typed box clears any reply, then it says why.
        let open_the_box = || voice.stop();
        open_the_box();
        voice.reply(VOICE_UNAVAILABLE);
        let heard = heard.take();
        assert_eq!(
            heard.last().map(String::as_str),
            Some("say I couldn't hear you. Check your microphone, or type the command."),
            "the explanation is the last thing said"
        );
        assert_ne!(heard.last().map(String::as_str), Some("stop"));
    }

    #[test]
    fn a_microphone_failure_before_the_tap_threshold_is_still_spoken() {
        assert_eq!(
            voice_failure(true),
            None,
            "a press that may be a tap opens the box without a word"
        );
        assert_eq!(voice_failure(false), Some(VOICE_UNAVAILABLE));
        // When the deferred press turns out to be a hold, the failure is said then.
        let heard = Recorded::default();
        let voice = ReplyVoice::new(true, heard.clone());
        if let Some(said) = voice_failure(false) {
            voice.reply(said);
        }
        assert_eq!(
            heard.take(),
            ["stop".to_owned(), format!("say {VOICE_UNAVAILABLE}")]
        );
    }

    #[test]
    fn esc_twice_stops_speech_on_every_reply_path() {
        let start = Instant::now();
        for path in [
            "a typed retry",
            "a question that reopens the box",
            "the idle menu's delete question",
            "the switch-on announcement",
        ] {
            let mut window = SpeakingWindow::default();
            window.started(start, true);
            assert!(
                window.speaking(start),
                "{path}: watched while a reply plays"
            );
            assert!(
                !window.speaking(start + SPEECH_WINDOW),
                "{path}: the watch ends with the longest reply"
            );
            window.started(start, true);
            window.silenced();
            assert!(!window.speaking(start), "{path}: Esc twice releases it");
        }
    }

    #[test]
    fn with_speech_off_esc_after_a_finished_command_does_not_clear_a_pending_answer() {
        let start = Instant::now();
        let mut window = SpeakingWindow::default();
        window.started(start, false);
        assert!(
            !window.speaking(start),
            "off leaves the Esc watch exactly as main had it"
        );
        let heard = Recorded::default();
        let voice = ReplyVoice::new(false, heard.clone());
        voice.reply(DONE);
        assert!(heard.take().is_empty(), "and says nothing");
    }

    #[test]
    fn a_failure_with_no_target_is_spoken() {
        // The real guide parser decides which no-window case this is.
        let guide = "where is Word Wrap in Notepad";
        let shown = crate::planner::without_window(guide).expect("a guide question");
        assert_eq!(shown.outcome, StepOutcome::Unmatched);
        assert!(shown.message.contains("No app window"));
        let said = no_window(guide);
        assert_eq!(said, NO_WINDOW_GUIDE);
        assert!(said.contains("window"), "{said}");
        assert_ne!(said, outcome_sentence(None), "not the generic failure");

        let ordinary = "open the file and rename it";
        assert!(crate::planner::without_window(ordinary).is_none());
        assert_eq!(no_window(ordinary), NO_WINDOW);
    }

    #[test]
    fn esc_twice_during_the_delete_question_stops_speech_and_answers_no() {
        use crate::{
            activity_log::{ActivityLog, Answer},
            safety_controls::{CONFIRM_TIMEOUT, TaskControls, ask_timed},
        };
        let heard = Recorded::default();
        let voice = ReplyVoice::new(true, heard.clone());
        let controls = TaskControls::new(ActivityLog::new(None));
        let stop = controls.any_stop_check();
        voice.reply(DELETE_SAVED);
        // The Yes/No box is open while the question plays; Esc twice reaches its loop.
        let answer = ask_timed(
            &stop,
            CONFIRM_TIMEOUT,
            || {
                controls.note_asking_stop();
                (false, Duration::from_millis(300))
            },
            || {},
        );
        voice.stop();
        assert_eq!(answer, Answer::Stopped, "Esc twice answers No");
        assert_ne!(answer, Answer::Approved);
        let heard = heard.take();
        assert_eq!(
            heard.get(..2),
            Some(["stop".to_owned(), format!("say {DELETE_SAVED}")].as_slice()),
            "the question played first"
        );
        assert_eq!(
            heard.last().map(String::as_str),
            Some("stop"),
            "then it was stopped"
        );
    }

    #[test]
    fn a_stop_before_the_delete_question_does_not_skip_its_box() {
        use crate::{
            activity_log::{ActivityLog, Answer},
            safety_controls::{CONFIRM_TIMEOUT, TaskControls, ask_timed},
        };
        let heard = Recorded::default();
        let voice = ReplyVoice::new(true, heard.clone());
        let controls = TaskControls::new(ActivityLog::new(None));
        // An earlier Stop, such as Esc twice on a running command.
        controls.note_asking_stop();
        // The tray opens the delete question: its check forgets that Stop.
        let stop = controls.fresh_any_stop_check();
        voice.reply(DELETE_SAVED);
        let shown = std::cell::Cell::new(false);
        let answer = ask_timed(
            &stop,
            CONFIRM_TIMEOUT,
            || {
                shown.set(true);
                (false, Duration::from_millis(300))
            },
            || {},
        );
        voice.stop();
        assert!(shown.get(), "the box opens despite the earlier Stop");
        assert_eq!(answer, Answer::Declined, "and is not a Stop of its own");
        let heard = heard.take();
        assert_eq!(
            heard.get(..2),
            Some(["stop".to_owned(), format!("say {DELETE_SAVED}")].as_slice()),
            "the question is spoken"
        );
        assert_eq!(
            heard.last().map(String::as_str),
            Some("stop"),
            "and stopped once the box closes"
        );
    }

    #[test]
    fn switching_speech_off_releases_the_esc_watch() {
        let heard = Recorded::default();
        let voice = ReplyVoice::new(true, heard.clone());
        let start = Instant::now();
        let mut window = SpeakingWindow::default();
        voice.reply(DELETE_SAVED);
        window.started(start, true);
        assert!(
            watches_stop(&window, false, start),
            "Esc twice is watched while a reply plays"
        );

        // What the tray's "Speak replies" off does.
        voice.switched_off(&mut window);

        assert_eq!(
            heard.take(),
            [
                "stop".to_owned(),
                format!("say {DELETE_SAVED}"),
                "stop".to_owned()
            ],
            "the reply is stopped"
        );
        assert!(
            !watches_stop(&window, false, start),
            "the watch is released, so Esc twice is no longer a Stop"
        );
        // A Stop is what clears a pending answer, so with the keys unwatched the
        // answer a question waits for survives an Esc twice afterwards.
        let mut pending_answer = true;
        if watches_stop(&window, false, Instant::now()) {
            pending_answer = false;
        }
        assert!(
            pending_answer,
            "Esc twice does not clear the pending answer"
        );
        voice.reply(DONE);
        assert!(heard.take().is_empty(), "and nothing more is said");
    }

    #[test]
    fn declining_a_replay_step_is_not_spoken_as_kept() {
        let replay_declined = SkillReply {
            message: "\"weekly note\": stopped at step 2: sending was not approved.".into(),
            wolf: WolfState::NotConfirmed,
            done: false,
        };
        let delete_declined = SkillReply {
            message: "Kept \"morning\".".into(),
            wolf: WolfState::NotConfirmed,
            done: false,
        };
        assert_eq!(replay_reply(&replay_declined), REPLAY_DECLINED);
        assert_ne!(replay_reply(&replay_declined), KEPT);
        assert_eq!(saved_reply(&delete_declined), KEPT);
        let failed = SkillReply {
            message: "something went wrong".into(),
            wolf: WolfState::Error,
            done: false,
        };
        assert_eq!(replay_reply(&failed), FAILED);
        assert_eq!(saved_reply(&failed), FAILED);
    }

    #[test]
    fn spoken_replies_are_off_on_a_fresh_install() {
        let dir = std::env::temp_dir().join(format!("howl-speak-{}", std::process::id()));
        let setting = SpeakSetting::at(dir.join("speak-replies"));
        let _ = fs::remove_dir_all(&dir);
        assert!(!setting.load(), "missing is off");
        setting.save(true).expect("saved");
        assert!(setting.load());
        setting.save(true).expect("saved twice");
        assert!(setting.load());
        setting.save(false).expect("cleared");
        assert!(!setting.load());
        setting.save(false).expect("clearing twice is fine");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_outcome_has_one_true_short_sentence() {
        let outcomes = [
            StepOutcome::Unmatched,
            StepOutcome::Ambiguous,
            StepOutcome::NeedsConfirmation(Impact::Send),
            StepOutcome::Blocked,
            StepOutcome::ActionFailed(howlpc::actions::contract::ActionError::Unavailable),
            StepOutcome::Completed(Verification::Verified),
            StepOutcome::Completed(Verification::Unknown),
            StepOutcome::Stopped,
            StepOutcome::Shown,
            StepOutcome::PasswordField,
            StepOutcome::Skipped,
        ];
        for outcome in outcomes {
            let said = outcome_sentence(Some(outcome));
            assert!(!said.is_empty(), "{outcome:?}");
            assert!(said.ends_with(['.', '?']), "{outcome:?}: {said}");
            assert!(
                said.split_whitespace().count() <= 12,
                "{outcome:?} is one short sentence: {said}"
            );
            assert_eq!(sentence(Some(outcome), None, false), said);
        }
        assert_eq!(outcome_sentence(None), FAILED);
        assert_eq!(
            sentence(None, Some(NO_TARGET), false),
            NO_TARGET,
            "a known failure says its own reason, not the outcome's"
        );
        assert_eq!(
            sentence(Some(StepOutcome::Unmatched), None, true),
            WHICH_ONE,
            "a miss while waiting for a choice is a question, not a failure"
        );
        assert_eq!(
            sentence(Some(StepOutcome::Unmatched), Some(ASKED), true),
            ASKED,
            "a known question keeps its own words"
        );
    }

    #[test]
    fn an_approval_question_says_the_risk_and_asks_nothing_else() {
        let impacts = [
            Impact::Routine,
            Impact::Send,
            Impact::Delete,
            Impact::Pay,
            Impact::Permissions,
            Impact::Install,
            Impact::Move,
            Impact::Unknown,
            Impact::AdminOrUac,
        ];
        for impact in impacts {
            let said = approval(impact);
            assert!(said.ends_with(['.', '?']), "{impact:?}: {said}");
            assert!(
                said.split_whitespace().count() <= 14,
                "{impact:?} is short: {said}"
            );
            match impact {
                Impact::AdminOrUac => assert!(said.ends_with("can't do that.")),
                _ => assert!(said.contains("may I go ahead?"), "{impact:?}: {said}"),
            }
        }
        assert_eq!(
            approval(Impact::Send),
            "This may send something, so may I go ahead?"
        );
    }

    #[test]
    fn a_step_question_repeats_only_the_fixed_reason() {
        use howlpc::planner::safety::Impact as Planned;
        for impact in [
            Planned::Routine,
            Planned::Send,
            Planned::Delete,
            Planned::Pay,
            Planned::Install,
            Planned::Permissions,
            Planned::Move,
            Planned::Unknown,
            Planned::Unrequested,
        ] {
            let said = step_question(impact.reason());
            assert_ne!(said, "May I go ahead?", "{impact:?} keeps its reason");
            assert!(said.ends_with("may I go ahead?"), "{impact:?}: {said}");
        }
        assert_eq!(step_question(""), "May I go ahead?");
    }

    #[test]
    fn the_fixed_reasons_are_distinct_and_never_claim_another_failure() {
        let reasons = [
            PASSWORD,
            ADMIN,
            MODEL_OFF,
            MODEL_ERROR,
            DECLINED,
            NO_ANSWER_STOP,
            ASKED,
            NO_TARGET,
            NO_SPEECH,
            VOICE_UNAVAILABLE,
            NOT_STARTED,
            DELETE_SAVED,
        ];
        for (index, reason) in reasons.iter().enumerate() {
            assert!(!reason.is_empty());
            assert!(
                !reasons[index + 1..].contains(reason),
                "a reason is said once: {reason}"
            );
        }
        assert!(!PASSWORD.contains("administrator"), "{PASSWORD}");
        assert!(!MODEL_ERROR.contains("control"), "{MODEL_ERROR}");
    }
}
