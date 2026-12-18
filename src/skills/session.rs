//! Saving, listing and replaying tasks from a front end such as the tray. The steps a
//! person just ran are kept in a [`Journal`]; "remember this as <name>" turns them into a
//! saved task, and a replay runs every control step through the shared
//! [`InstructionLoop`], so each one is outlined, can be stopped, and is safety-checked
//! again. Replay never stores an approval: a risky step asks on every replay.

use super::{
    StoreError, TaskStore,
    contract::Anchor,
    matching,
    record::{Executed, JournalEntry, Outcome, record_task},
    replay::{
        CONTROLS_UNREADABLE, Confirmation, DesktopOperation, ReplayHost, ReplayOutcome, SKIPPED,
        StopReason, replay_task, typed_value,
    },
    task::{
        AppRef, Description, Place, Task, TaskStep, TitleMatch, WindowMatch, WindowView,
        parameter_key,
    },
};
use crate::planner::prompt::INSTRUCTION_CHARS;
use crate::{
    actions::{
        contract::{Action, ActionError, ExplorerCommand, Route},
        desktop::{
            AppSpec, Chord, DesktopAction, DesktopError, DesktopReport, MAX_WAIT, WaitCondition,
            WindowInfo, WindowQuery, WindowRef, WindowSelector,
        },
    },
    app::cli::DEFAULT_TIMEOUT_MS,
    commands::reads_as_instruction,
    core::contract::{
        InstructionLoop, Operator, Planned, Proceed, Report, Resolved, Scope, Settings, Step,
        StepOutcome,
    },
    overlay::contract::WolfState,
    safety::{
        contract::{Impact, Proposal, SafetyGate},
        secret_field::{PASSWORD_REFUSAL, check_secret_field},
    },
    uia::contract::{Bounds, Snapshot, TreeQuality},
    verification::{EventVerifier, contract::Verification},
};
use std::{
    fmt::Write as _,
    time::{Duration, Instant},
};

/// What a person asked to do with saved tasks instead of running an instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillCommand {
    /// "remember this as <name>": save the steps just run.
    Save(String),
    /// "what have I saved"
    List,
    /// "<name>" or "run <name>" for a saved task.
    Replay(String),
    /// "forget <name>" or "delete saved task <name>"
    Delete(String),
}

const SAVE_PREFIXES: [&str; 6] = [
    "remember this as ",
    "remember that as ",
    "remember it as ",
    "save this as ",
    "save that as ",
    "save it as ",
];
const LIST_PHRASES: [&str; 8] = [
    "what have i saved",
    "what did i save",
    "what have i remembered",
    "list saved tasks",
    "show saved tasks",
    "saved tasks",
    "list my saved tasks",
    "show my saved tasks",
];
const DELETE_PREFIXES: [&str; 4] = [
    "forget ",
    "delete saved task ",
    "delete the saved task ",
    "delete saved ",
];
const RUN_PREFIXES: [&str; 3] = ["run ", "replay ", "do "];

/// Read `text` as a saved-task command. `saved` says whether a saved task has a name; a
/// bare name or "run <name>" replays only a name that is saved, so instructions such as
/// "run" on a Run button still reach the window.
pub fn parse_command(text: &str, saved: impl Fn(&str) -> bool) -> Option<SkillCommand> {
    let text = text.trim().trim_end_matches(['.', '?', '!']).trim();
    if let Some(command) = worded_command(text, &saved) {
        return Some(command);
    }
    let name = unquote(text);
    (!name.is_empty() && saved(&name) && name_problem(&name).is_none())
        .then_some(SkillCommand::Replay(name))
}

/// `text` as a saved-task command in words: save, list, delete, or "run <name>" for a
/// saved name. A bare name is not one.
fn worded_command(text: &str, saved: &impl Fn(&str) -> bool) -> Option<SkillCommand> {
    let lower = text.to_lowercase();
    let rest = |prefix: &str| {
        lower
            .starts_with(prefix)
            .then(|| unquote(&text[prefix.len()..]))
    };
    if let Some(name) = SAVE_PREFIXES.iter().find_map(|prefix| rest(prefix)) {
        return Some(SkillCommand::Save(name));
    }
    if LIST_PHRASES.contains(&lower.as_str()) {
        return Some(SkillCommand::List);
    }
    if let Some(name) = DELETE_PREFIXES.iter().find_map(|prefix| rest(prefix)) {
        return Some(SkillCommand::Delete(name));
    }
    RUN_PREFIXES
        .iter()
        .filter_map(|prefix| rest(prefix))
        .find(|name| saved(name))
        .map(SkillCommand::Replay)
}

/// Words an instruction to the planner can start with, and answers to Howl's questions.
/// A saved name starting with one would take over that instruction when said on its
/// own. What the guide, gesture and command resolvers read as an instruction is asked of
/// them instead, in [`name_problem`], so this list does not have to follow them.
const INSTRUCTION_WORDS: [&str; 64] = [
    "click", "press", "tap", "push", "hit", "select", "choose", "pick", "check", "uncheck", "tick",
    "untick", "toggle", "type", "enter", "write", "set", "fill", "clear", "append", "add",
    "scroll", "open", "close", "send", "save", "delete", "remove", "cancel", "ok", "okay", "yes",
    "no", "submit", "pay", "install", "allow", "deny", "run", "replay", "do", "remember", "forget",
    "switch", "go", "focus", "find", "search", "copy", "paste", "undo", "redo", "rename", "move",
    "create", "new", "what", "list", "show", "stop", "apply", "continue", "next", "back",
];

/// What to change about `name` before it can be a saved task's name, and why, when it
/// cannot be one: a bare name replays the task, so it must not read as an instruction,
/// a saved-task command or a single button word. Whether the guide, gesture and command
/// resolvers act on it is asked of them, so the check follows them as they change. What
/// to do comes first, so a long name never pushes it out of the tray's one-line label.
pub fn name_problem(name: &str) -> Option<String> {
    let words: Vec<String> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    let first = words.first()?;
    if INSTRUCTION_WORDS.contains(&first.as_str()) {
        return Some(format!(
            "use two or more words, not starting with \"{first}\" (an instruction)"
        ));
    }
    let text = name.trim().trim_end_matches(['.', '?', '!']).trim();
    if reads_as_instruction(text) || worded_command(text, &|_: &str| true).is_some() {
        return Some(format!(
            "use two or more words that are not an instruction, as \"{name}\" is one"
        ));
    }
    if words.len() < 2 {
        return Some(format!(
            "use two or more words, as \"{name}\" could be a button's name"
        ));
    }
    None
}

fn unquote(text: &str) -> String {
    text.trim()
        .trim_matches(['"', '\'', '\u{201c}', '\u{201d}', '\u{2018}', '\u{2019}'])
        .trim()
        .to_owned()
}

/// The steps a person ran recently, oldest first, for "remember this as <name>". An
/// instruction given more than [`Journal::GAP`] after the last step starts a new task.
#[derive(Debug, Default)]
pub struct Journal {
    entries: Vec<JournalEntry>,
    /// Typing steps left out because the field may be a password field, to tell.
    withheld: Vec<String>,
    last: Option<Instant>,
}

impl Journal {
    pub const GAP: Duration = Duration::from_secs(5 * 60);
    pub const LIMIT: usize = 100;

    /// A new instruction starts at `now`.
    pub fn begin(&mut self, now: Instant) {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) > Self::GAP)
        {
            self.clear();
        }
    }

    /// Note a step the instruction loop reported. Steps that never ran (unmatched,
    /// ambiguous, waiting for approval, stopped or blocked) are not noted. `window` is the
    /// window the step ran in and `after` the window's controls once it finished.
    /// `is_password` says whether the target is a password field; a step that types text
    /// is kept only when the target is known not to be one, so no secret is ever saved.
    pub fn note(
        &mut self,
        window: WindowView,
        report: &Report,
        after: Snapshot,
        is_password: Option<bool>,
        now: Instant,
    ) {
        let Some(outcome) = journal_outcome(&report.outcome) else {
            return;
        };
        let (Some(target), Some(operation)) = (&report.target, &report.operation) else {
            return;
        };
        if report.gesture.is_some() {
            self.withheld.push(format!(
                "a right or double click, drag or menu choice on \"{}\": saved tasks replay only plain control actions",
                target.name
            ));
            self.last = Some(now);
            return;
        }
        if check_secret_field(is_password, operation).is_err() {
            self.withheld.push(format!(
                "typing into \"{}\": it may be a password field, and Howl never saves what is typed there",
                target.name
            ));
            self.last = Some(now);
            return;
        }
        self.push(JournalEntry {
            window,
            step: Executed::Control {
                action: Action {
                    target: target.reference,
                    operation: operation.clone(),
                },
                before: report.before.clone(),
                after,
            },
            outcome,
            impact: report.impact.unwrap_or(Impact::Unknown),
        });
        self.last = Some(now);
    }

    /// Note a step a task ran outside the instruction loop, such as a key press or
    /// opening an app, as [`Journal::note`] notes a control step. `window` is the window
    /// in front just before it ran, when there was one: opening an app needs none, as
    /// right after sign-in, but a step that goes to a window is kept only with it.
    /// `impact` is the class trusted code gave the step before it ran.
    pub fn note_step(
        &mut self,
        window: Option<WindowView>,
        step: Executed,
        outcome: &StepOutcome,
        impact: Impact,
        now: Instant,
    ) {
        let Some(outcome) = journal_outcome(outcome) else {
            return;
        };
        let window = match (window, &step) {
            (Some(window), _) => window,
            (None, Executed::Open { window, .. }) => window.clone().unwrap_or_default(),
            (None, _) => return,
        };
        self.push(JournalEntry {
            window,
            step,
            outcome,
            impact,
        });
        self.last = Some(now);
    }

    fn push(&mut self, entry: JournalEntry) {
        if self.entries.len() == Self::LIMIT {
            self.entries.remove(0);
        }
        self.entries.push(entry);
    }

    pub fn entries(&self) -> &[JournalEntry] {
        &self.entries
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.withheld.clear();
        self.last = None;
    }
}

/// How a step that ran ended, for the journal; `None` for a step that never ran.
fn journal_outcome(outcome: &StepOutcome) -> Option<Outcome> {
    match outcome {
        StepOutcome::Completed(Verification::Verified) => Some(Outcome::Verified),
        StepOutcome::Completed(Verification::Unknown) => Some(Outcome::Unconfirmed),
        StepOutcome::ActionFailed(_) => Some(Outcome::Failed),
        _ => None,
    }
}

/// What UI Automation said about one control while checking for a password field.
/// `None` in any field means it could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldReading {
    pub name: Option<String>,
    /// The control can hold typed text: an edit, document or combo box.
    pub takes_text: Option<bool>,
    pub is_password: Option<bool>,
}

/// Whether the control named `name` that text was typed into is a password field, from
/// the window's controls. `Some(false)` only when every control that could be it was
/// read in full, at least one text control has that name, and none of those is a
/// password field. A control whose name, kind or password flag cannot be read makes the
/// answer unknown, and a label with the same name is never evidence.
pub fn password_evidence(
    name: &str,
    controls: impl IntoIterator<Item = FieldReading>,
) -> Option<bool> {
    let mut found = false;
    for control in controls {
        let control_name = control.name?;
        if control_name.trim() != name.trim() {
            continue;
        }
        match control.takes_text? {
            false => continue,
            true => match control.is_password? {
                true => return Some(true),
                false => found = true,
            },
        }
    }
    found.then_some(false)
}

/// What a saved-task command did, to show the person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillReply {
    pub message: String,
    pub wolf: WolfState,
    /// The command did what was asked.
    pub done: bool,
}

impl SkillReply {
    fn done(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            wolf: WolfState::Done,
            done: true,
        }
    }

    fn error(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            wolf: WolfState::Error,
            done: false,
        }
    }
}

fn steps(count: usize) -> String {
    if count == 1 {
        "1 step".into()
    } else {
        format!("{count} steps")
    }
}

/// Save the journal's steps as `name`, replacing a saved task with the same name. The
/// journal is cleared once the task is saved.
pub fn save(store: &mut dyn TaskStore, journal: &mut Journal, name: &str) -> SkillReply {
    let name = unquote(name);
    if let Some(problem) = name_problem(&name) {
        return SkillReply::error(format!("Nothing saved: {problem}."));
    }
    let withheld = journal.withheld.clone();
    let recording = match record_task(&name, &journal.entries, &[]) {
        Ok(recording) => recording,
        Err(error) => {
            let mut message = format!("Nothing saved: {error}.");
            if !withheld.is_empty() {
                let _ = write!(message, " Left out {}.", withheld.join("; "));
            }
            return SkillReply::error(message);
        }
    };
    let task = recording.task;
    let replaced = store.task(&task.name).is_some();
    let (name, count) = (task.name.clone(), task.steps.len());
    if let Err(error) = store.save_task(task) {
        return SkillReply::error(format!("Nothing saved: {error}."));
    }
    journal.clear();
    let saved = if replaced { "Replaced" } else { "Saved" };
    let mut message = format!(
        "{saved} \"{name}\" ({}). Say \"run {name}\" to do it again.",
        steps(count)
    );
    let skipped: Vec<String> = withheld.into_iter().chain(recording.skipped).collect();
    if !skipped.is_empty() {
        let _ = write!(
            message,
            " Left out {}: {}.",
            steps(skipped.len()),
            skipped.join("; ")
        );
    }
    SkillReply::done(message)
}

/// The saved tasks, by name, as one line.
pub fn list(store: &dyn TaskStore) -> SkillReply {
    let tasks = store.list();
    if tasks.is_empty() {
        return SkillReply::done(
            "No saved tasks yet. Do something, then say \"remember this as <name>\".",
        );
    }
    let names: Vec<String> = tasks
        .iter()
        .map(|task| format!("{} ({})", task.name, steps(task.steps.len())))
        .collect();
    SkillReply::done(format!(
        "Saved: {}. Say \"run <name>\" to replay one.",
        names.join(", ")
    ))
}

/// Delete one saved task. The caller asks the person first.
pub fn delete(store: &mut dyn TaskStore, name: &str) -> SkillReply {
    let stored = store.task(name).map(|task| task.name.clone());
    match store.delete(name) {
        Ok(()) => SkillReply::done(format!(
            "Deleted \"{}\".",
            stored.as_deref().unwrap_or(name)
        )),
        Err(error @ StoreError::NotFound(_)) => SkillReply::error(format!("{error}.")),
        Err(error) => SkillReply::error(format!("Nothing deleted: {error}.")),
    }
}

/// The desktop a replay runs on: its windows, window-level actions, and a scope for any
/// one window's controls.
pub trait ReplayDesktop {
    /// Visible application windows, front first, never Howl's own.
    fn windows(&mut self) -> Vec<WindowInfo>;
    fn execute(&mut self, action: &DesktopAction) -> Result<DesktopReport, DesktopError>;
    /// Read and act on `window`'s controls.
    fn attach(&mut self, window: &WindowInfo) -> Option<Box<dyn Scope>>;
}

/// The person's side of a replay.
pub trait ReplayUi {
    /// The person pressed the stop key.
    fn stopped(&self) -> bool;
    /// Say what the replay is doing, with the wolf working.
    fn progress(&mut self, text: &str);
    /// Outline a control action for a second before it runs. `Skip` leaves the step out;
    /// `Stop` stops the replay.
    fn outline(&mut self, planned: &Planned<'_>) -> Proceed;
    /// Show a key press, app launch or window switch for a second before it runs, waiting
    /// while the task is paused. `Skip` leaves the step out; `Stop` stops the replay.
    fn announce_action(&mut self, text: &str) -> Proceed;
    /// Show one step of a preview, with its target outlined when `bounds` is known.
    /// Nothing runs. `false` when the person stopped the preview.
    fn show_step(&mut self, text: &str, bounds: Option<Bounds>) -> bool;
    /// Ask about one risky step; `true` only on an explicit yes. Never remembered.
    fn ask(&mut self, request: &Confirmation) -> bool;
    /// Note what the replay did, such as for an activity log.
    fn record(&mut self, _event: ReplayEvent<'_>) {}
    /// The replay reads the controls of the window titled `caption`, in front, which a
    /// record of it never names.
    fn in_window(&mut self, _caption: &str) {}
}

/// What a replay did, in order: it started, ran actions, and ended.
#[derive(Debug)]
pub enum ReplayEvent<'a> {
    Started,
    /// The instruction loop ran, or tried to run, a control action for the zero-based
    /// `step`. A step that stopped at its question is not reported: the answer is.
    Acted {
        step: usize,
        report: &'a Report,
    },
    /// A window action ran for the zero-based `step`, including opening an app or
    /// switching to a window before a step. `verification` is `None` when the action
    /// could not be carried out; `sent` is whether any of its input may still have
    /// reached the window, as it always has when it was carried out.
    Desktop {
        step: usize,
        operation: &'a DesktopOperation,
        approved: bool,
        verification: Option<Verification>,
        sent: bool,
    },
    /// The zero-based `step` finished without an action of its own: a check, or a switch
    /// to a window that was already in front.
    Passed {
        step: usize,
        task_step: &'a TaskStep,
    },
    /// The person chose Skip when a window action of the zero-based `step` was shown, so
    /// it did not run. A skipped control action is reported as `Acted`.
    Skipped {
        step: usize,
    },
    /// A preview showed the zero-based `step` and ran nothing. `found` is false when the
    /// step's window or control is not on screen now.
    Shown {
        step: usize,
        found: bool,
    },
    Ended(&'a ReplayOutcome),
}

const STOPPED: &str = "you stopped the replay";
const NOT_APPROVED: &str = "it was not approved";
const NO_ADMIN: &str = "Howl never runs administrator actions";
const CONTROL_CHANGED: &str = "the control changed before it could run";
const UNREAD_WINDOW: &str = "the window could not be read yet";

/// Whether the replay stopped because the person pressed the stop key.
pub fn stopped_by_user(reason: &StopReason) -> bool {
    matches!(reason, StopReason::Failed(reason) if reason == STOPPED)
}

/// Whether a failed replay's reason is one of Howl's fixed texts, so it holds no window
/// title, typed text or launch error and can be shown as is.
pub fn fixed_reason(reason: &str) -> bool {
    [
        NOT_APPROVED,
        NO_ADMIN,
        CONTROL_CHANGED,
        CONTROLS_UNREADABLE,
        PASSWORD_REFUSAL,
    ]
    .contains(&reason)
        || [
            ActionError::StaleTarget,
            ActionError::Unavailable,
            ActionError::NeedsForeground,
            ActionError::Interrupted,
        ]
        .into_iter()
        .any(|error| action_failed(error) == reason)
        || [
            DesktopError::EmptyQuery,
            DesktopError::NoMatch,
            DesktopError::StaleWindow,
            DesktopError::NotAppWindow,
            DesktopError::InvalidApp,
            DesktopError::AppNotFound,
            DesktopError::TimeoutTooLong,
            DesktopError::Minimized,
            DesktopError::Disabled,
            DesktopError::UserInputActive,
            DesktopError::FocusRefused,
            DesktopError::FocusLost,
            DesktopError::InputRejected,
            DesktopError::InputBlocked,
            DesktopError::Unavailable,
        ]
        .iter()
        .any(|error| error.to_string() == reason)
}

fn action_failed(error: ActionError) -> String {
    format!("the action failed ({error:?})")
}

/// How long replay waits for each step's effect: the same as a live instruction, so a
/// step that verified when it was recorded also verifies when it replays.
pub const REPLAY_TIMEOUT: Duration = Duration::from_millis(DEFAULT_TIMEOUT_MS);
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// A replay's result for the person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayReply {
    pub outcome: ReplayOutcome,
    pub reply: SkillReply,
    /// What the planner finishes the task with, when the replay stopped at a control
    /// step it could no longer find and so sent nothing for it.
    pub rest: Option<Rest>,
}

/// The part of a saved task the planner is asked to finish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rest {
    /// The task's steps and how many are done, in Howl's words.
    pub instruction: String,
    /// The class every action of the planner asks at least as: the recorded class of the
    /// steps left when they all share one, unknown when they differ, and routine when
    /// none of them asks. No step of the planner's is known to be any one saved step, so
    /// each asks as the steps left would on a replay.
    pub floor: Impact,
    /// The window titles the steps name, as the instruction gives them.
    pub windows: Vec<String>,
}

/// Replay `task`: control steps run through the shared instruction loop with `safety`,
/// window steps through the desktop. Stops on the first failed or unconfirmed step.
pub fn replay(
    task: &Task,
    desktop: &mut dyn ReplayDesktop,
    ui: &mut dyn ReplayUi,
    safety: &dyn SafetyGate,
    timeout: Duration,
) -> ReplayReply {
    ui.progress(&format!("Replaying \"{}\"", task.name));
    ui.record(ReplayEvent::Started);
    let mut host = LoopHost {
        desktop,
        ui,
        safety,
        timeout,
        scope: None,
        snapshot: None,
        approved: None,
        stopped: false,
        step: 0,
        logged: false,
        skipped: 0,
    };
    let mut outcome = replay_task(task, &[], &mut host, timeout.max(Duration::from_secs(2)));
    let skipped = host.skipped;
    if let ReplayOutcome::Stopped(stop) = &mut outcome
        && host.stopped
        && matches!(stop.reason, StopReason::Declined(_))
    {
        stop.reason = StopReason::Failed(STOPPED.into());
    }
    ui.record(ReplayEvent::Ended(&outcome));
    let name = &task.name;
    let reply = match &outcome {
        ReplayOutcome::Completed if skipped > 0 => SkillReply::done(format!(
            "Replayed \"{name}\" ({}, {skipped} skipped).",
            steps(task.steps.len())
        )),
        ReplayOutcome::Completed => SkillReply::done(format!(
            "Replayed \"{name}\" ({}).",
            steps(task.steps.len())
        )),
        ReplayOutcome::NotStarted { .. } => SkillReply::error(outcome.to_string()),
        ReplayOutcome::Stopped(stop) => SkillReply {
            message: format!("\"{name}\": {stop}."),
            wolf: match &stop.reason {
                reason if stopped_by_user(reason) => WolfState::Stopped,
                StopReason::Blocked(_) => WolfState::Stopped,
                StopReason::Declined(_) => WolfState::NotConfirmed,
                _ => WolfState::Error,
            },
            done: false,
        },
    };
    let (rest, reply) = match rest_for_planner(task, &outcome) {
        Ok(rest) => (rest, reply),
        Err(too_long) => (
            None,
            SkillReply {
                message: format!("{} {too_long}", reply.message),
                ..reply
            },
        ),
    };
    ReplayReply {
        outcome,
        reply,
        rest,
    }
}

/// What the planner is asked to do when a replay stopped at a control step whose
/// control is gone or no longer unique, such as a button that moved or was renamed.
/// Nothing was sent for that step: its control was never resolved. Any other stop, such
/// as a no, a stop or an unconfirmed effect, is not routed around. The instruction must
/// reach the planner whole: when every step does not fit, the steps done are left out,
/// with how many there were and where it stopped first; when the steps left still do
/// not fit, nothing is handed over and the reason is returned instead.
fn rest_for_planner(task: &Task, outcome: &ReplayOutcome) -> Result<Option<Rest>, String> {
    let ReplayOutcome::Stopped(stop) = outcome else {
        return Ok(None);
    };
    if !matches!(stop.reason, StopReason::NotFound | StopReason::Ambiguous)
        || !matches!(task.steps.get(stop.step), Some(TaskStep::Control { .. }))
    {
        return Ok(None);
    }
    let listed: Vec<String> = task
        .steps
        .iter()
        .enumerate()
        .map(|(index, step)| format!("{}. {}", index + 1, step.for_planner()))
        .collect();
    let mut risky = task.steps[stop.step..]
        .iter()
        .map(TaskStep::recorded_impact)
        .filter(|impact| *impact != Impact::Routine);
    let floor = match risky.next() {
        None => Impact::Routine,
        Some(first) if risky.all(|impact| impact == first) => first,
        Some(_) => Impact::Unknown,
    };
    let whole = format!(
        "Finish the saved task \"{}\". Its steps: {}. {} of {} steps done; do not repeat them. Step {} no longer matches the screen.",
        task.name,
        listed.join("; "),
        stop.step,
        task.steps.len(),
        stop.step + 1
    );
    let left = format!(
        "Finish the saved task \"{}\": {} of {} steps done; do not repeat them. Step {} no longer matches the screen. The steps left: {}.",
        task.name,
        stop.step,
        task.steps.len(),
        stop.step + 1,
        listed[stop.step..].join("; ")
    );
    let fits = |text: &String| text.chars().count() <= INSTRUCTION_CHARS;
    match [whole, left].into_iter().find(fits) {
        Some(instruction) => Ok(Some(Rest {
            instruction,
            floor,
            windows: task
                .steps
                .iter()
                .filter_map(|step| match step {
                    TaskStep::SwitchTo(window) | TaskStep::WaitFor { window, .. } => {
                        window.title.as_ref()
                    }
                    _ => None,
                })
                .map(|(TitleMatch::Exact(title) | TitleMatch::Contains(title))| title.to_string())
                .collect(),
        })),
        None => Err(
            "The steps left are too long to hand to the planner, so nothing more was run."
                .to_owned(),
        ),
    }
}

/// What a preview of a saved task showed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Previewed {
    pub reply: SkillReply,
    /// The preview did not reach the end: the person stopped it, or a value is missing.
    pub ended: bool,
}

/// Show every step of `task` in turn and run nothing: no window is opened, switched to or
/// pressed, and no control is acted on. A step's control is looked for in the window the
/// step expects, as it is now, and outlined when found; a step whose window or control is
/// not on screen now is marked, since an earlier step may be what brings it up.
pub fn preview(task: &Task, desktop: &mut dyn ReplayDesktop, ui: &mut dyn ReplayUi) -> Previewed {
    let values = match task.bind(&[]) {
        Ok(values) => values,
        Err(error) => {
            return Previewed {
                reply: SkillReply::error(
                    ReplayOutcome::NotStarted {
                        task: task.name.clone(),
                        error,
                    }
                    .to_string(),
                ),
                ended: true,
            };
        }
    };
    let total = task.steps.len();
    let mut context = task.home.clone();
    let mut missing = Vec::new();
    for (index, step) in task.steps.iter().enumerate() {
        let window = context
            .as_ref()
            .and_then(|place| place.window.fill(&values).ok());
        let found = match step {
            TaskStep::Control { anchor, .. } => target_now(desktop, window.as_ref(), anchor),
            TaskStep::Check { role, name } => name.fill(&values).ok().and_then(|name| {
                let anchor = Anchor { role: *role, name };
                target_now(desktop, window.as_ref(), &anchor)
            }),
            TaskStep::SwitchTo(target) | TaskStep::WaitFor { window: target, .. } => {
                window_now(desktop, target.fill(&values).ok().as_ref()).map(|_| None)
            }
            TaskStep::Press { .. } => window_now(desktop, window.as_ref()).map(|_| None),
            TaskStep::Open { .. } => Some(None),
        };
        match step {
            TaskStep::Open { app, window, .. } => {
                context = Some(Place {
                    app: Some(app.clone()),
                    window: window.clone(),
                });
            }
            TaskStep::SwitchTo(window) => {
                context = Some(Place {
                    app: window.process.clone().map(AppRef::Name),
                    window: window.clone(),
                });
            }
            _ => {}
        }
        let mut text = format!("Step {} of {total}: {step}", index + 1);
        if found.is_none() {
            text.push_str(" (not on screen now)");
            missing.push(index + 1);
        }
        let shown = !ui.stopped() && {
            ui.record(ReplayEvent::Shown {
                step: index,
                found: found.is_some(),
            });
            ui.show_step(&text, found.flatten())
        };
        if !shown {
            return Previewed {
                reply: SkillReply {
                    message: format!("Preview of \"{}\" stopped. Nothing was run.", task.name),
                    wolf: WolfState::Stopped,
                    done: false,
                },
                ended: true,
            };
        }
    }
    let mut message = format!(
        "Previewed \"{}\" ({}). Nothing was run.",
        task.name,
        steps(total)
    );
    if !missing.is_empty() {
        let numbers: Vec<String> = missing.iter().map(usize::to_string).collect();
        let _ = write!(message, " Not on screen now: step {}.", numbers.join(", "));
    }
    Previewed {
        reply: SkillReply::done(message),
        ended: false,
    }
}

/// The open window a preview step expects, as it is now: one matching `window`, or the
/// window in front when the step expects none.
fn window_now(
    desktop: &mut dyn ReplayDesktop,
    window: Option<&WindowMatch<String>>,
) -> Option<WindowInfo> {
    let windows = desktop.windows();
    match window {
        Some(window) => windows
            .into_iter()
            .find(|open| window.matches(&view_of(open))),
        None => windows.into_iter().next(),
    }
}

/// Where the one control matching `anchor` is in the window a preview step expects.
/// `None` when that window, or exactly one such control, is not on screen now;
/// `Some(None)` when the control is there but its place cannot be read.
fn target_now(
    desktop: &mut dyn ReplayDesktop,
    window: Option<&WindowMatch<String>>,
    anchor: &Anchor,
) -> Option<Option<Bounds>> {
    let open = window_now(desktop, window)?;
    let mut scope = desktop.attach(&open)?;
    let snapshot = scope.snapshot();
    let mut targets = matching(anchor, &snapshot);
    match (targets.next(), targets.next()) {
        (Some(target), None) => Some(scope.bounds(target.reference)),
        _ => None,
    }
}

/// How the action layer opens `app`. A shell target's window is told apart by its
/// program when that is known, else as [`crate::actions::open::shell_window`] reads the
/// target.
pub fn open_spec(app: &AppRef) -> AppSpec {
    match app {
        AppRef::Name(name) => AppSpec::Name(name.clone()),
        AppRef::Path(path) => AppSpec::Path(path.clone()),
        AppRef::Shell { target, program } => AppSpec::Shell {
            target: target.clone(),
            window: match program {
                Some(program) if !program.is_empty() => {
                    crate::actions::desktop::ShellWindow::Program(program.clone())
                }
                _ => crate::actions::open::shell_window(target),
            },
        },
    }
}

struct LoopHost<'a> {
    desktop: &'a mut dyn ReplayDesktop,
    ui: &'a mut dyn ReplayUi,
    safety: &'a dyn SafetyGate,
    timeout: Duration,
    scope: Option<(WindowRef, Box<dyn Scope>)>,
    /// The snapshot replay last resolved a step against.
    snapshot: Option<Snapshot>,
    /// The step the person just approved, for the next action only.
    approved: Option<Confirmation>,
    /// A question was not asked because the person had pressed the stop key.
    stopped: bool,
    /// The zero-based step being replayed.
    step: usize,
    /// Whether that step has written an action line.
    logged: bool,
    /// How many steps the person skipped.
    skipped: usize,
}

impl LoopHost<'_> {
    fn check_stop(&self) -> Result<(), String> {
        if self.ui.stopped() {
            Err(STOPPED.into())
        } else {
            Ok(())
        }
    }

    /// Show a window action before it runs; `Err` when the person skipped or stopped it.
    fn shown(&mut self, text: &str) -> Result<(), String> {
        match self.ui.announce_action(text) {
            Proceed::Act => Ok(()),
            Proceed::Skip => {
                self.skipped += 1;
                self.logged = true;
                self.ui.record(ReplayEvent::Skipped { step: self.step });
                Err(SKIPPED.into())
            }
            Proceed::Stop => Err(STOPPED.into()),
        }
    }

    fn find_window(&mut self, view: &WindowView) -> Result<WindowRef, String> {
        self.desktop
            .windows()
            .into_iter()
            .find(|info| view_of(info) == *view)
            .map(|info| info.window)
            .ok_or_else(|| format!("the window \"{}\" closed", view.title))
    }
}

fn view_of(info: &WindowInfo) -> WindowView {
    WindowView {
        title: info.title.clone(),
        class: info.class.clone(),
        process: info.process.clone(),
    }
}

impl ReplayHost for LoopHost<'_> {
    fn windows(&mut self) -> Vec<WindowView> {
        self.desktop.windows().iter().map(view_of).collect()
    }

    fn snapshot(&mut self) -> Snapshot {
        let unavailable = Snapshot {
            version: 0,
            quality: TreeQuality::Unavailable,
            elements: Vec::new(),
        };
        let Some(front) = self.desktop.windows().into_iter().next() else {
            self.scope = None;
            return unavailable;
        };
        self.ui.in_window(&front.title);
        if self
            .scope
            .as_ref()
            .is_none_or(|(window, _)| *window != front.window)
        {
            self.scope = self
                .desktop
                .attach(&front)
                .map(|scope| (front.window, scope));
        }
        let snapshot = match &mut self.scope {
            Some((_, scope)) => scope.snapshot(),
            None => unavailable,
        };
        self.snapshot = Some(snapshot.clone());
        snapshot
    }

    fn act(&mut self, action: &Action) -> Result<Verification, String> {
        let asked = self.approved.take();
        self.check_stop()?;
        let snapshot = self
            .snapshot
            .take()
            .ok_or("the window's controls were not read")?;
        let (_, scope) = self
            .scope
            .as_mut()
            .ok_or("the window's controls could not be read")?;
        let impact = asked.as_ref().map_or(Impact::Routine, |asked| asked.impact);
        let proposal = Proposal {
            action: action.clone(),
            impact,
        };
        let mut operator = ReplayOperator {
            ui: &mut *self.ui,
            step: self.step,
            approved: asked.is_some(),
            asked,
        };
        let report = InstructionLoop {
            scope: &mut **scope,
            safety: self.safety,
            verifier: &mut EventVerifier,
            operator: &mut operator,
            settings: Settings {
                route: Route::ForegroundAllowed,
                confirm_live: false,
                timeout: self.timeout,
            },
        }
        .run_on(
            snapshot,
            Step::new(move |_: &Snapshot| Resolved::Proposal(proposal.clone())),
        );
        if !matches!(report.outcome, StepOutcome::NeedsConfirmation(_)) {
            self.logged = true;
            self.ui.record(ReplayEvent::Acted {
                step: self.step,
                report: &report,
            });
        }
        match report.outcome {
            StepOutcome::Completed(verification) => Ok(verification),
            StepOutcome::Stopped => Err(STOPPED.into()),
            StepOutcome::Skipped => {
                self.skipped += 1;
                Err(SKIPPED.into())
            }
            StepOutcome::NeedsConfirmation(_) if self.ui.stopped() => Err(STOPPED.into()),
            StepOutcome::NeedsConfirmation(_) => Err(NOT_APPROVED.into()),
            StepOutcome::Blocked => Err(NO_ADMIN.into()),
            StepOutcome::PasswordField => Err(PASSWORD_REFUSAL.into()),
            StepOutcome::ActionFailed(error) => Err(action_failed(error)),
            StepOutcome::Unmatched | StepOutcome::Ambiguous | StepOutcome::Shown => {
                Err(CONTROL_CHANGED.into())
            }
            StepOutcome::UnreadWindow => Err(UNREAD_WINDOW.into()),
        }
    }

    fn desktop(&mut self, operation: &DesktopOperation) -> Result<Verification, String> {
        let approved = self.approved.take().is_some();
        self.check_stop()?;
        let action = match operation {
            DesktopOperation::Open(app) => {
                self.shown(&format!("Opening {}", app.label()))?;
                DesktopAction::Open {
                    app: open_spec(app),
                    timeout: OPEN_TIMEOUT.min(MAX_WAIT),
                }
            }
            DesktopOperation::SwitchTo(view) => {
                let target = self.find_window(view)?;
                self.shown(&format!("Switching to {}", window_name(view)))?;
                DesktopAction::SwitchTo(WindowSelector::Window(target))
            }
            DesktopOperation::Press { window, chord } => {
                let parsed: Chord = chord.parse().map_err(|error| {
                    format!("\"{chord}\" is not a key Howl can press ({error})")
                })?;
                let target = self.find_window(window)?;
                self.shown(&format!("Pressing {chord}"))?;
                DesktopAction::Press {
                    target: WindowSelector::Window(target),
                    chord: parsed,
                }
            }
            DesktopOperation::WaitFor { window, timeout } => DesktopAction::Wait {
                condition: WaitCondition::Appears(query(window)),
                timeout: (*timeout).min(MAX_WAIT),
            },
        };
        self.scope = None;
        self.snapshot = None;
        let result = self.desktop.execute(&action);
        let sent = result
            .as_ref()
            .map_or_else(|error| !error.sent_nothing(), |_| true);
        let result = result
            .map(|report| report.verification())
            .map_err(|error| error.to_string());
        self.logged = true;
        self.ui.record(ReplayEvent::Desktop {
            step: self.step,
            operation,
            approved,
            verification: result.as_ref().ok().copied(),
            sent,
        });
        result
    }

    fn replaces_existing(&mut self, _command: &ExplorerCommand) -> Result<bool, String> {
        Err("not checked during a replay".into())
    }

    fn confirm(&mut self, request: &Confirmation) -> bool {
        self.approved = None;
        if self.ui.stopped() {
            self.stopped = true;
            return false;
        }
        let approved = self.ui.ask(request);
        // Stop closes an open question as a no, and the replay ends as stopped, not declined.
        if self.ui.stopped() {
            self.stopped = true;
            return false;
        }
        if !approved {
            return false;
        }
        self.approved = Some(request.clone());
        true
    }

    fn announce(&mut self, message: &str) {
        self.ui.progress(message);
    }

    fn begin_step(&mut self, step: usize) {
        self.step = step;
        self.logged = false;
    }

    fn end_step(&mut self, task_step: &TaskStep) {
        if !self.logged {
            self.ui.record(ReplayEvent::Passed {
                step: self.step,
                task_step,
            });
        }
    }
}

/// How the preview names a window: its title, or its program when it has none.
fn window_name(view: &WindowView) -> &str {
    [view.title.trim(), view.process.trim()]
        .into_iter()
        .find(|name| !name.is_empty())
        .unwrap_or("the task's window")
}

fn query(window: &WindowMatch<String>) -> WindowQuery {
    WindowQuery {
        title: window.title.as_ref().map(|title| match title {
            TitleMatch::Exact(text) => crate::actions::desktop::TitleMatch::Exact(text.clone()),
            TitleMatch::Contains(text) => {
                crate::actions::desktop::TitleMatch::Contains(text.clone())
            }
        }),
        process: window.process.clone(),
    }
}

/// Answers the instruction loop's question with the person's approval of this exact
/// step when replay just asked about it with the same class, and asks again otherwise,
/// about the same step in the same words.
struct ReplayOperator<'a> {
    ui: &'a mut dyn ReplayUi,
    /// The zero-based step the action belongs to.
    step: usize,
    /// What replay asked about this step before it ran, if anything.
    asked: Option<Confirmation>,
    /// Whether the person's yes to `asked` still answers one question of its class.
    approved: bool,
}

impl Operator for ReplayOperator<'_> {
    fn confirm(&mut self, planned: &Planned<'_>) -> bool {
        if std::mem::take(&mut self.approved)
            && self
                .asked
                .as_ref()
                .is_some_and(|asked| asked.impact == planned.impact)
        {
            return true;
        }
        let (step, description, value) = match &self.asked {
            Some(asked) => (asked.step, asked.description.clone(), asked.value.clone()),
            None => (
                self.step,
                Description::acting_on(planned.target.role, &planned.target.name),
                typed_value(planned.operation),
            ),
        };
        !self.ui.stopped()
            && self.ui.ask(&Confirmation {
                step,
                description,
                impact: planned.impact,
                value,
            })
    }

    fn about_to_act(&mut self, planned: &Planned<'_>) -> Proceed {
        if self.ui.stopped() {
            return Proceed::Stop;
        }
        match self.ui.outline(planned) {
            Proceed::Act if self.ui.stopped() => Proceed::Stop,
            shown => shown,
        }
    }
}

/// Whether a saved task has this name, ignoring case, spacing and punctuation.
pub fn is_saved(store: &dyn TaskStore, name: &str) -> bool {
    !parameter_key(name).is_empty() && store.task(name).is_some()
}
