//! Multi-step tasks in the tray. An instruction the fixed grammar cannot run as one
//! command goes to the planner: the chosen model writes the steps, and each step runs
//! through the shared instruction loop with the same outline, stop key, safety and
//! verification as a typed command. The planner's trusted safety decides what asks;
//! a model can add a question but never remove one.

use crate::{
    activity_log::{self, Answer, Entry},
    safety_controls::CONFIRM_TIMEOUT,
    shell::{self, Presenter, Preview, StepResult},
};
use howlpc::{
    actions::{
        contract::{Action as UiAction, ActionError, Operation, Route},
        desktop::{Chord, Key, Modifiers},
    },
    brain::models::{ModelFailure, ModelSettings},
    commands::guide,
    core::contract::{
        InstructionLoop, Operator, Planned, Report, Resolved, Scope, Settings, Step, StepOutcome,
    },
    llm::{LocalModelError, LocalSettings, LocalSettingsFile, ModelSpec},
    planner::{
        ActState, Action, Approval, ApprovalRequest, Approver, Boundaries, Clock, Control,
        Evidence, Execution, Executor, Impact, Inbox, Limits, Model, ModelError, Observer, Op,
        Outcome, Prompt, Snapshot as Table, StepState, Stuck, Task, safety,
    },
    safety::{
        FixedPolicy,
        contract::{Impact as ProductImpact, Proposal},
        secret_field, typing_into,
    },
    uia::contract::{Element, ElementRef, Role, Snapshot, TreeQuality},
    verification::{EventVerifier, contract::Verification},
};
use std::{
    cell::RefCell,
    collections::HashMap,
    time::{Duration, Instant},
};

/// Shown when no model is on, after what the grammar said.
pub const NEEDS_MODEL: &str = "A multi-step task needs a model. Switch on a cloud model in model settings, or turn on the local model, then try again.";
const NOT_DOWNLOADED: &str = "A multi-step task needs a model. The local model is on but not downloaded yet: download it in model settings, or switch on a cloud model.";
const STOPPED_BY_USER: &str = "the user stopped the task";
/// Shown when the cloud model a task uses was switched off while the task ran.
const MODEL_OFF: &str =
    "The cloud model was switched off, so the task stopped. Nothing more was sent.";
const SUMMARY_LIMIT: usize = 120;

/// Which model a task uses: the cloud model the user switched on, else the local model
/// when it is on and downloaded, else nothing, with the reason in plain words. Cloud
/// settings that cannot be read choose nothing, so the user's cloud choice is never
/// silently replaced by the local model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Cloud(ModelSettings),
    Local(&'static ModelSpec),
    None(String),
}

impl Choice {
    /// Whether a task that chose this model may still send it a request, given the cloud
    /// choice saved now. A cloud model must still be the saved choice: only a model the
    /// user switched on after accepting its privacy notice is saved, so a model switched
    /// off, replaced or unreadable is no. The local model does not depend on the cloud
    /// choice.
    pub fn still_on(&self, saved: Result<ModelSettings, ModelFailure>) -> bool {
        match self {
            Choice::Cloud(settings) => saved.is_ok_and(|saved| saved == *settings),
            Choice::Local(_) => true,
            Choice::None(_) => false,
        }
    }
}

/// The local model a task may use: the one chosen in the Models window when the local
/// model is turned on there, nothing when it is turned off. Without a saved choice the
/// default for this PC applies (off below 8 GB of memory); an unreadable one is off.
pub fn saved_local(
    file: Option<&LocalSettingsFile>,
    total_memory: Option<u64>,
) -> Option<&'static ModelSpec> {
    file.map_or_else(
        || LocalSettings::default_for(total_memory),
        |file| file.load_or_default(total_memory),
    )
    .active()
}

/// `cloud` is the saved cloud choice; `local` is the local model the user has on (see
/// [`saved_local`]); `local_ready` checks that it is on disk.
pub fn choose(
    cloud: Result<ModelSettings, ModelFailure>,
    local: Option<&'static ModelSpec>,
    local_ready: impl Fn(&ModelSpec) -> Result<(), LocalModelError>,
) -> Choice {
    match cloud {
        Ok(ModelSettings::Off) => {}
        Ok(settings) => return Choice::Cloud(settings),
        Err(failure) => return Choice::None(format!("{} Nothing was run.", failure.message())),
    }
    match local.map(|spec| (spec, local_ready(spec))) {
        Some((spec, Ok(()))) => Choice::Local(spec),
        Some((_, Err(LocalModelError::NotDownloaded { .. }))) => {
            Choice::None(NOT_DOWNLOADED.into())
        }
        Some((_, Err(error))) => Choice::None(sentence(&error.to_string())),
        None => Choice::None(NEEDS_MODEL.into()),
    }
}

/// A model's or runtime's error text as a sentence of its own.
fn sentence(text: &str) -> String {
    let text = text.trim().trim_end_matches('.');
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => format!("{}{}.", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

/// Where a task acts: the window the loop drives, and the window-level actions the
/// loop does not cover.
pub trait Desk {
    fn scope(&mut self) -> &mut dyn Scope;
    /// Open or switch to an app by name. On success the scope is its window; `true`
    /// when its window was seen.
    fn open(&mut self, app: &str) -> Result<bool, String>;
    /// Press `chord` in the scope's window, wherever its focus is; `true` when a change
    /// was seen. Immediately before sending, after bringing the window to the front,
    /// the desk must look again: it refuses when the keyboard focus is outside the
    /// scope's window, or when the chord types or pastes and the focused control is,
    /// or may be, a password field.
    fn press(&mut self, chord: &Chord) -> Result<bool, PressRefused>;
    /// What identifies an element of the latest snapshot across snapshots (UI
    /// Automation's runtime id), when it can be read.
    fn identity(&mut self, element: ElementRef) -> Option<Vec<i32>>;
    /// Whether an element of the latest snapshot is a password field.
    fn is_password(&mut self, element: ElementRef) -> Option<bool>;
    /// Whether the control with keyboard focus is a password field.
    fn focused_is_password(&mut self) -> Option<bool>;
}

/// Why a key press was not sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PressRefused {
    /// The chord would type or paste into a password field.
    Password,
    Other(String),
}

/// The check a desk makes right before sending `chord`.
pub fn press_check(
    chord: &Chord,
    focus_in_window: bool,
    focused_is_password: Option<bool>,
) -> Result<(), PressRefused> {
    if !focus_in_window {
        return Err(PressRefused::Other(
            "the keyboard focus is not in the window".into(),
        ));
    }
    secret_field::check_chord_into_focus(chord, focused_is_password)
        .map_err(|_| PressRefused::Password)
}

/// A question for the user before a step runs. Howl builds it from the action and
/// the screen; the model's own question is only a note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub description: String,
    pub reason: &'static str,
    pub model_note: Option<String>,
}

impl Question {
    fn from_request(request: &ApprovalRequest) -> Self {
        Self {
            description: request.description.clone(),
            reason: request.impact.reason(),
            model_note: request.model_note.clone(),
        }
    }

    pub fn text(&self) -> String {
        let mut text = format!("{}?\r\n\r\n{}", self.description, self.reason);
        if let Some(note) = &self.model_note {
            text.push_str("\r\nThe model's note: ");
            text.push_str(&shell::brief(note, SUMMARY_LIMIT));
        }
        text
    }
}

/// The user's side of a task.
pub struct People<'a> {
    /// Shows each action first. Its step hook writes each step the instruction loop
    /// ran to the activity log, as for a single command.
    pub presenter: &'a mut dyn Presenter,
    /// Ask a yes/no question. `None` when no answer came back, because the user stopped
    /// the task or the question could not be shown; it counts as no and is not logged.
    pub ask: &'a mut dyn FnMut(&Question) -> Option<Answer>,
    /// Writes an activity-log entry the step hook does not: each answer to a question,
    /// and each key press or app launch.
    pub log: &'a dyn Fn(Entry),
    pub stopped: &'a dyn Fn() -> bool,
    /// Whether the model the task uses is still switched on. Asked immediately before
    /// each model request.
    pub model_on: &'a dyn Fn() -> bool,
}

/// Why a task stopped although the planner did not ask it to.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Halt {
    Declined(String),
    /// Nobody answered the question about this step in time.
    NoAnswer(String),
    Blocked(String),
    Password,
    ModelOff,
}

/// Control ids for the whole task. An id is bound to the control's identity (UI
/// Automation's runtime id), so it never moves to another control: when its control
/// is gone the id is gone, and an action on it is refused. A control whose identity
/// cannot be read gets a new id at every read, so no earlier id can reach it.
#[derive(Default)]
struct Ids {
    known: HashMap<Vec<i32>, u32>,
    last: u32,
}

impl Ids {
    fn assign(
        &mut self,
        snapshot: &Snapshot,
        identity: &mut dyn FnMut(ElementRef) -> Option<Vec<i32>>,
    ) -> Vec<(ElementRef, Control)> {
        if snapshot.quality == TreeQuality::Unavailable {
            return Vec::new();
        }
        let mut rows = Vec::new();
        for element in &snapshot.elements {
            let last = &mut self.last;
            let mut fresh = || {
                *last += 1;
                *last
            };
            let id = match identity(element.reference) {
                Some(key) => *self.known.entry(key).or_insert_with(fresh),
                None => fresh(),
            };
            rows.push((
                element.reference,
                Control {
                    id,
                    role: role_name(element.role).into(),
                    name: element.name.clone(),
                    value: String::new(),
                    enabled: true,
                },
            ));
        }
        rows
    }
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::Button => "button",
        Role::Edit => "edit",
        Role::Checkbox => "checkbox",
        Role::Document => "document",
        Role::Other => "other",
    }
}

fn product_impact(impact: Impact) -> ProductImpact {
    match impact {
        Impact::Routine => ProductImpact::Routine,
        Impact::Send => ProductImpact::Send,
        Impact::Delete => ProductImpact::Delete,
        Impact::Pay => ProductImpact::Pay,
        Impact::Install => ProductImpact::Install,
        Impact::Permissions => ProductImpact::Permissions,
        Impact::Unknown => ProductImpact::Unknown,
        Impact::Unrequested => ProductImpact::Routine,
    }
}

fn planner_impact(impact: ProductImpact) -> Impact {
    match impact {
        ProductImpact::Routine => Impact::Routine,
        ProductImpact::Send => Impact::Send,
        ProductImpact::Delete => Impact::Delete,
        ProductImpact::Pay => Impact::Pay,
        ProductImpact::Install => Impact::Install,
        ProductImpact::Permissions | ProductImpact::AdminOrUac => Impact::Permissions,
        ProductImpact::Unknown => Impact::Unknown,
    }
}

/// The instruction loop's operation for a control action; `None` for a key press or
/// opening an app, which run outside the loop.
fn loop_operation(op: &Op) -> Option<Operation> {
    match op {
        Op::Click { .. } => Some(Operation::Invoke),
        Op::Type { text, .. } => Some(Operation::SetValue(text.clone())),
        Op::Toggle { .. } => Some(Operation::Toggle),
        Op::Scroll { lines, .. } => Some(Operation::Scroll { lines: *lines }),
        Op::Select { .. } => Some(Operation::Select),
        Op::Open { .. } | Op::Press { .. } => None,
    }
}

/// The activity log's instruction and action for `op`, described by Howl as
/// `description`, with any text it types left out.
fn log_words(description: &str, op: &Op) -> (String, String) {
    match (op, loop_operation(op)) {
        (_, Some(operation)) => (
            activity_log::instruction_text(description, Some(&operation)),
            activity_log::action_text(&operation),
        ),
        (Op::Press { keys, .. }, None) if types_a_character(keys) => (
            description
                .strip_prefix(&format!("Press {keys}"))
                .map_or_else(
                    || activity_log::HIDDEN_INSTRUCTION.to_owned(),
                    |rest| format!("Press {}{rest}", activity_log::HIDDEN_TEXT),
                ),
            "press 1 character key (key not logged)".to_owned(),
        ),
        (Op::Press { keys, .. }, None) => (description.to_owned(), format!("press {keys}")),
        (Op::Open { app }, None) => (description.to_owned(), format!("open {app}")),
        (_, None) => (description.to_owned(), op.verb().to_owned()),
    }
}

/// `element` named for the activity log as [`activity_log::control_text`] names it,
/// judged against `words`, the user's own instructions: Howl's description always
/// quotes the name, so it cannot show whether the user said it. A name it keeps is
/// quoted as [`safety::describe`] quotes it.
fn log_target(element: &Element, op: &Op, words: &str) -> String {
    let operation = loop_operation(op);
    let label = activity_log::control_text(&element.name, element.role, operation.as_ref(), words);
    match label.as_str() {
        "edit box" | "document" | "control" => label,
        _ => safety::quote(&label, 60),
    }
}

/// `description` with every quoted copy of `element`'s name replaced by
/// [`log_target`], as Windows can fill a control's name from what it holds. A Select
/// quotes it twice, as the option chosen and as the control.
fn log_description(description: &str, element: &Element, op: &Op, words: &str) -> String {
    let quoted = safety::quote(&element.name, 60);
    let target = log_target(element, op, words);
    if target == quoted {
        return description.to_owned();
    }
    let masked = description.replace(&quoted, &target);
    match op {
        Op::Select { option, .. } if option.trim().eq_ignore_ascii_case(element.name.trim()) => {
            masked.replace(&safety::quote(option, 60), &target)
        }
        _ => masked,
    }
}

/// Whether pressing `keys` types a character, so a run of presses could spell out text.
/// Ctrl+Alt counts too, as AltGr types characters on many layouts.
fn types_a_character(keys: &str) -> bool {
    keys.parse::<Chord>().is_ok_and(|chord| {
        let printable = matches!(
            chord.key,
            Key::Letter(_)
                | Key::Digit(_)
                | Key::Space
                | Key::Plus
                | Key::Minus
                | Key::Comma
                | Key::Period
        );
        let Modifiers { ctrl, alt, .. } = chord.modifiers;
        printable && ctrl == alt
    })
}

/// The latest table the planner was given and the loop's snapshot it was read from.
#[derive(Clone)]
struct Read {
    version: u64,
    snapshot: Snapshot,
    refs: HashMap<u32, ElementRef>,
}

struct State<'d, 'p> {
    desk: &'d mut dyn Desk,
    people: People<'p>,
    ids: Ids,
    version: u64,
    last: Option<Read>,
    /// The act the user approved through the planner, with its impact.
    approved: Option<(u32, Impact)>,
    progress: String,
    /// What was seen to change after the last action.
    seen: Option<String>,
    halt: Option<Halt>,
    timeout: Duration,
    /// The user's own instructions, which alone show whether they named a control.
    words: String,
}

impl State<'_, '_> {
    fn stopped(&self) -> bool {
        (self.people.stopped)()
    }

    /// The control `op` acts on in the latest read.
    fn element(&self, op: &Op) -> Option<&Element> {
        let read = self.last.as_ref()?;
        let reference = read.refs.get(&op.control()?)?;
        read.snapshot
            .elements
            .iter()
            .find(|element| element.reference == *reference)
    }

    /// The activity log's instruction, control and action for `op`, described by Howl
    /// as `description`, with no typed text and no field contents.
    fn log_words(&self, description: &str, op: &Op) -> (String, String, String) {
        let description = self.element(op).map_or_else(
            || description.to_owned(),
            |element| log_description(description, element, op, &self.words),
        );
        let (instruction, action) = log_words(&description, op);
        let control = self.control_name(op).unwrap_or_else(|| "-".to_owned());
        (instruction, control, action)
    }

    /// The control `op` acts on in the latest read, named for the activity log as
    /// [`activity_log::control_text`] names it against the user's own words.
    fn control_name(&self, op: &Op) -> Option<String> {
        self.element(op).map(|element| {
            let operation = loop_operation(op);
            activity_log::control_text(&element.name, element.role, operation.as_ref(), &self.words)
        })
    }

    /// Write the user's answer about `op` to the activity log.
    fn log_answer(&self, description: &str, op: &Op, answer: Answer) {
        let (instruction, control, action) = self.log_words(description, op);
        (self.people.log)(Entry::answered(
            instruction,
            control,
            action,
            answer,
            CONFIRM_TIMEOUT.as_secs(),
        ));
    }

    fn snapshot(&mut self) -> Table {
        let scope = self.desk.scope();
        let snapshot = scope.snapshot();
        let window = scope.title().unwrap_or_default();
        let window_id = scope.window_id();
        let desk = &mut *self.desk;
        let rows = self
            .ids
            .assign(&snapshot, &mut |element| desk.identity(element));
        self.version += 1;
        let refs = rows
            .iter()
            .map(|(reference, control)| (control.id, *reference))
            .collect();
        let controls = rows.into_iter().map(|(_, control)| control).collect();
        self.last = Some(Read {
            version: self.version,
            snapshot,
            refs,
        });
        Table {
            version: self.version,
            window,
            window_id,
            controls,
            focus: None,
        }
    }

    /// Show a window-level action for the outline's second; `false` when stopped.
    fn show(&mut self, text: String) -> bool {
        let text = format!("{}: {text}", self.progress);
        !self.stopped()
            && self.people.presenter.about_to_act(&Preview {
                text,
                bounds: None,
                approved: false,
            })
    }

    fn execute(&mut self, action: &Action, table: &Table) -> Execution {
        let approved = self
            .approved
            .take()
            .filter(|(act, _)| *act == action.id)
            .map(|(_, impact)| impact);
        self.seen = None;
        if self.stopped() {
            return Execution::Failed(STOPPED_BY_USER.into());
        }
        match &action.op {
            Op::Open { .. } | Op::Press { .. } => {
                let (execution, ran) = self.run_on_desk(&action.op);
                if let Some(outcome) = ran {
                    let (instruction, control, words) =
                        self.log_words(&safety::describe(action, table), &action.op);
                    (self.people.log)(Entry::window_step(
                        instruction,
                        control,
                        words,
                        outcome,
                        approved.is_some(),
                    ));
                }
                execution
            }
            _ => self.run_in_loop(action, table, approved),
        }
    }

    /// Open an app or press keys, outside the instruction loop. Also returns how the
    /// action ended once it was shown, for the activity log; `None` when it was refused
    /// before then.
    fn run_on_desk(&mut self, op: &Op) -> (Execution, Option<StepOutcome>) {
        let stopped = || {
            (
                Execution::Failed(STOPPED_BY_USER.into()),
                Some(StepOutcome::Stopped),
            )
        };
        let seen = |seen: bool| {
            StepOutcome::Completed(if seen {
                Verification::Verified
            } else {
                Verification::Unknown
            })
        };
        let failed = |problem| {
            (
                Execution::Failed(problem),
                Some(StepOutcome::ActionFailed(ActionError::Unavailable)),
            )
        };
        match op {
            Op::Open { app } => {
                if !self.show(format!("Opening \"{}\"", shell::brief(app, 28))) {
                    return stopped();
                }
                match self.desk.open(app) {
                    Ok(opened) => {
                        self.seen = opened.then(|| format!("{app} is open"));
                        (Execution::Performed, Some(seen(opened)))
                    }
                    Err(problem) => failed(problem),
                }
            }
            Op::Press {
                control: Some(_), ..
            } => (Execution::Failed(
                "Howl cannot aim a key press at one control yet; click or type into it, or press keys without a control".into(),
            ), None),
            Op::Press {
                control: None,
                keys,
            } => {
                let Ok(chord) = keys.parse::<Chord>() else {
                    return (Execution::Failed(format!("Howl cannot press {keys}")), None);
                };
                let focused = self.desk.focused_is_password();
                if secret_field::check_chord_into_focus(&chord, focused).is_err() {
                    self.halt = Some(Halt::Password);
                    return (Execution::Failed(secret_field::PASSWORD_REFUSAL.into()), None);
                }
                if !self.show(format!("Pressing {keys}")) {
                    return stopped();
                }
                match self.desk.press(&chord) {
                    Ok(changed) => {
                        self.seen = changed.then(|| format!("{keys} changed the window"));
                        (Execution::Performed, Some(seen(changed)))
                    }
                    Err(PressRefused::Password) => {
                        self.halt = Some(Halt::Password);
                        (
                            Execution::Failed(secret_field::PASSWORD_REFUSAL.into()),
                            Some(StepOutcome::Blocked),
                        )
                    }
                    Err(PressRefused::Other(problem)) => failed(problem),
                }
            }
            _ => (Execution::Failed("not a window action".into()), None),
        }
    }

    /// Run a control action through the shared instruction loop, on the very snapshot
    /// the planner's safety judged.
    fn run_in_loop(
        &mut self,
        action: &Action,
        table: &Table,
        approved: Option<Impact>,
    ) -> Execution {
        let Some(read) = self
            .last
            .clone()
            .filter(|read| read.version == table.version)
        else {
            return Execution::Failed("the screen changed before the action".into());
        };
        let Some(control) = action.op.control() else {
            return Execution::Failed("the action names no control".into());
        };
        let Some(&target) = read.refs.get(&control) else {
            return Execution::Failed(format!("control {control} is no longer on screen"));
        };
        if let Op::Select { option, .. } = &action.op {
            let named = table.control(control).map(|row| row.name.trim());
            if !named.is_some_and(|name| name.eq_ignore_ascii_case(option.trim())) {
                return Execution::Failed(format!(
                    "select acts only on the list item itself: open the list, then select the control named \"{option}\""
                ));
            }
        }
        let Some(operation) = loop_operation(&action.op) else {
            return Execution::Failed("not a control action".into());
        };
        if secret_field::check_secret_field(self.desk.is_password(target), &operation).is_err() {
            self.halt = Some(Halt::Password);
            return Execution::Failed(secret_field::PASSWORD_REFUSAL.into());
        }
        let proposal = Proposal {
            action: UiAction { target, operation },
            impact: product_impact(safety::classify(action, table)),
        };
        let description = safety::describe(action, table);
        let log_description = self.element(&action.op).map_or_else(
            || description.clone(),
            |element| log_description(&description, element, &action.op, &self.words),
        );
        let log_control = self.control_name(&action.op);
        let State {
            desk,
            people,
            progress,
            timeout,
            words,
            ..
        } = self;
        let mut operator = TaskOperator {
            people,
            progress,
            words,
            approved,
            description,
            log_description,
            model_note: action.confirm.clone(),
            halt: None,
        };
        let approved_by_you = approved.is_some();
        let mut report = InstructionLoop {
            scope: desk.scope(),
            safety: &FixedPolicy,
            verifier: &mut EventVerifier,
            operator: &mut operator,
            settings: Settings {
                route: Route::ForegroundAllowed,
                confirm_live: false,
                timeout: *timeout,
            },
        }
        .run_on(
            read.snapshot,
            Step::new(move |_: &Snapshot| Resolved::Proposal(proposal.clone())),
        );
        // A step that waited for an approval it did not get never ran: the answer's own
        // entry records it, or the stop's.
        if !matches!(report.outcome, StepOutcome::NeedsConfirmation(_)) {
            // A yes the user gave through the planner, such as to a question the model
            // added to a routine step, is the step's approval too.
            report.approved |= approved_by_you;
            // The step hook would judge the control against Howl's words, which quote
            // its name; the log names it as the answer did, from the user's.
            let presenter = &mut *operator.people.presenter;
            match &log_control {
                Some(control) => {
                    presenter.step_done_naming(&operator.log_description, &report, control);
                }
                None => presenter.step_done(&operator.log_description, &report),
            }
        }
        if let Some(halt) = operator.halt {
            self.halt = Some(halt);
        }
        self.outcome(report)
    }

    fn outcome(&mut self, report: Report) -> Execution {
        let name = report
            .target
            .as_ref()
            .map(|element| element.name.clone())
            .unwrap_or_default();
        match report.outcome {
            StepOutcome::Completed(verification) => {
                self.seen = match (&report.dialog, verification) {
                    (Some(title), _) => Some(format!("the dialog \"{title}\" opened")),
                    (None, Verification::Verified) => Some(format!("\"{name}\" responded")),
                    (None, Verification::Unknown) => None,
                };
                Execution::Performed
            }
            StepOutcome::NeedsConfirmation(_) => {
                Execution::Failed("the user declined this action".into())
            }
            StepOutcome::PasswordField => {
                self.halt = Some(Halt::Password);
                Execution::Failed(secret_field::PASSWORD_REFUSAL.into())
            }
            StepOutcome::Blocked => {
                self.halt = Some(Halt::Blocked(name));
                Execution::Failed("Howl never runs administrator actions".into())
            }
            StepOutcome::Stopped => Execution::Failed(STOPPED_BY_USER.into()),
            StepOutcome::ActionFailed(error) => {
                Execution::Failed(format!("the action on \"{name}\" failed ({error:?})"))
            }
            StepOutcome::Unmatched | StepOutcome::Ambiguous | StepOutcome::Shown => {
                Execution::Failed("the control is no longer on screen".into())
            }
        }
    }
}

/// The task's side of the instruction loop. An action the loop wants confirmed runs
/// only when the user approved it with the same impact through the planner, or says
/// yes now; every action is outlined first with the task's progress.
struct TaskOperator<'a, 'p> {
    people: &'a mut People<'p>,
    progress: &'a str,
    /// The user's own instructions, as [`State`] keeps them.
    words: &'a str,
    approved: Option<Impact>,
    description: String,
    /// `description` for the activity log, without the control's name where it may hold
    /// field contents.
    log_description: String,
    model_note: Option<String>,
    /// Why the task stops after the user did not say yes.
    halt: Option<Halt>,
}

impl Operator for TaskOperator<'_, '_> {
    fn confirm(&mut self, planned: &Planned<'_>) -> bool {
        let impact = planner_impact(planned.impact);
        if self.approved == Some(impact) {
            return true;
        }
        if (self.people.stopped)() {
            return false;
        }
        let answer = (self.people.ask)(&Question {
            description: self.description.clone(),
            reason: impact.reason(),
            model_note: self.model_note.clone(),
        });
        // Stop logs its own line where it closed the question.
        if let Some(answer) = answer.filter(|answer| *answer != Answer::Stopped) {
            (self.people.log)(Entry::answered(
                activity_log::instruction_text(&self.log_description, Some(planned.operation)),
                activity_log::control_text(
                    &planned.target.name,
                    planned.target.role,
                    Some(planned.operation),
                    self.words,
                ),
                activity_log::action_text(planned.operation),
                answer,
                CONFIRM_TIMEOUT.as_secs(),
            ));
        }
        self.halt = match answer {
            Some(Answer::Approved) => None,
            Some(Answer::TimedOut) => Some(Halt::NoAnswer(self.description.clone())),
            Some(Answer::Declined | Answer::Stopped) | None => {
                Some(Halt::Declined(self.description.clone()))
            }
        };
        answer == Some(Answer::Approved)
    }

    fn about_to_act(&mut self, planned: &Planned<'_>) -> bool {
        if (self.people.stopped)() {
            return false;
        }
        self.people.presenter.about_to_act(&Preview {
            text: format!(
                "{}: {}",
                self.progress,
                shell::preview_text(&planned.target.name, planned.operation)
            ),
            bounds: planned.bounds,
            approved: planned.approved,
        })
    }
}

/// One shared state seen through each of the planner's boundaries.
struct Bridge<'s, 'd, 'p>(&'s RefCell<State<'d, 'p>>);

impl Executor for Bridge<'_, '_, '_> {
    fn execute(&mut self, action: &Action, table: &Table) -> Execution {
        self.0.borrow_mut().execute(action, table)
    }

    fn progress(&mut self, number: usize, steps: Option<usize>, _goal: &str) {
        self.0.borrow_mut().progress = match steps {
            Some(steps) => format!("Step {number} of {steps}"),
            None => format!("Step {number}"),
        };
    }
}

impl Observer for Bridge<'_, '_, '_> {
    fn snapshot(&mut self) -> Table {
        self.0.borrow_mut().snapshot()
    }

    fn evidence(&mut self, _action: &Action, _before: &Table) -> Evidence {
        // Only the change the action should cause counts: an event from the acted
        // control, a dialog it opened, or a window it opened. Anything else on the
        // screen, such as a clock, is no proof.
        match self.0.borrow_mut().seen.take() {
            Some(seen) => Evidence::Changed(seen),
            None => Evidence::NoChange,
        }
    }
}

impl Approver for Bridge<'_, '_, '_> {
    fn approve(&mut self, request: &ApprovalRequest) -> Approval {
        let mut state = self.0.borrow_mut();
        if state.stopped() {
            return Approval::Declined;
        }
        let mut request = request.clone();
        // Ask the question the loop would ask, so it asks once; text the user did not
        // give only replaces a routine write.
        if request.impact == Impact::Unrequested
            && let Some(read) = state.last.clone()
            && let Some(&target) = request.control.and_then(|control| read.refs.get(&control))
            && let Some(impact) = typing_into(&read.snapshot, state.desk.scope(), target)
            && impact != ProductImpact::Routine
        {
            request.impact = planner_impact(impact);
        }
        let answer = (state.people.ask)(&Question::from_request(&request));
        // Stop logs its own line where it closed the question.
        if let Some(answer) = answer.filter(|answer| *answer != Answer::Stopped) {
            state.log_answer(&request.description, &request.op, answer);
        }
        match answer {
            Some(Answer::Approved) => {
                state.approved = Some((request.act, request.impact));
                Approval::Approved
            }
            Some(Answer::TimedOut) => {
                state.halt = Some(Halt::NoAnswer(request.description.clone()));
                Approval::Declined
            }
            Some(Answer::Declined | Answer::Stopped) | None => Approval::Declined,
        }
    }
}

impl Inbox for Bridge<'_, '_, '_> {
    fn poll(&mut self) -> Option<String> {
        None
    }

    fn stopped(&mut self) -> bool {
        let state = self.0.borrow();
        state.stopped() || state.halt.is_some()
    }
}

/// The task's model, sent a request only while the task is not stopped and the user
/// keeps its model switched on. Both are checked immediately before the request
/// leaves, after any sign-in renewal; otherwise nothing is sent and the task stops.
struct Gate<'m, 's, 'd, 'p> {
    model: &'m mut dyn Model,
    state: &'s RefCell<State<'d, 'p>>,
}

impl Model for Gate<'_, '_, '_, '_> {
    fn reply<'a>(
        &'a mut self,
        prompt: &Prompt,
    ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
        let state = self.state;
        self.model.reply_if(prompt, &mut || {
            let mut state = state.borrow_mut();
            if state.stopped() {
                return false;
            }
            if !(state.people.model_on)() {
                state.halt = Some(Halt::ModelOff);
                return false;
            }
            true
        })
    }
}

/// How long a model's question waits for its answer.
pub const ANSWER_WINDOW: Duration = Duration::from_secs(300);

/// A task waiting for the answer to the model's question. Only the next request to
/// the same window, sent as the answer while the question is still open, continues
/// it; any other request drops it.
#[derive(Default)]
pub struct Asked {
    waiting: Option<(isize, Instant, PlanTask)>,
}

impl Asked {
    pub fn keep(&mut self, window: isize, task: PlanTask, now: Instant) {
        self.waiting = Some((window, now, task));
    }

    pub fn take(&mut self, window: isize, answer: bool, now: Instant) -> Option<PlanTask> {
        let (asked_in, at, task) = self.waiting.take()?;
        (answer && asked_in == window && now.saturating_duration_since(at) < ANSWER_WINDOW)
            .then_some(task)
    }
}

/// How a task ended, for the tray to show.
#[derive(Debug)]
pub struct Ended {
    pub result: StepResult,
    /// The model asked the user something; the answer continues this task.
    pub asked: bool,
    /// Why a task stopped on its own, in full for the activity log, as the pill may cut
    /// it short. It never holds text Howl typed.
    pub note: Option<String>,
}

/// A task and the control ids its model has seen. The ids stay with the task, so
/// steps queued before a question still reach the same controls after the answer.
pub struct PlanTask {
    task: Task,
    ids: Ids,
}

impl PlanTask {
    #[cfg(test)]
    pub fn queue(&self) -> &howlpc::planner::StepQueue {
        self.task.queue()
    }

    /// The user's answer or a new instruction for the same task.
    pub fn instruct(&mut self, text: &str) {
        self.task.instruct(text);
    }
}

/// A fresh task for `instruction` with the planner's default limits.
pub fn task(instruction: &str) -> PlanTask {
    PlanTask {
        task: Task::new(instruction, Limits::default()),
        ids: Ids::default(),
    }
}

/// Whether the planner takes over after the fixed grammar ran `text`: only when the
/// grammar found nothing to do, nothing ran, no reply was pending and the user did not
/// stop. A guide question ("where is X") never goes to the planner, even when the
/// guide found nothing: guide mode reads the window and never acts on it.
pub fn takes_over(
    text: &str,
    grammar: &StepResult,
    pending: Option<&shell::PendingClarification>,
    stopped: bool,
) -> bool {
    grammar.outcome == StepOutcome::Unmatched
        && !grammar.executed_any
        && pending.is_none()
        && !stopped
        && guide::parse(text).is_none()
}

/// Who runs a new instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handler {
    /// The fixed grammar runs it.
    Grammar,
    /// The planner gets the whole sentence before anything acts.
    Planner,
    /// A chain on a window whose tree could not be read: nothing can tell whether the
    /// grammar finishes it, so nothing runs.
    Unread,
}

/// Who runs a new instruction, decided before anything acts. The planner gets it when
/// it chains clauses the grammar cannot all carry out on this window (see
/// [`shell::grammar_falls_short`]): running the clauses it can and stopping at the first
/// it cannot would leave the task half done. An answer to a question, a pending
/// clarification, a guide question and a single clause stay with the grammar. A tree
/// that cannot be read yet, or reads partly and falls short, is read again after `wait`,
/// up to [`ROUTE_READS`] reads, so the decision rests on a readable tree such as a
/// browser's lazily built one. A chain whose tree never became readable is
/// [`Handler::Unread`], never the grammar's.
pub fn route(
    scope: &mut dyn Scope,
    text: &str,
    pending: Option<&shell::PendingClarification>,
    wait: &mut dyn FnMut(),
) -> Handler {
    if pending.is_some() || guide::parse(text).is_some() {
        return Handler::Grammar;
    }
    for read in 1..=ROUTE_READS {
        let last = read == ROUTE_READS;
        match shell::grammar_falls_short(scope, text) {
            (_, false) => return Handler::Grammar,
            (TreeQuality::Usable, true) => return Handler::Planner,
            (TreeQuality::Partial, true) if last => return Handler::Planner,
            (TreeQuality::Unavailable, true) if last => return Handler::Unread,
            _ => wait(),
        }
    }
    Handler::Unread
}

/// Who runs a new instruction in a window that could not be reached, so nothing could be
/// read: as on a tree that never became readable, a chain is [`Handler::Unread`] and a
/// single clause the grammar's.
pub fn route_unreached(text: &str, pending: Option<&shell::PendingClarification>) -> Handler {
    if pending.is_none() && guide::parse(text).is_none() && shell::is_chain(text) {
        Handler::Unread
    } else {
        Handler::Grammar
    }
}

/// Reads of a window that [`route`] makes, at most, before it decides.
pub const ROUTE_READS: usize = 3;

/// What the tray reports for [`Handler::Unread`]: nothing ran.
pub fn unread_window() -> StepResult {
    StepResult {
        outcome: StepOutcome::Blocked,
        message: "Howl could not read this window yet, so it did nothing. Try again.".into(),
        clarification: None,
        confirmation: None,
        executed_any: false,
        bounds: None,
        dialog: None,
    }
}

/// Run a new instruction in the grammar. When it finds nothing to do and nothing ran,
/// the window's tree may not have been ready, as a browser builds its tree lazily on
/// the first query: after `wait`, the instruction is routed again on the tree as it is
/// now and runs once more only if it is still the grammar's. Otherwise it returns the
/// first miss for the planner to take over, or [`unread_window`].
pub fn run_in_grammar(
    scope: &mut dyn Scope,
    presenter: &mut dyn Presenter,
    command: &str,
    spoken: bool,
    pending: Option<&shell::PendingClarification>,
    timeout: Duration,
    wait: &mut dyn FnMut(),
) -> StepResult {
    let mut run = |scope: &mut dyn Scope| {
        shell::execute_command_in_window(
            scope, presenter, command, spoken, pending, None, None, timeout,
        )
    };
    let result = run(scope);
    if result.outcome != StepOutcome::Unmatched || result.executed_any {
        return result;
    }
    wait();
    match route(scope, command, pending, wait) {
        Handler::Grammar => run(scope),
        Handler::Planner => result,
        Handler::Unread => unread_window(),
    }
}

/// Run `planned` until it is done or needs the user.
pub fn run(
    planned: &mut PlanTask,
    model: &mut dyn Model,
    desk: &mut dyn Desk,
    people: People<'_>,
    clock: &dyn Clock,
    timeout: Duration,
) -> Ended {
    let state = RefCell::new(State {
        desk,
        people,
        ids: std::mem::take(&mut planned.ids),
        version: 0,
        last: None,
        approved: None,
        progress: "Step 1".into(),
        seen: None,
        halt: None,
        timeout,
        words: planned.task.instructions().join("\n"),
    });
    let task = &mut planned.task;
    let outcome = task.run(&mut Boundaries {
        model: &mut Gate {
            model,
            state: &state,
        },
        executor: &mut Bridge(&state),
        observer: &mut Bridge(&state),
        approver: &mut Bridge(&state),
        inbox: &mut Bridge(&state),
        clock,
    });
    let state = state.into_inner();
    let stopped = (state.people.stopped)();
    planned.ids = state.ids;
    let last = state.last;
    let words = state.words;
    let target_of = |op: &Op| {
        let read = last.as_ref()?;
        let reference = read.refs.get(&op.control()?)?;
        read.snapshot
            .elements
            .iter()
            .find(|element| element.reference == *reference)
            .map(|element| log_target(element, op, &words))
    };
    ended(&planned.task, outcome, state.halt, stopped, &target_of)
}

/// What the activity log keeps of why a task stopped on its own. It is written by Howl
/// alone: model output and the text of a typing action may hold text Howl typed, so
/// neither appears. An action is named by its kind, step and control, which is named as
/// [`log_target`] names it.
fn stop_note(
    task: &Task,
    outcome: &Outcome,
    halt: Option<&Halt>,
    stopped: bool,
    target_of: &dyn Fn(&Op) -> Option<String>,
) -> Option<String> {
    let action = |act: Option<howlpc::planner::ActId>| {
        let action = &task.queue().act(act?)?.action;
        let target = target_of(&action.op)
            .map(|target| format!(" on {target}"))
            .unwrap_or_default();
        Some(format!(
            "{}{target} in step {}",
            action.op.verb(),
            action.step
        ))
    };
    // The act being played when the task halted: the latest that ran or was refused.
    let latest = || {
        task.queue()
            .acts()
            .iter()
            .rev()
            .find(|act| !matches!(act.state, ActState::Queued | ActState::Dropped))
            .map(|act| act.action.id)
    };
    let declined = |act| match action(act) {
        Some(words) => format!("You declined to {words}."),
        None => "You declined an action.".to_owned(),
    };
    Some(match (outcome, halt) {
        (_, Some(Halt::Blocked(name))) => format!(
            "Howl never runs administrator actions (\"{}\").",
            shell::brief(name, 60)
        ),
        (_, Some(Halt::Password)) => secret_field::PASSWORD_REFUSAL.to_owned(),
        // Stop closes an open step question as a no; the user stopped, not declined.
        _ if stopped => return None,
        (_, Some(Halt::Declined(_))) => declined(latest()),
        (_, Some(Halt::NoAnswer(_))) => format!(
            "No answer in {} s, so Howl did not {}.",
            CONFIRM_TIMEOUT.as_secs(),
            action(latest()).unwrap_or_else(|| "run the action".to_owned())
        ),
        (Outcome::Declined(request), None) => declined(Some(request.act)),
        (Outcome::Stuck(Stuck::InvalidReplies(problem)), None) => format!(
            "The model's reply could not be used twice in a row: {}.",
            reply_problem(problem)
        ),
        (Outcome::Stuck(Stuck::Model(_)), None) => "The model stopped with an error.".to_owned(),
        (Outcome::Stuck(Stuck::Repeated { act, .. }), None) => match action(Some(*act)) {
            Some(words) => format!("The same action keeps changing nothing: {words}."),
            None => "The same action keeps changing nothing.".to_owned(),
        },
        (Outcome::Stuck(stuck), None) => stuck.to_string(),
        _ => return None,
    })
}

/// The planner's reason for rejecting a reply when it is one of its own fixed
/// sentences that differ only in numbers, such as a control id; otherwise only its
/// category, since other reasons can quote the model's text.
fn reply_problem(problem: &str) -> &str {
    const FIXED: &[&str] = &[
        "control N is not in the controls table",
        "step N is not in the plan",
        "step N is not in the plan; write its step line first",
        "step N is done and cannot change",
        "step N is cancelled; write its step line again to reuse it",
        "step N did not finish; write its step line again to retry it",
        "act N is used already; the next act id is N",
        "it is longer than N bytes",
        "the reply is empty; write at least one line",
        "it is not one JSON object",
    ];
    let mut shape = String::new();
    for c in problem.chars() {
        if !c.is_ascii_digit() {
            shape.push(c);
        } else if !shape.ends_with('N') {
            shape.push('N');
        }
    }
    if FIXED.contains(&shape.as_str()) {
        problem
    } else {
        "a line did not fit the reply format"
    }
}

fn ended(
    task: &Task,
    outcome: Outcome,
    halt: Option<Halt>,
    stopped: bool,
    target_of: &dyn Fn(&Op) -> Option<String>,
) -> Ended {
    let queue = task.queue();
    let done = queue
        .steps()
        .iter()
        .filter(|step| step.state == StepState::Done)
        .count();
    let executed_any = queue
        .acts()
        .iter()
        .any(|act| matches!(act.state, ActState::Verified(_) | ActState::Unverified));
    let progress = match done {
        1 => "1 step done.".to_owned(),
        done => format!("{done} steps done."),
    };
    let note = stop_note(task, &outcome, halt.as_ref(), stopped, target_of)
        .map(|reason| format!("planner stopped: {reason} {progress}"));
    let stop = |message: String| (StepOutcome::Stopped, message, false);
    let (outcome, message, asked) = match (outcome, halt) {
        (_, Some(Halt::Blocked(name))) => (
            StepOutcome::Blocked,
            format!(
                "Stopped: Howl never runs administrator actions (\"{}\"). {progress}",
                shell::brief(&name, 32)
            ),
            false,
        ),
        (_, Some(Halt::Password)) => (
            StepOutcome::Blocked,
            format!("{} {progress}", secret_field::PASSWORD_REFUSAL),
            false,
        ),
        (_, Some(Halt::ModelOff)) => stop(format!("{MODEL_OFF} {progress}")),
        // Stop closes an open step question as a no; the user stopped, not declined.
        _ if stopped => stop(format!("Stopped. {progress}")),
        (_, Some(Halt::NoAnswer(description))) => stop(format!(
            "Stopped: no answer in {} s, so Howl did not {}. {progress}",
            CONFIRM_TIMEOUT.as_secs(),
            shell::brief(&lowercase_first(&description), SUMMARY_LIMIT)
        )),
        (_, Some(Halt::Declined(description)))
        | (Outcome::Declined(ApprovalRequest { description, .. }), None) => stop(format!(
            "Stopped: you declined to {}. {progress}",
            shell::brief(&lowercase_first(&description), SUMMARY_LIMIT)
        )),
        (Outcome::Stopped, None) => stop(format!("Stopped. {progress}")),
        (Outcome::Done(summary), None) => (
            StepOutcome::Completed(Verification::Verified),
            format!("Done: {}", shell::brief(summary.trim(), SUMMARY_LIMIT)),
            false,
        ),
        (Outcome::Asked(question), None) => (
            StepOutcome::Ambiguous,
            format!(
                "{} Type your answer to continue.",
                shell::brief(question.trim(), SUMMARY_LIMIT)
            ),
            true,
        ),
        (Outcome::Stuck(Stuck::Model(error)), None) if !executed_any => (
            StepOutcome::Unmatched,
            format!("{} Nothing was run.", sentence(&error)),
            false,
        ),
        (Outcome::Stuck(Stuck::Model(error)), None) => {
            stop(format!("{} {progress}", sentence(&error)))
        }
        (Outcome::Stuck(stuck), None) => stop(format!("Stopped: {stuck} {progress}")),
    };
    Ended {
        result: StepResult {
            outcome,
            message,
            clarification: None,
            confirmation: None,
            executed_any,
            bounds: None,
            dialog: None,
        },
        asked,
        note,
    }
}

fn lowercase_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use howlpc::{
        actions::contract::{ActionError, Receipt},
        brain::models::SettingsFile,
        planner::{
            SystemClock,
            fakes::{ScriptedModel, trace},
        },
        uia::contract::{ChangeKind, Element, UiEvent, UiEvents, UiReader},
    };
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    type Log = Rc<RefCell<Vec<String>>>;

    /// A window that changes what it is told to and reports each change as an event.
    /// Its element references are positions in the latest read, as UI Automation's are;
    /// each control also has an identity that stays with it.
    struct Window {
        title: String,
        /// Identity, role and name of each control, in tree order.
        controls: Vec<(i32, Role, String)>,
        version: u64,
        pending: Vec<UiEvent>,
        log: Log,
        /// Report no event for any action.
        silent: bool,
        /// A label that changes at every read, like a clock.
        clock: Option<u32>,
        /// Remove the first control after the first action.
        remove_first_after_action: bool,
        /// Clicking the named control shows these, as opening a menu does.
        menu: Option<(&'static str, &'static [(Role, &'static str)])>,
        /// The first reads show no controls at this quality, as a browser's lazily built
        /// tree does.
        cold: Vec<TreeQuality>,
        /// Text a control already holds, by identity; every other control is empty.
        texts: Vec<(i32, String)>,
        /// Whether the focused control is a password field; unreadable when unset.
        focus: Option<Rc<Cell<bool>>>,
    }

    impl Window {
        fn new(title: &str, controls: &[(Role, &'static str)], log: &Log) -> Self {
            let base = title.len() as i32 * 100;
            Self {
                title: title.into(),
                controls: controls
                    .iter()
                    .enumerate()
                    .map(|(index, (role, name))| (base + index as i32, *role, (*name).into()))
                    .collect(),
                version: 0,
                pending: Vec::new(),
                log: log.clone(),
                silent: false,
                clock: None,
                remove_first_after_action: false,
                menu: None,
                cold: Vec::new(),
                texts: Vec::new(),
                focus: None,
            }
        }

        fn at(&self, reference: ElementRef) -> Option<&(i32, Role, String)> {
            if reference.snapshot != self.version {
                return None;
            }
            self.controls.get(reference.id as usize - 1)
        }
    }

    impl UiReader for Window {
        fn snapshot(&mut self) -> Snapshot {
            self.version += 1;
            if !self.cold.is_empty() {
                return Snapshot {
                    version: self.version,
                    quality: self.cold.remove(0),
                    elements: Vec::new(),
                };
            }
            if let Some(tick) = &mut self.clock {
                *tick += 1;
                let label = format!("12:{tick:02}");
                match self.controls.iter_mut().find(|(id, ..)| *id == -1) {
                    Some(control) => control.2 = label,
                    None => self.controls.push((-1, Role::Other, label)),
                }
            }
            Snapshot {
                version: self.version,
                quality: TreeQuality::Usable,
                elements: self
                    .controls
                    .iter()
                    .enumerate()
                    .map(|(index, (_, role, name))| Element {
                        reference: ElementRef {
                            snapshot: self.version,
                            id: index as u64 + 1,
                        },
                        role: *role,
                        name: name.clone(),
                    })
                    .collect(),
            }
        }

        fn value(&mut self, element: ElementRef) -> Option<String> {
            let (id, ..) = self.at(element)?;
            Some(
                self.texts
                    .iter()
                    .find(|(holder, _)| holder == id)
                    .map(|(_, text)| text.clone())
                    .unwrap_or_default(),
            )
        }

        fn focus_is_password(&mut self) -> Option<bool> {
            self.focus.as_ref().map(|focus| focus.get())
        }
    }

    impl UiEvents for Window {
        fn discard_pending(&mut self) {
            self.pending.clear();
        }

        fn next_event(&mut self, _timeout: Duration) -> Option<UiEvent> {
            self.pending.pop()
        }
    }

    impl Scope for Window {
        fn execute(&mut self, action: &UiAction, _route: Route) -> Result<Receipt, ActionError> {
            let (_, _, name) = self
                .at(action.target)
                .ok_or(ActionError::StaleTarget)?
                .clone();
            let (verb, kind) = match &action.operation {
                Operation::Invoke => ("click".to_owned(), ChangeKind::Invoked),
                Operation::SetValue(text) => {
                    (format!("type {text:?} into"), ChangeKind::ValueChanged)
                }
                other => (format!("{other:?}"), ChangeKind::StateChanged),
            };
            self.log.borrow_mut().push(format!("{verb} {name}"));
            if std::mem::take(&mut self.remove_first_after_action) {
                self.controls.remove(0);
            }
            if action.operation == Operation::Invoke
                && let Some((opener, items)) = self.menu.filter(|(opener, _)| *opener == name)
            {
                let base = 9000 + self.controls.len() as i32;
                self.controls.extend(
                    items
                        .iter()
                        .enumerate()
                        .map(|(index, (role, item))| (base + index as i32, *role, (*item).into())),
                );
                self.menu = None;
                let _ = opener;
            }
            let expected = UiEvent {
                source: action.target,
                kind,
            };
            if !self.silent {
                self.pending.push(expected);
            }
            Ok(Receipt { expected })
        }

        fn title(&mut self) -> Option<String> {
            Some(self.title.clone())
        }
    }

    struct FakeDesk {
        windows: Vec<Window>,
        current: usize,
        log: Log,
        /// Shared, so a test can move the focus while an action is outlined.
        focused_password: Rc<Cell<bool>>,
    }

    impl FakeDesk {
        fn window(&self) -> &Window {
            &self.windows[self.current]
        }
    }

    impl Desk for FakeDesk {
        fn scope(&mut self) -> &mut dyn Scope {
            &mut self.windows[self.current]
        }

        fn open(&mut self, app: &str) -> Result<bool, String> {
            self.log.borrow_mut().push(format!("open {app}"));
            let index = self
                .windows
                .iter()
                .position(|window| window.title.contains(app))
                .ok_or_else(|| format!("{app} is not installed"))?;
            self.current = index;
            Ok(true)
        }

        fn press(&mut self, chord: &Chord) -> Result<bool, PressRefused> {
            press_check(chord, true, Some(self.focused_password.get()))?;
            self.log.borrow_mut().push(format!("press {chord}"));
            Ok(false)
        }

        fn identity(&mut self, element: ElementRef) -> Option<Vec<i32>> {
            self.window().at(element).map(|(id, ..)| vec![*id])
        }

        fn is_password(&mut self, element: ElementRef) -> Option<bool> {
            self.window()
                .at(element)
                .map(|(_, _, name)| name.contains("Password"))
        }

        fn focused_is_password(&mut self) -> Option<bool> {
            Some(self.focused_password.get())
        }
    }

    const FORM: &[(Role, &str)] = &[
        (Role::Edit, "Name"),
        (Role::Edit, "Email"),
        (Role::Button, "Send message"),
        (Role::Button, "Clear"),
    ];

    struct Rig {
        log: Log,
        desk: FakeDesk,
        previews: Vec<String>,
        questions: Vec<Question>,
        /// The activity-log entries the task wrote, through the step hook or its own log.
        logged: RefCell<Vec<Entry>>,
        /// The focus moves to a password field while an action is outlined.
        focus_moves_to_password: bool,
        /// Whether the task's model is still switched on, asked before each request.
        model_on: Box<dyn Fn() -> bool>,
        /// The user pressed Stop.
        stop: Rc<Cell<bool>>,
        /// The user presses Stop while a step question is open.
        stop_while_asked: bool,
    }

    impl Rig {
        fn new() -> Self {
            let log = Log::default();
            let desk = FakeDesk {
                windows: vec![
                    Window::new("Contact us - Example Shop", FORM, &log),
                    Window::new(
                        "Untitled - Notepad",
                        &[(Role::Document, "Text editor")],
                        &log,
                    ),
                ],
                current: 0,
                log: log.clone(),
                focused_password: Rc::default(),
            };
            Self {
                log,
                desk,
                previews: Vec::new(),
                questions: Vec::new(),
                logged: RefCell::default(),
                focus_moves_to_password: false,
                model_on: Box::new(|| true),
                stop: Rc::default(),
                stop_while_asked: false,
            }
        }

        /// Run `task`, answering every question with `answer` and stopping once
        /// `stop_after` actions have been shown.
        fn run(
            &mut self,
            task: &mut PlanTask,
            model: &mut dyn Model,
            answer: bool,
            stop_after: usize,
        ) -> Ended {
            let answer = if answer {
                Answer::Approved
            } else {
                Answer::Declined
            };
            self.run_answering(task, model, answer, stop_after)
        }

        fn run_answering(
            &mut self,
            task: &mut PlanTask,
            model: &mut dyn Model,
            answer: Answer,
            stop_after: usize,
        ) -> Ended {
            let shown = Cell::new(0);
            let stop = self.stop.clone();
            let stopped_while_asked = Cell::new(false);
            let stopped = || shown.get() >= stop_after || stop.get() || stopped_while_asked.get();
            let mut presenter = Recorder {
                previews: &mut self.previews,
                logged: &self.logged,
                shown: &shown,
                stop_after,
                focus: self
                    .focus_moves_to_password
                    .then(|| self.desk.focused_password.clone()),
            };
            let questions = &mut self.questions;
            let stop_while_asked = self.stop_while_asked;
            let mut ask = |question: &Question| {
                questions.push(question.clone());
                stopped_while_asked.set(stop_while_asked);
                Some(answer)
            };
            let logged = &self.logged;
            run(
                task,
                model,
                &mut self.desk,
                People {
                    presenter: &mut presenter,
                    ask: &mut ask,
                    log: &|entry| logged.borrow_mut().push(entry),
                    stopped: &stopped,
                    model_on: &*self.model_on,
                },
                &SystemClock::default(),
                Duration::from_millis(50),
            )
        }

        fn actions(&self) -> Vec<String> {
            self.log.borrow().clone()
        }

        /// The activity-log lines the task wrote, as they would appear in the file.
        fn log_lines(&self) -> Vec<String> {
            self.logged.borrow().iter().map(Entry::line).collect()
        }
    }

    /// Records each outline; the user presses the stop key during outline number
    /// `stop_after`, as the live presenter would report it.
    struct Recorder<'a> {
        previews: &'a mut Vec<String>,
        logged: &'a RefCell<Vec<Entry>>,
        shown: &'a Cell<usize>,
        stop_after: usize,
        focus: Option<Rc<Cell<bool>>>,
    }

    impl Presenter for Recorder<'_> {
        fn stopped(&self) -> bool {
            false
        }

        fn paused(&self) -> bool {
            false
        }

        fn about_to_act(&mut self, preview: &Preview) -> bool {
            if let Some(focus) = &self.focus {
                focus.set(true);
            }
            self.previews.push(preview.text.clone());
            self.shown.set(self.shown.get() + 1);
            self.shown.get() < self.stop_after
        }

        fn step_done(&mut self, clause: &str, report: &Report) {
            self.logged.borrow_mut().push(Entry::step(clause, report));
        }

        fn step_done_naming(&mut self, clause: &str, report: &Report, control: &str) {
            self.logged.borrow_mut().push(Entry {
                control: control.to_owned(),
                ..Entry::step(clause, report)
            });
        }
    }

    fn model(replies: &[&[&str]]) -> ScriptedModel {
        replies
            .iter()
            .fold(ScriptedModel::new(&trace()), |model, lines| {
                model.lines(lines)
            })
    }

    const NOTEPAD: &[(Role, &str)] = &[
        (Role::Edit, "Text Editor"),
        (Role::Other, "File"),
        (Role::Other, "Edit"),
        (Role::Other, "Format"),
        (Role::Other, "View"),
        (Role::Other, "Help"),
    ];

    /// The tray's path for a new instruction: the planner gets the whole sentence when
    /// the grammar cannot carry every clause, and the grammar runs it otherwise.
    fn tray_instruction(rig: &mut Rig, text: &str, model: &mut dyn Model) -> StepResult {
        match route(rig.desk.scope(), text, None, &mut || {}) {
            Handler::Planner => return rig.run(&mut task(text), model, true, usize::MAX).result,
            Handler::Unread => return unread_window(),
            Handler::Grammar => {}
        }
        let shown = Cell::new(0);
        let mut presenter = Recorder {
            previews: &mut rig.previews,
            logged: &rig.logged,
            shown: &shown,
            stop_after: usize::MAX,
            focus: None,
        };
        run_in_grammar(
            rig.desk.scope(),
            &mut presenter,
            text,
            false,
            None,
            Duration::from_millis(50),
            &mut || {},
        )
    }

    fn notepad_rig() -> Rig {
        let mut rig = Rig::new();
        let mut window = Window::new("Untitled - Notepad", NOTEPAD, &rig.log);
        window.menu = Some((
            "Format",
            &[(Role::Other, "Word Wrap"), (Role::Other, "Font...")],
        ));
        rig.desk.windows[1] = window;
        rig.desk.current = 1;
        rig
    }

    #[test]
    fn a_chain_the_grammar_cannot_finish_goes_to_the_planner_before_anything_types() {
        let mut rig = notepad_rig();
        let text = "type Hello from Howl, then click Word Wrap";
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The note says Hello from Howl"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Hello from Howl"}"#,
                r#"{"step":2,"goal":"The Format menu is open"}"#,
                r#"{"act":2,"step":2,"do":"click","control":4}"#,
            ],
            &[
                r#"{"step":3,"goal":"Word Wrap is on"}"#,
                r#"{"act":3,"step":3,"do":"click","control":7}"#,
                r#"{"done":"Typed the text and turned on Word Wrap."}"#,
            ],
        ]);
        let result = tray_instruction(&mut rig, text, &mut model);

        assert_eq!(model.prompts.len(), 2, "the planner wrote the plan");
        assert!(model.prompts[0].user.contains(text));
        assert_eq!(
            rig.actions(),
            [
                "type \"Hello from Howl\" into Text Editor",
                "click Format",
                "click Word Wrap",
            ]
        );
        assert!(model.prompts[1].user.contains("7|other|Word Wrap\n"));
        assert!(
            rig.questions.is_empty(),
            "opening the Format menu and turning on Word Wrap ask nothing"
        );
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(
            result.message,
            "Done: Typed the text and turned on Word Wrap."
        );
    }

    #[test]
    fn the_route_waits_for_a_readable_tree_before_anything_acts() {
        let text = "type Hello from Howl, then click Word Wrap";
        for cold in [
            vec![TreeQuality::Unavailable],
            vec![TreeQuality::Unavailable, TreeQuality::Unavailable],
            vec![TreeQuality::Partial],
        ] {
            let mut rig = notepad_rig();
            rig.desk.windows[1].cold = cold.clone();
            let mut waits = 0;
            let routed = route(rig.desk.scope(), text, None, &mut || waits += 1);
            assert_eq!(routed, Handler::Planner, "{cold:?}");
            assert_eq!(waits, cold.len(), "{cold:?}");
            assert!(rig.actions().is_empty(), "{cold:?}");
        }
        for cold in [vec![TreeQuality::Unavailable], vec![TreeQuality::Partial]] {
            let mut rig = notepad_rig();
            rig.desk.windows[1].cold = cold.clone();
            let routed = route(
                rig.desk.scope(),
                "type Hello from Howl into Text Editor, then click View",
                None,
                &mut || {},
            );
            assert_eq!(routed, Handler::Grammar, "{cold:?}");
        }
    }

    #[test]
    fn a_chain_on_a_tree_unread_through_every_route_read_runs_nothing() {
        for text in [
            "type Hello from Howl, then click Word Wrap",
            "type Hello from Howl into Text Editor, then click View",
        ] {
            let mut rig = notepad_rig();
            rig.desk.windows[1].cold = vec![TreeQuality::Unavailable; ROUTE_READS];
            let mut model = model(&[]);
            let result = tray_instruction(&mut rig, text, &mut model);
            assert_eq!(result.outcome, StepOutcome::Blocked, "{text}");
            assert!(!result.executed_any, "{text}");
            assert!(rig.actions().is_empty(), "{text}");
            assert!(model.prompts.is_empty(), "{text}");
            assert!(
                rig.desk.windows[1].cold.is_empty(),
                "the next read is readable"
            );
        }
        let mut rig = notepad_rig();
        rig.desk.windows[1].cold = vec![TreeQuality::Unavailable; ROUTE_READS];
        let result = tray_instruction(&mut rig, "click View", &mut model(&[]));
        assert_eq!(
            rig.actions(),
            ["click View"],
            "a single clause is the grammar's"
        );
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
    }

    #[test]
    fn a_chain_in_a_window_that_could_not_be_reached_runs_nothing() {
        let text = "type Hello from Howl, then click Word Wrap";
        assert_eq!(route_unreached(text, None), Handler::Unread);
        let mut rig = notepad_rig();
        let mut model = model(&[]);
        let result = match route_unreached(text, None) {
            Handler::Unread => unread_window(),
            _ => tray_instruction(&mut rig, text, &mut model),
        };
        assert_eq!(result.outcome, StepOutcome::Blocked);
        assert!(
            rig.actions().is_empty(),
            "the next attach would have run clause 1"
        );
        assert!(model.prompts.is_empty());
        assert_eq!(route_unreached("click View", None), Handler::Grammar);
        let result = tray_instruction(&mut rig, "click View", &mut model);
        assert_eq!(rig.actions(), ["click View"]);
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
    }

    #[test]
    fn the_lazy_retry_routes_again_before_it_runs_anything() {
        let retry = |text: &str, unread: usize| {
            let mut rig = notepad_rig();
            rig.desk.windows[1].cold = vec![TreeQuality::Unavailable; unread];
            let shown = Cell::new(0);
            let mut presenter = Recorder {
                previews: &mut rig.previews,
                logged: &rig.logged,
                shown: &shown,
                stop_after: usize::MAX,
                focus: None,
            };
            let result = run_in_grammar(
                rig.desk.scope(),
                &mut presenter,
                text,
                false,
                None,
                Duration::from_millis(50),
                &mut || {},
            );
            (result, rig.actions())
        };
        let short = "type Hello from Howl, then click Word Wrap";
        let (result, actions) = retry(short, 1);
        assert!(actions.is_empty());
        assert!(takes_over(short, &result, None, false), "{result:?}");
        let (result, actions) = retry(short, 1 + ROUTE_READS);
        assert!(actions.is_empty());
        assert_eq!(result.outcome, StepOutcome::Blocked);
        let (result, actions) = retry("type Hello from Howl into Text Editor, then click View", 1);
        assert_eq!(
            actions,
            ["type \"Hello from Howl\" into Text Editor", "click View"]
        );
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
    }

    #[test]
    fn a_chain_the_grammar_can_finish_runs_without_a_model() {
        let mut rig = notepad_rig();
        assert_eq!(
            route(
                rig.desk.scope(),
                "type Hello from Howl, then open the Format menu and choose Font",
                None,
                &mut || {}
            ),
            Handler::Grammar
        );
        let mut model = model(&[]);
        let result = tray_instruction(
            &mut rig,
            "type Hello from Howl into Text Editor, then click View",
            &mut model,
        );
        assert!(model.prompts.is_empty());
        assert_eq!(
            rig.actions(),
            ["type \"Hello from Howl\" into Text Editor", "click View"]
        );
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
    }

    #[test]
    fn a_form_fill_from_one_sentence_runs_step_by_step_with_progress() {
        let mut rig = Rig::new();
        let mut model = model(&[&[
            r#"{"step":1,"goal":"Name is Asha Rao"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha Rao"}"#,
            r#"{"step":2,"goal":"Email is asha@example.com"}"#,
            r#"{"act":2,"step":2,"do":"type","control":2,"text":"asha@example.com"}"#,
            r#"{"done":"Filled in your name and email."}"#,
        ]]);
        let mut task = task("fill this form with my name Asha Rao and email asha@example.com");
        let ended = rig.run(&mut task, &mut model, false, usize::MAX);

        assert_eq!(
            rig.actions(),
            [
                "type \"Asha Rao\" into Name",
                "type \"asha@example.com\" into Email"
            ]
        );
        assert_eq!(
            rig.previews,
            [
                "Step 1: Typing \"Asha Rao\" into \"Name\"",
                "Step 2: Typing \"asha@example.com\" into \"Email\""
            ]
        );
        assert!(rig.questions.is_empty(), "routine steps run without asking");
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(ended.result.message, "Done: Filled in your name and email.");
        assert!(model.prompts[0].user.contains("1|edit|Name\n"));
    }

    #[test]
    fn a_risky_step_asks_although_the_model_did_not_and_a_no_runs_nothing_more() {
        let replies: &[&[&str]] = &[&[
            r#"{"step":1,"goal":"Name is Asha"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            r#"{"step":2,"goal":"The message is sent"}"#,
            r#"{"act":2,"step":2,"do":"click","control":3}"#,
            r#"{"done":"Sent."}"#,
        ]];
        let mut rig = Rig::new();
        let ended = rig.run(
            &mut task("type Asha and send it"),
            &mut model(replies),
            false,
            usize::MAX,
        );
        assert_eq!(rig.actions(), ["type \"Asha\" into Name"]);
        assert_eq!(rig.questions.len(), 1);
        assert_eq!(rig.questions[0].reason, Impact::Send.reason());
        assert!(rig.questions[0].description.contains("Send message"));
        assert_eq!(ended.result.outcome, StepOutcome::Stopped);
        assert!(
            ended
                .result
                .message
                .starts_with("Stopped: you declined to click \"Send message\""),
            "{}",
            ended.result.message
        );

        let mut rig = Rig::new();
        let ended = rig.run(
            &mut task("type Asha and send it"),
            &mut model(replies),
            true,
            usize::MAX,
        );
        assert_eq!(
            rig.actions(),
            ["type \"Asha\" into Name", "click Send message"]
        );
        assert_eq!(
            rig.questions.len(),
            1,
            "one yes covers the exact action once"
        );
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
    }

    #[test]
    fn stop_while_a_step_question_is_open_counts_its_ok_as_no() {
        let replies: &[&[&str]] = &[&[
            r#"{"step":1,"goal":"The message is sent"}"#,
            r#"{"act":1,"step":1,"do":"click","control":3}"#,
            r#"{"done":"Sent."}"#,
        ]];
        // Stop closes the box as a no; an OK that still arrives is no as well.
        for answer in [false, true] {
            let mut rig = Rig::new();
            rig.stop_while_asked = true;
            let ended = rig.run(
                &mut task("send it"),
                &mut model(replies),
                answer,
                usize::MAX,
            );
            assert_eq!(rig.questions.len(), 1);
            assert!(rig.actions().is_empty(), "the step never runs after Stop");
            assert_eq!(ended.result.outcome, StepOutcome::Stopped);
            assert_eq!(ended.result.message, "Stopped. 0 steps done.");
            assert_eq!(ended.note, None, "the log keeps no \"you declined\" note");
        }
    }

    #[test]
    fn a_model_can_add_a_question_to_a_routine_step_but_not_remove_one() {
        let mut rig = Rig::new();
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The form is cleared"}"#,
            r#"{"act":1,"step":1,"do":"click","control":4,"confirm":"Clear the form?"}"#,
            r#"{"done":"Cleared."}"#,
        ]]);
        let ended = rig.run(&mut task("clear the form"), &mut model, false, usize::MAX);
        assert_eq!(rig.questions.len(), 1);
        assert_eq!(
            rig.questions[0].model_note.as_deref(),
            Some("Clear the form?")
        );
        assert!(rig.actions().is_empty());
        assert_eq!(ended.result.outcome, StepOutcome::Stopped);
    }

    #[test]
    fn a_stop_during_a_step_cancels_the_whole_task() {
        let mut rig = Rig::new();
        let mut model = model(&[&[
            r#"{"step":1,"goal":"Name is Asha"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            r#"{"step":2,"goal":"Email is set"}"#,
            r#"{"act":2,"step":2,"do":"type","control":2,"text":"a@example.com"}"#,
            r#"{"done":"Done."}"#,
        ]]);
        let ended = rig.run(&mut task("fill the form"), &mut model, true, 1);
        assert!(rig.actions().is_empty(), "the outlined action never ran");
        assert_eq!(rig.previews.len(), 1);
        assert_eq!(model.prompts.len(), 1, "no further model reply");
        assert_eq!(ended.result.outcome, StepOutcome::Stopped);
        assert_eq!(ended.result.message, "Stopped. 0 steps done.");
    }

    /// Switches the cloud model off in `file` while its first reply streams, as the user
    /// would in the Models window.
    struct SwitchedOffDuringFirstReply {
        model: ScriptedModel,
        file: SettingsFile,
    }

    impl Model for SwitchedOffDuringFirstReply {
        fn reply<'a>(
            &'a mut self,
            prompt: &Prompt,
        ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
            if self.model.prompts.is_empty() {
                self.file.save(&ModelSettings::Off).expect("switched off");
            }
            self.model.reply(prompt)
        }
    }

    fn settings_file(name: &str) -> SettingsFile {
        let dir = std::env::temp_dir().join(format!(
            "howlpc-planner-cloud-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        SettingsFile::at(dir.join("models.json"))
    }

    #[test]
    fn a_cloud_model_switched_off_mid_task_gets_no_further_request() {
        let cloud = ModelSettings::Anthropic {
            model: "claude-x".into(),
        };
        let file = settings_file("switched-off");
        file.save(&cloud).expect("switched on");
        let choice = choose(file.load(), None, |_| Ok(()));
        assert_eq!(choice, Choice::Cloud(cloud));
        let mut rig = Rig::new();
        rig.model_on = Box::new({
            let file = file.clone();
            move || choice.still_on(file.load())
        });
        let mut model = SwitchedOffDuringFirstReply {
            model: model(&[
                &[
                    r#"{"step":1,"goal":"Name is Asha"}"#,
                    r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
                ],
                &[r#"{"done":"Done."}"#],
            ]),
            file,
        };
        let ended = rig.run(&mut task("fill the form"), &mut model, true, usize::MAX);
        assert_eq!(rig.actions(), ["type \"Asha\" into Name"]);
        assert_eq!(model.model.prompts.len(), 1, "the second turn sent nothing");
        assert_eq!(ended.result.outcome, StepOutcome::Stopped);
        assert_eq!(ended.result.message, format!("{MODEL_OFF} 1 step done."));
    }

    /// Renews its sign-in before sending, and while it renews the user does `meanwhile`.
    struct RenewsFirst<F: FnMut()> {
        meanwhile: F,
        sent: usize,
    }

    impl<F: FnMut()> Model for RenewsFirst<F> {
        fn reply<'a>(
            &'a mut self,
            _prompt: &Prompt,
        ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
            self.sent += 1;
            Box::new(std::iter::once(Ok(r#"{"done":"Done."}"#.to_owned() + "\n")))
        }

        fn reply_if<'a>(
            &'a mut self,
            prompt: &Prompt,
            may_send: &mut dyn FnMut() -> bool,
        ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
            (self.meanwhile)();
            if !may_send() {
                return Box::new(std::iter::once(Err(ModelError::not_sent())));
            }
            self.reply(prompt)
        }
    }

    #[test]
    fn a_stop_or_switch_off_during_the_sign_in_renewal_sends_nothing() {
        let file = settings_file("renewal");
        let cloud = ModelSettings::Anthropic {
            model: "claude-x".into(),
        };
        let choice = Choice::Cloud(cloud.clone());

        file.save(&cloud).expect("switched on");
        let mut rig = Rig::new();
        rig.model_on = Box::new({
            let file = file.clone();
            move || choice.still_on(file.load())
        });
        let mut model = RenewsFirst {
            meanwhile: || file.save(&ModelSettings::Off).expect("switched off"),
            sent: 0,
        };
        let ended = rig.run(&mut task("fill the form"), &mut model, true, usize::MAX);
        assert_eq!(model.sent, 0, "switched off: nothing sent");
        assert_eq!(ended.result.message, format!("{MODEL_OFF} 0 steps done."));

        file.save(&cloud).expect("switched on");
        let mut rig = Rig::new();
        let stop = rig.stop.clone();
        let mut model = RenewsFirst {
            meanwhile: || stop.set(true),
            sent: 0,
        };
        let ended = rig.run(&mut task("fill the form"), &mut model, true, usize::MAX);
        assert_eq!(model.sent, 0, "stopped: nothing sent");
        assert_eq!(ended.result.outcome, StepOutcome::Stopped);
        assert_eq!(ended.result.message, "Stopped. 0 steps done.");
    }

    #[test]
    fn only_the_cloud_model_the_task_chose_still_counts_as_on() {
        let cloud = ModelSettings::Anthropic {
            model: "claude-x".into(),
        };
        let other = ModelSettings::Anthropic {
            model: "claude-y".into(),
        };
        let chosen = Choice::Cloud(cloud.clone());
        assert!(chosen.still_on(Ok(cloud.clone())));
        assert!(!chosen.still_on(Ok(ModelSettings::Off)), "switched off");
        assert!(!chosen.still_on(Ok(other.clone())), "replaced");
        assert!(
            !chosen.still_on(Err(ModelFailure::InvalidSettings)),
            "unreadable"
        );

        let local = Choice::Local(ModelSpec::by_name("Qwen3.5-2B").unwrap());
        for saved in [
            Ok(ModelSettings::Off),
            Ok(other),
            Err(ModelFailure::InvalidSettings),
        ] {
            assert!(
                local.still_on(saved),
                "the local model ignores the cloud choice"
            );
        }
        assert!(!Choice::None(NEEDS_MODEL.into()).still_on(Ok(cloud)));
    }

    #[test]
    fn a_local_models_turns_ignore_the_cloud_setting() {
        let local = Choice::Local(ModelSpec::by_name("Qwen3.5-2B").unwrap());
        let file = settings_file("local");
        let mut rig = Rig::new();
        rig.model_on = Box::new({
            let file = file.clone();
            move || local.still_on(file.load())
        });
        let mut model = SwitchedOffDuringFirstReply {
            model: model(&[
                &[
                    r#"{"step":1,"goal":"Name is Asha"}"#,
                    r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
                ],
                &[r#"{"done":"Filled in your name."}"#],
            ]),
            file,
        };
        let ended = rig.run(&mut task("fill the form"), &mut model, true, usize::MAX);
        assert_eq!(model.model.prompts.len(), 2);
        assert_eq!(ended.result.message, "Done: Filled in your name.");
    }

    #[test]
    fn typing_over_a_document_that_holds_text_asks_as_delete_first() {
        let replies: &[&[&str]] = &[
            &[
                r#"{"step":1,"goal":"Notepad is open"}"#,
                r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
            ],
            &[
                r#"{"step":2,"goal":"The list is written"}"#,
                r#"{"act":2,"step":2,"do":"type","control":5,"text":"Milk, eggs, bread"}"#,
                r#"{"done":"Wrote a shopping list in Notepad."}"#,
            ],
        ];
        for answer in [false, true] {
            let mut rig = Rig::new();
            let notepad = &mut rig.desk.windows[1];
            notepad.texts = vec![(notepad.controls[0].0, "Dear Sam,".into())];
            rig.run(
                &mut task("open Notepad and write a shopping list"),
                &mut model(replies),
                answer,
                usize::MAX,
            );
            assert_eq!(rig.questions.len(), 1, "{answer}");
            assert_eq!(rig.questions[0].reason, Impact::Delete.reason());
            let typed = "type \"Milk, eggs, bread\" into Text editor";
            if answer {
                assert_eq!(rig.actions(), ["open Notepad", typed]);
            } else {
                assert_eq!(rig.actions(), ["open Notepad"], "the text is kept");
            }
        }
    }

    #[test]
    fn a_declined_question_leaves_its_reason_in_the_log_without_typed_text() {
        let replies: &[&[&str]] = &[&[
            r#"{"step":1,"goal":"The message is sent"}"#,
            r#"{"act":1,"step":1,"do":"click","control":3}"#,
        ]];
        let ended = Rig::new().run(&mut task("send it"), &mut model(replies), false, usize::MAX);
        assert_eq!(
            ended.note.as_deref(),
            Some(
                "planner stopped: You declined to click on \"Send message\" in step 1. 0 steps done."
            )
        );

        let replies: &[&[&str]] = &[
            &[
                r#"{"step":1,"goal":"Notepad is open"}"#,
                r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
            ],
            &[
                r#"{"step":2,"goal":"The list is written"}"#,
                r#"{"act":2,"step":2,"do":"type","control":5,"text":"secret-value"}"#,
            ],
        ];
        let mut rig = Rig::new();
        let notepad = &mut rig.desk.windows[1];
        notepad.texts = vec![(notepad.controls[0].0, "Dear Sam,".into())];
        let ended = rig.run(
            &mut task("write it"),
            &mut model(replies),
            false,
            usize::MAX,
        );
        assert!(
            ended.result.message.contains("secret-value"),
            "the pill shows it"
        );
        assert_eq!(
            ended.note.as_deref(),
            Some("planner stopped: You declined to type on document in step 2. 1 step done.")
        );
    }

    #[test]
    fn text_the_user_did_not_give_asks_before_it_is_typed_into_an_empty_document() {
        let replies = |text: &str| {
            [
                r#"{"step":1,"goal":"Notepad is open"}"#.to_owned(),
                r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#.to_owned(),
                r#"{"step":2,"goal":"The text is written"}"#.to_owned(),
                format!(r#"{{"act":2,"step":2,"do":"type","control":5,"text":"{text}"}}"#),
                r#"{"done":"Wrote it."}"#.to_owned(),
            ]
        };
        let run = |instruction: &str, text: &str, answer: bool| {
            let lines = replies(text);
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            let mut rig = Rig::new();
            rig.run(
                &mut task(instruction),
                &mut model(&[&lines[..2], &lines[2..]]),
                answer,
                usize::MAX,
            );
            rig
        };

        let rig = run("open Notepad and write a note", "Hello World", false);
        assert_eq!(rig.actions(), ["open Notepad"]);
        assert_eq!(rig.questions.len(), 1);
        assert_eq!(rig.questions[0].reason, Impact::Unrequested.reason());
        assert!(rig.questions[0].description.contains("\"Hello World\""));

        let rig = run("open Notepad and write a note", "Hello World", true);
        assert_eq!(
            rig.actions(),
            ["open Notepad", "type \"Hello World\" into Text editor"]
        );

        let rig = run("open notepad and write hello world", "Hello World", true);
        assert!(rig.questions.is_empty(), "{:?}", rig.questions.len());
        assert_eq!(
            rig.actions(),
            ["open Notepad", "type \"Hello World\" into Text editor"]
        );
    }

    #[test]
    fn text_the_user_did_not_give_into_a_send_or_pay_field_asks_once_as_send_or_pay() {
        let replies: &[&[&str]] = &[&[
            r#"{"step":1,"goal":"The text is written"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"Hello World"}"#,
            r#"{"done":"Wrote it."}"#,
        ]];
        for (name, impact) in [("Reply", Impact::Send), ("Payment amount", Impact::Pay)] {
            for answer in [false, true] {
                let mut rig = Rig::new();
                rig.desk.windows[0] = Window::new("Mail", &[(Role::Edit, name)], &rig.log);
                rig.run(
                    &mut task("write it"),
                    &mut model(replies),
                    answer,
                    usize::MAX,
                );
                assert_eq!(rig.questions.len(), 1, "{name} {answer}");
                assert_eq!(rig.questions[0].reason, impact.reason(), "{name}");
                assert_eq!(rig.actions().len(), usize::from(answer), "{name} {answer}");
            }
        }
    }

    #[test]
    fn open_an_app_then_write_in_it() {
        let mut rig = Rig::new();
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Notepad is open"}"#,
                r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
            ],
            &[
                r#"{"step":2,"goal":"The list is written"}"#,
                r#"{"act":2,"step":2,"do":"type","control":5,"text":"Milk, eggs, bread"}"#,
                r#"{"done":"Wrote a shopping list in Notepad."}"#,
            ],
        ]);
        let ended = rig.run(
            &mut task("open Notepad and write Milk, eggs, bread"),
            &mut model,
            false,
            usize::MAX,
        );
        assert_eq!(
            rig.actions(),
            [
                "open Notepad",
                "type \"Milk, eggs, bread\" into Text editor"
            ]
        );
        assert!(model.prompts[1].user.contains("Window: Untitled - Notepad"));
        assert!(model.prompts[1].user.contains("5|document|Text editor\n"));
        assert_eq!(rig.previews[0], "Step 1: Opening \"Notepad\"");
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
    }

    /// The fields of an activity-log line after its time stamp.
    fn fields(line: &str) -> Vec<&str> {
        line.split(" | ").skip(1).collect()
    }

    #[test]
    fn each_planner_step_is_logged_like_a_single_command_without_the_typed_text() {
        let secret = "Hunter2-Correct-Horse";
        let mut rig = Rig::new();
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The name box has focus"}"#,
            r#"{"act":1,"step":1,"do":"click","control":1}"#,
            r#"{"step":2,"goal":"The email is filled in"}"#,
            &format!(r#"{{"act":2,"step":2,"do":"type","control":2,"text":"{secret}"}}"#),
            r#"{"done":"Filled in the form."}"#,
        ]]);
        let ended = rig.run(
            &mut task(&format!("put {secret} in the email box")),
            &mut model,
            false,
            usize::MAX,
        );
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );

        let lines = rig.log_lines();
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert_eq!(
            fields(&lines[0]),
            [
                "instruction: Click edit box (edit) in \"Contact us - Example Shop\"",
                "control: edit box",
                "action: click",
                "result: done",
                "approval: not needed",
            ]
        );
        assert_eq!(
            fields(&lines[1]),
            [
                "instruction: Type \"[typed text hidden]\" into edit box (edit) in \"Contact us - Example Shop\"",
                "control: edit box",
                "action: type 21 characters (text not logged)",
                "result: done",
                "approval: not needed",
            ]
        );
        for line in &lines {
            let lower = line.to_lowercase();
            for leak in ["hunter", "horse", "correct"] {
                assert!(!lower.contains(leak), "{leak} leaked into {line}");
            }
        }
    }

    #[test]
    fn a_planner_log_line_never_holds_a_field_name_that_echoes_its_contents() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Contact us - Example Shop",
            &[(Role::Edit, "Hunter2-Correct-Horse")],
            &rig.log,
        );
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The box is filled in"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            r#"{"done":"Filled in."}"#,
        ]]);
        rig.run(&mut task("fill in the box"), &mut model, true, usize::MAX);
        let lines = rig.log_lines();
        assert_eq!(
            lines.len(),
            2,
            "the question about invented text, then the step: {lines:#?}"
        );
        for line in &lines {
            assert_eq!(fields(line)[1], "control: edit box", "{line}");
            let lower = line.to_lowercase();
            for leak in ["hunter", "horse", "correct"] {
                assert!(!lower.contains(leak), "{leak} leaked into {line}");
            }
        }
    }

    /// The log names a value control only when the user's own words do: Howl's step
    /// description always quotes the name, so it proves nothing.
    #[test]
    fn a_planner_log_line_names_a_value_control_only_when_the_user_did() {
        for (instruction, control, kept) in [
            ("open the quantity list", "control: control", false),
            (
                "open the private-quantity-418 list",
                "control: private-quantity-418",
                true,
            ),
        ] {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(
                "Order - Example Shop",
                &[(Role::Other, "private-quantity-418")],
                &rig.log,
            );
            let mut model = model(&[&[
                r#"{"step":1,"goal":"The list is open"}"#,
                r#"{"act":1,"step":1,"do":"click","control":1}"#,
                r#"{"done":"Opened."}"#,
            ]]);
            rig.run(&mut task(instruction), &mut model, true, usize::MAX);
            let lines = rig.log_lines();
            assert!(!lines.is_empty(), "{instruction}");
            for line in &lines {
                assert_eq!(fields(line)[1], control, "{line}");
                if !kept {
                    assert!(!line.contains("418"), "the value leaked into {line}");
                }
            }
        }
    }

    /// The answer line and the step line name a value control alike, from the user's
    /// own words: a Select's option, a scroll's line count, the window's title or a
    /// long name cut short in Howl's description never changes the decision.
    #[test]
    fn a_planner_step_line_names_its_control_as_its_answer_line_did() {
        let long = "Number of boxes in this order, counted per carton at the depot for delivery";
        let long_instruction = format!("open the {long} list");
        let long_control = format!("control: {long}");
        let cases: [(&str, &str, &str, &str, &str, &str); 4] = [
            (
                "Order - Example Shop",
                "private-choice-418",
                "choose the currently listed entry",
                r#"{"act":1,"step":1,"do":"select","control":1,"option":"private-choice-418","confirm":"Check first"}"#,
                "instruction: Choose control in control (other) in \"Order - Example Shop\"",
                "control: control",
            ),
            (
                "Order - Example Shop",
                "12",
                "scroll the quantity list",
                r#"{"act":1,"step":1,"do":"scroll","control":1,"lines":12,"confirm":"Check first"}"#,
                "instruction: Scroll control (other) by 12 lines in \"Order - Example Shop\"",
                "control: control",
            ),
            (
                "Order 418",
                "418",
                "open the quantity list",
                r#"{"act":1,"step":1,"do":"click","control":1,"confirm":"Check first"}"#,
                "instruction: Click control (other) in \"Order 418\"",
                "control: control",
            ),
            (
                "Order - Example Shop",
                long,
                &long_instruction,
                r#"{"act":1,"step":1,"do":"click","control":1,"confirm":"Check first"}"#,
                "instruction: Click \"Number of boxes in this order, counted per carton at the dep…\" \
                 (other) in \"Order - Example Shop\"",
                &long_control,
            ),
        ];
        for (window, name, instruction, act, logged, control) in cases {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(window, &[(Role::Other, name)], &rig.log);
            let mut model = model(&[&[
                r#"{"step":1,"goal":"The list is set"}"#,
                act,
                r#"{"done":"Done."}"#,
            ]]);
            rig.run(&mut task(instruction), &mut model, true, usize::MAX);
            let lines = rig.log_lines();
            let action = act
                .split(r#""do":""#)
                .nth(1)
                .and_then(|rest| rest.split('"').next());
            let action = format!("action: {}", action.expect("an act names its kind"));
            for (line, result) in lines.iter().zip(["result: will run", "result: done"]) {
                assert_eq!(
                    fields(line),
                    [
                        logged,
                        control,
                        &action,
                        result,
                        "approval: approved by you"
                    ],
                    "{instruction}"
                );
            }
            assert_eq!(lines.len(), 2, "the answer, then the step: {lines:#?}");
        }
    }

    /// Typed text that overlaps the control's label is hidden once, from the name, so
    /// the step line names the control exactly as its answer line did.
    #[test]
    fn a_planner_step_line_keeps_its_label_when_the_typed_text_overlaps_it() {
        for (role, name, typed, control) in [
            (Role::Edit, "Name", "e", "control: edit box"),
            (Role::Edit, "Name", "box", "control: edit box"),
            (Role::Document, "Text editor", "cum", "control: document"),
            (Role::Other, "Field", "ntro", "control: control"),
        ] {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new("Notes", &[(role, name)], &rig.log);
            let act = format!(r#"{{"act":1,"step":1,"do":"type","control":1,"text":"{typed}"}}"#);
            let mut model = model(&[&[
                r#"{"step":1,"goal":"The text is in"}"#,
                &act,
                r#"{"done":"Done."}"#,
            ]]);
            rig.run(&mut task("fill it in"), &mut model, true, usize::MAX);
            let lines = rig.log_lines();
            assert_eq!(lines.len(), 2, "the answer, then the step: {lines:#?}");
            for line in &lines {
                assert_eq!(fields(line)[1], control, "{typed}: {line}");
            }
        }
    }

    /// A stop note names the control as the log lines do, for every way a step
    /// question ends without a yes.
    #[test]
    fn a_planner_stop_note_never_holds_a_field_name_that_echoes_its_contents() {
        for (answer, note) in [
            (
                Answer::TimedOut,
                "planner stopped: No answer in 30 s, so Howl did not type on edit box \
                 in step 1. 0 steps done.",
            ),
            (
                Answer::Declined,
                "planner stopped: You declined to type on edit box in step 1. 0 steps done.",
            ),
        ] {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(
                "Contact us - Example Shop",
                &[(Role::Edit, "sample-field-931")],
                &rig.log,
            );
            let mut model = model(&[&[
                r#"{"step":1,"goal":"The box is filled in"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
                r#"{"done":"Filled in."}"#,
            ]]);
            let ended =
                rig.run_answering(&mut task("fill in the box"), &mut model, answer, usize::MAX);
            assert!(rig.actions().is_empty(), "{:?}", rig.actions());
            assert_eq!(ended.note.as_deref(), Some(note), "{answer:?}");
            let lines = rig.log_lines();
            assert!(!lines.is_empty(), "{answer:?}");
            for line in &lines {
                assert_eq!(fields(line)[1], "control: edit box", "{line}");
                assert!(!line.contains("931"), "the name leaked into {line}");
            }
        }
    }

    #[test]
    fn a_planner_key_press_and_app_launch_are_logged_too() {
        let mut rig = Rig::new();
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Notepad is open"}"#,
                r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
            ],
            &[
                r#"{"step":2,"goal":"The file is saved"}"#,
                r#"{"act":2,"step":2,"do":"press","keys":"ctrl+s"}"#,
                r#"{"done":"Saved."}"#,
            ],
        ]);
        rig.run(
            &mut task("open Notepad and save"),
            &mut model,
            false,
            usize::MAX,
        );
        let lines = rig.log_lines();
        assert_eq!(rig.actions().len(), 2, "{:?}", rig.actions());
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert_eq!(
            fields(&lines[0]),
            [
                "instruction: Open \"Notepad\"",
                "control: -",
                "action: open Notepad",
                "result: done",
                "approval: not needed",
            ]
        );
        let press = fields(&lines[1]);
        assert!(
            press[0].starts_with("instruction: Press ctrl+s"),
            "{press:?}"
        );
        assert_eq!(
            press[1..],
            [
                "control: -",
                "action: press ctrl+s",
                "result: sent, no change confirmed",
                "approval: not needed",
            ]
        );
    }

    /// A step the planner's safety asks about, answered each way.
    #[test]
    fn a_planner_key_press_that_types_a_character_is_logged_without_the_key() {
        for keys in ["7", "shift+q"] {
            let mut rig = Rig::new();
            let press = format!(r#"{{"act":1,"step":1,"do":"press","keys":"{keys}"}}"#);
            let mut model = model(&[&[
                r#"{"step":1,"goal":"The code is entered"}"#,
                &press,
                r#"{"done":"Entered."}"#,
            ]]);
            rig.run(&mut task("enter the code"), &mut model, true, usize::MAX);
            assert_eq!(rig.actions().len(), 1, "{:?}", rig.actions());
            let lines = rig.log_lines();
            assert_eq!(lines.len(), 2, "the yes and the press: {lines:#?}");
            for line in &lines {
                let fields = fields(line);
                assert!(
                    fields[0].starts_with("instruction: Press [typed text hidden] where"),
                    "{fields:?}"
                );
                assert_eq!(fields[2], "action: press 1 character key (key not logged)");
                assert!(!fields.join(" ").contains(keys), "{fields:?}");
            }
        }
    }

    #[test]
    fn a_yes_to_a_model_question_on_a_routine_step_stays_on_the_step_line() {
        let mut rig = Rig::new();
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The form is cleared"}"#,
            r#"{"act":1,"step":1,"do":"click","control":4,"confirm":"Clear the form?"}"#,
            r#"{"done":"Cleared."}"#,
        ]]);
        rig.run(&mut task("clear the form"), &mut model, true, usize::MAX);
        let lines = rig.log_lines();
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(
            lines[0].ends_with("approval: approved by you"),
            "{lines:#?}"
        );
        assert!(
            lines[1].ends_with("result: done | approval: approved by you"),
            "{lines:#?}"
        );
    }

    fn send_answered(answer: Answer) -> (Rig, Ended) {
        let mut rig = Rig::new();
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The message is sent"}"#,
            r#"{"act":1,"step":1,"do":"click","control":3}"#,
            r#"{"done":"Sent."}"#,
        ]]);
        let ended = rig.run_answering(&mut task("send it"), &mut model, answer, usize::MAX);
        (rig, ended)
    }

    #[test]
    fn each_answer_to_a_planner_step_question_is_logged_with_its_own_wording() {
        let asked = [
            "instruction: Click \"Send message\" (button) in \"Contact us - Example Shop\"",
            "control: Send message",
            "action: click",
        ];
        for (answer, result, approval) in [
            (
                Answer::Approved,
                "result: will run",
                "approval: approved by you",
            ),
            (
                Answer::Declined,
                "result: canceled, nothing was run",
                "approval: declined by you",
            ),
            (
                Answer::TimedOut,
                "result: canceled, nothing was run",
                "approval: no answer in 30 s, counted as no",
            ),
        ] {
            let (rig, _) = send_answered(answer);
            let lines = rig.log_lines();
            let answers: Vec<_> = lines
                .iter()
                .filter(|line| line.contains("result: will run") || line.contains("canceled"))
                .collect();
            assert_eq!(answers.len(), 1, "{answer:?}: {lines:#?}");
            let mut expected = asked.to_vec();
            expected.extend([result, approval]);
            assert_eq!(fields(answers[0]), expected, "{answer:?}");
            if answer == Answer::Approved {
                assert_eq!(lines.len(), 2, "the click that ran is logged too");
                assert!(lines[1].ends_with("result: done | approval: approved by you"));
            } else {
                assert_eq!(lines.len(), 1, "nothing ran: {lines:#?}");
            }
        }
    }

    #[test]
    fn a_planner_step_question_that_times_out_reads_as_no_answer_not_a_decline() {
        let (rig, ended) = send_answered(Answer::TimedOut);
        assert!(rig.actions().is_empty(), "{:?}", rig.actions());
        assert_eq!(ended.result.outcome, StepOutcome::Stopped);
        assert!(!ended.result.executed_any);
        let message = &ended.result.message;
        assert!(
            message
                .starts_with("Stopped: no answer in 30 s, so Howl did not click \"Send message\""),
            "{message}"
        );
        assert!(!message.contains("declined"), "{message}");
        assert_eq!(
            ended.note.as_deref(),
            Some(
                "planner stopped: No answer in 30 s, so Howl did not click on \"Send message\" \
                 in step 1. 0 steps done."
            ),
            "the stop note agrees with the answer's log line"
        );

        // The same for a risk only the shared loop sees.
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Clean up",
            &[
                (Role::Other, "These 3 files will be permanently deleted."),
                (Role::Button, "OK"),
            ],
            &rig.log,
        );
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The dialog is confirmed"}"#,
            r#"{"act":1,"step":1,"do":"click","control":2}"#,
            r#"{"done":"Confirmed."}"#,
        ]]);
        let ended = rig.run_answering(
            &mut task("press OK"),
            &mut model,
            Answer::TimedOut,
            usize::MAX,
        );
        assert!(rig.actions().is_empty());
        assert_eq!(rig.questions.len(), 1);
        assert!(
            ended
                .result
                .message
                .starts_with("Stopped: no answer in 30 s"),
            "{}",
            ended.result.message
        );
        assert_eq!(
            ended.note.as_deref(),
            Some(
                "planner stopped: No answer in 30 s, so Howl did not click on \"OK\" in step 1. \
                 0 steps done."
            )
        );
        let lines = rig.log_lines();
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(
            lines[0].ends_with(
                "| control: OK | action: click | result: canceled, nothing was run \
                 | approval: no answer in 30 s, counted as no"
            ),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn the_shared_loop_still_asks_for_a_risk_only_it_can_see() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Clean up",
            &[
                (Role::Other, "These 3 files will be permanently deleted."),
                (Role::Button, "OK"),
            ],
            &rig.log,
        );
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The dialog is confirmed"}"#,
            r#"{"act":1,"step":1,"do":"click","control":2}"#,
            r#"{"done":"Confirmed."}"#,
        ]]);
        let ended = rig.run(&mut task("press OK"), &mut model, false, usize::MAX);
        assert_eq!(rig.questions.len(), 1);
        assert_eq!(rig.questions[0].reason, Impact::Delete.reason());
        assert!(rig.actions().is_empty());
        assert_eq!(ended.result.outcome, StepOutcome::Stopped);
    }

    #[test]
    fn select_acts_only_on_the_judged_control_and_toggle_gets_the_click_rules() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Replace files",
            &[
                (Role::Other, "Colour"),
                (Role::Button, "Yes to All"),
                (Role::Checkbox, "Location"),
            ],
            &rig.log,
        );
        let mut first = model(&[&[
            r#"{"step":1,"goal":"Colour is chosen"}"#,
            r#"{"act":1,"step":1,"do":"select","control":1,"option":"Yes to All"}"#,
        ]]);
        let ended = rig.run(&mut task("pick a colour"), &mut first, true, usize::MAX);
        assert!(rig.actions().is_empty(), "{:?}", rig.actions());
        assert!(!ended.result.executed_any);

        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new("Settings", &[(Role::Checkbox, "Location")], &rig.log);
        let mut model = model(&[&[
            r#"{"step":1,"goal":"Location is on"}"#,
            r#"{"act":1,"step":1,"do":"toggle","control":1}"#,
            r#"{"done":"Done."}"#,
        ]]);
        rig.run(&mut task("turn on location"), &mut model, false, usize::MAX);
        assert_eq!(rig.questions.len(), 1);
        assert_eq!(rig.questions[0].reason, Impact::Permissions.reason());
        assert!(rig.actions().is_empty());
    }

    #[test]
    fn a_model_cannot_type_or_paste_into_a_password_field() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Sign in",
            &[(Role::Edit, "User name"), (Role::Edit, "Password")],
            &rig.log,
        );
        let mut first = model(&[&[
            r#"{"step":1,"goal":"The password is filled in"}"#,
            r#"{"act":1,"step":1,"do":"type","control":2,"text":"hunter2"}"#,
            r#"{"done":"Done."}"#,
        ]]);
        let ended = rig.run(&mut task("sign me in"), &mut first, true, usize::MAX);
        assert!(rig.actions().is_empty());
        assert!(rig.previews.is_empty(), "nothing is even outlined");
        assert!(
            ended
                .result
                .message
                .starts_with(secret_field::PASSWORD_REFUSAL)
        );

        let mut rig = Rig::new();
        rig.desk.focused_password.set(true);
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The password is pasted"}"#,
            r#"{"act":1,"step":1,"do":"press","keys":"ctrl+v"}"#,
            r#"{"done":"Done."}"#,
        ]]);
        let ended = rig.run(&mut task("paste my password"), &mut model, true, usize::MAX);
        assert!(rig.actions().is_empty(), "{:?}", rig.actions());
        assert!(
            ended
                .result
                .message
                .starts_with(secret_field::PASSWORD_REFUSAL)
        );
    }

    #[test]
    fn a_model_cannot_click_paste_while_a_password_field_has_focus() {
        /// The model clicks Paste; `focus` is whether the focused control is a password
        /// field, or `None` when it cannot be read.
        fn paste(field: &'static str, focus: Option<bool>) -> (Rig, Ended) {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(
                "Sign in",
                &[(Role::Edit, field), (Role::Button, "Paste")],
                &rig.log,
            );
            if let Some(focus) = focus {
                rig.desk.focused_password.set(focus);
                rig.desk.windows[0].focus = Some(rig.desk.focused_password.clone());
            }
            let mut model = model(&[&[
                r#"{"step":1,"goal":"The field is pasted into"}"#,
                r#"{"act":1,"step":1,"do":"click","control":2}"#,
                r#"{"done":"Done."}"#,
            ]]);
            let ended = rig.run(&mut task("paste it"), &mut model, true, usize::MAX);
            (rig, ended)
        }

        for focus in [Some(true), None] {
            let (rig, ended) = paste("Password", focus);
            assert!(rig.actions().is_empty(), "{:?}", rig.actions());
            assert!(rig.previews.is_empty(), "nothing is even outlined");
            assert!(
                ended
                    .result
                    .message
                    .starts_with(secret_field::PASSWORD_REFUSAL),
                "{focus:?}: {}",
                ended.result.message
            );
        }

        let (rig, _) = paste("User name", Some(false));
        assert_eq!(
            rig.actions(),
            ["click Paste"],
            "a plain field takes the paste"
        );
    }

    #[test]
    fn a_clock_ticking_is_no_proof_that_an_action_worked() {
        let mut rig = Rig::new();
        rig.desk.windows[0].silent = true;
        rig.desk.windows[0].clock = Some(0);
        let mut model = model(&[&[
            r#"{"step":1,"goal":"Name is Asha"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            r#"{"done":"Filled in the name."}"#,
        ]]);
        let mut task = task("fill in my name");
        let ended = rig.run(&mut task, &mut model, true, usize::MAX);
        assert_eq!(rig.actions(), ["type \"Asha\" into Name"]);
        assert_eq!(task.queue().steps()[0].state, StepState::Unverified);
        assert_ne!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
    }

    #[test]
    fn a_task_that_stops_on_its_own_keeps_the_full_reason_for_the_log_without_typed_text() {
        let mut rig = Rig::new();
        let mut invalid = model(&[
            &[
                r#"{"step":1,"goal":"Saved"}"#,
                r#"{"act":1,"step":1,"do":"click","control":77}"#,
            ],
            &[
                r#"{"step":1,"goal":"Saved"}"#,
                r#"{"act":1,"step":1,"do":"click","control":78}"#,
            ],
        ]);
        let ended = rig.run(&mut task("save it"), &mut invalid, true, usize::MAX);
        assert_eq!(
            ended.note.as_deref(),
            Some(
                "planner stopped: The model's reply could not be used twice in a row: control 78 is not in the controls table. 0 steps done."
            )
        );
        let mut quoting = model(&[
            &[
                r#"{"step":1,"goal":"Saved"}"#,
                r#"{"act":1,"step":1,"do":"press","keys":"secret-value"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Saved"}"#,
                r#"{"act":1,"step":1,"do":"press","keys":"secret-value"}"#,
            ],
        ]);
        let ended = Rig::new().run(&mut task("save it"), &mut quoting, true, usize::MAX);
        assert_eq!(
            ended.note.as_deref(),
            Some(
                "planner stopped: The model's reply could not be used twice in a row: a line did not fit the reply format. 0 steps done."
            )
        );
        assert!(
            ended
                .result
                .message
                .starts_with("Stopped: The model's reply")
        );

        let mut rig = Rig::new();
        rig.desk.windows[0].silent = true;
        let typing = [
            r#"{"step":1,"goal":"Name is secret-value"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"secret-value"}"#,
        ];
        let retry = [
            r#"{"step":1,"goal":"Name is secret-value"}"#,
            r#"{"act":2,"step":1,"do":"type","control":1,"text":"secret-value"}"#,
        ];
        let again = [
            r#"{"step":1,"goal":"Name is secret-value"}"#,
            r#"{"act":3,"step":1,"do":"type","control":1,"text":"secret-value"}"#,
        ];
        let mut repeating = model(&[&typing, &retry, &again]);
        let ended = rig.run(
            &mut task("fill in my name"),
            &mut repeating,
            true,
            usize::MAX,
        );
        let note = ended.note.expect("a repeated action stops the task");
        assert_eq!(
            note,
            "planner stopped: The same action keeps changing nothing: type on edit box in step 1. 0 steps done."
        );

        let mut finishing = model(&[&[r#"{"done":"Nothing to do."}"#]]);
        let ended = Rig::new().run(&mut task("save it"), &mut finishing, true, usize::MAX);
        assert_eq!(ended.note, None);
    }

    #[test]
    fn an_id_never_moves_to_another_control() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Two names",
            &[
                (Role::Edit, "Name"),
                (Role::Edit, "Name"),
                (Role::Button, "Remove first"),
            ],
            &rig.log,
        );
        rig.desk.windows[0].remove_first_after_action = true;
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The first row is removed"}"#,
            r#"{"act":1,"step":1,"do":"click","control":3}"#,
            r#"{"step":2,"goal":"The first name is Asha"}"#,
            r#"{"act":2,"step":2,"do":"type","control":1,"text":"Asha"}"#,
            r#"{"done":"Done."}"#,
        ]]);
        let mut task = task("remove the first row then name it Asha");
        rig.run(&mut task, &mut model, true, usize::MAX);
        assert_eq!(rig.actions(), ["click Remove first"], "control 1 is gone");
        assert!(matches!(
            task.queue().act(2).map(|act| &act.state),
            Some(ActState::Failed(problem)) if problem.contains("no longer on screen")
        ));
    }

    #[test]
    fn opening_a_system_program_asks_first() {
        for app in ["logoff", "shutdown", "tsdiscon"] {
            let mut rig = Rig::new();
            let line = format!(r#"{{"act":1,"step":1,"do":"open","app":"{app}"}}"#);
            let mut model = model(&[&[r#"{"step":1,"goal":"Done"}"#, &line]]);
            rig.run(&mut task(app), &mut model, false, usize::MAX);
            assert_eq!(rig.questions.len(), 1, "{app}");
            assert!(rig.actions().is_empty(), "{app}");
        }
    }

    #[test]
    fn only_the_answer_in_the_same_window_continues_a_question() {
        let now = Instant::now();
        let mut asked = Asked::default();
        asked.keep(7, task("fill in my email"), now);
        assert!(asked.take(7, true, now).is_some());
        assert!(asked.take(7, true, now).is_none(), "used once");

        asked.keep(7, task("fill in my email"), now);
        assert!(
            asked.take(7, false, now).is_none(),
            "a new instruction drops it"
        );
        assert!(asked.take(7, true, now).is_none());

        asked.keep(7, task("fill in my email"), now);
        assert!(
            asked.take(8, true, now).is_none(),
            "another window drops it"
        );

        asked.keep(7, task("fill in my email"), now);
        assert!(
            asked.take(7, true, now + ANSWER_WINDOW).is_none(),
            "it expires"
        );
    }

    #[test]
    fn focus_moving_to_a_password_field_during_the_outline_stops_the_key_press() {
        let mut rig = Rig::new();
        rig.focus_moves_to_password = true;
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The text is pasted"}"#,
            r#"{"act":1,"step":1,"do":"press","keys":"ctrl+v"}"#,
            r#"{"done":"Done."}"#,
        ]]);
        let ended = rig.run(&mut task("paste it"), &mut model, true, usize::MAX);
        assert_eq!(rig.previews.len(), 1, "the press was outlined");
        assert!(rig.actions().is_empty(), "{:?}", rig.actions());
        assert!(
            ended
                .result
                .message
                .starts_with(secret_field::PASSWORD_REFUSAL)
        );
        assert_eq!(
            press_check(&"ctrl+v".parse().unwrap(), false, Some(false)),
            Err(PressRefused::Other(
                "the keyboard focus is not in the window".into()
            ))
        );
        assert_eq!(press_check(&"tab".parse().unwrap(), true, None), Ok(()));
    }

    #[test]
    fn steps_queued_before_a_question_reach_the_same_controls_after_each_answer() {
        let mut rig = Rig::new();
        let mut model = model(&[
            &[r#"{"ask":"Which email should I use?"}"#],
            &[
                r#"{"step":1,"goal":"Email is set"}"#,
                r#"{"act":1,"step":1,"do":"type","control":2,"text":"asha@example.com"}"#,
                r#"{"ask":"Should I also fill in your name?"}"#,
            ],
            &[r#"{"done":"Filled in the email."}"#],
        ]);
        let mut task = task("fill in my email");
        assert!(rig.run(&mut task, &mut model, true, usize::MAX).asked);
        task.instruct("asha@example.com");
        assert!(rig.run(&mut task, &mut model, true, usize::MAX).asked);
        assert!(
            rig.actions().is_empty(),
            "the write queued after an answer waits for the reply to end"
        );

        rig.desk.windows[0]
            .controls
            .insert(0, (900, Role::Edit, "Search".to_owned()));
        task.instruct("no");
        let ended = rig.run(&mut task, &mut model, true, usize::MAX);

        assert_eq!(rig.actions(), ["type \"asha@example.com\" into Email"]);
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
    }

    struct Failing(ModelFailure);

    impl Model for Failing {
        fn reply<'a>(
            &'a mut self,
            _prompt: &Prompt,
        ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
            Box::new(std::iter::once(Err(self.0.into())))
        }
    }

    #[test]
    fn a_model_failure_shows_in_plain_words_and_runs_nothing() {
        let mut rig = Rig::new();
        let ended = rig.run(
            &mut task("fill the form"),
            &mut Failing(ModelFailure::MissingKey),
            true,
            usize::MAX,
        );
        assert!(rig.actions().is_empty());
        assert!(!ended.result.executed_any);
        assert_eq!(ended.result.outcome, StepOutcome::Unmatched);
        assert_eq!(
            ended.result.message,
            "No API key is saved for this model. Add one in model settings. Nothing was run."
        );
    }

    #[test]
    fn a_question_from_the_model_keeps_the_task_for_the_answer() {
        let mut rig = Rig::new();
        let mut model = model(&[
            &[r#"{"ask":"Which email should I use?"}"#],
            &[
                r#"{"step":1,"goal":"Email is set"}"#,
                r#"{"act":1,"step":1,"do":"type","control":2,"text":"asha@example.com"}"#,
                r#"{"done":"Filled in the email."}"#,
            ],
        ]);
        let mut task = task("fill in my email");
        let ended = rig.run(&mut task, &mut model, false, usize::MAX);
        assert!(ended.asked);
        assert_eq!(
            ended.result.message,
            "Which email should I use? Type your answer to continue."
        );
        task.instruct("asha@example.com");
        let ended = rig.run(&mut task, &mut model, false, usize::MAX);
        assert!(!ended.asked);
        assert_eq!(rig.actions(), ["type \"asha@example.com\" into Email"]);
    }

    #[test]
    fn the_cloud_model_comes_first_then_the_local_model_then_a_plain_message() {
        let big = saved_local(None, Some(16 << 30));
        let small = saved_local(None, Some(4 << 30));
        let ready = |_: &ModelSpec| Ok(());
        let missing = |spec: &ModelSpec| {
            Err(LocalModelError::NotDownloaded {
                item: spec.name.to_owned(),
            })
        };
        let cloud = ModelSettings::Anthropic {
            model: "claude-x".into(),
        };
        assert_eq!(choose(Ok(cloud.clone()), big, ready), Choice::Cloud(cloud));
        assert!(matches!(
            choose(Ok(ModelSettings::Off), big, ready),
            Choice::Local(_)
        ));
        assert_eq!(
            choose(Ok(ModelSettings::Off), big, missing),
            Choice::None(NOT_DOWNLOADED.into())
        );
        assert_eq!(
            choose(Ok(ModelSettings::Off), small, ready),
            Choice::None(NEEDS_MODEL.into())
        );
        assert_eq!(
            choose(Ok(ModelSettings::Off), saved_local(None, None), ready),
            Choice::None(NEEDS_MODEL.into())
        );
        let unreadable = Choice::None(format!(
            "{} Nothing was run.",
            ModelFailure::InvalidSettings.message()
        ));
        assert_eq!(
            choose(Err(ModelFailure::InvalidSettings), small, ready),
            unreadable
        );
        assert_eq!(
            choose(Err(ModelFailure::InvalidSettings), big, ready),
            unreadable,
            "unreadable cloud settings never fall back to a ready local model"
        );
    }

    #[test]
    fn the_local_model_follows_the_models_window_setting_not_memory_size() {
        let saved = |name: &str, enabled: bool, model: &str| {
            let dir = std::env::temp_dir().join(format!(
                "howlpc-planner-local-{}-{name}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let file = LocalSettingsFile::at(dir.join("local-model.json"));
            file.save(&LocalSettings {
                enabled,
                model: model.into(),
            })
            .expect("saved");
            file
        };
        let checked = RefCell::new(Vec::new());
        let ready = |spec: &ModelSpec| {
            checked.borrow_mut().push(spec.name);
            Ok(())
        };
        let big = Some(16 << 30);
        let small = Some(4 << 30);

        let off = saved("off", false, "Qwen3.5-4B");
        assert_eq!(
            choose(Ok(ModelSettings::Off), saved_local(Some(&off), big), ready),
            Choice::None(NEEDS_MODEL.into()),
            "turned off on an 8 GB+ PC loads nothing"
        );
        assert!(checked.borrow().is_empty());

        let on = saved("on", true, "Ministral-3-3B-Instruct-2512");
        assert_eq!(
            choose(Ok(ModelSettings::Off), saved_local(Some(&on), small), ready),
            Choice::Local(ModelSpec::by_name("Ministral-3-3B-Instruct-2512").unwrap()),
            "turned on under 8 GB runs the local model"
        );

        let chosen = saved("chosen", true, "Qwen3.5-2B");
        let missing = |spec: &ModelSpec| {
            checked.borrow_mut().push(spec.name);
            Err(LocalModelError::NotDownloaded {
                item: spec.name.to_owned(),
            })
        };
        assert_eq!(
            choose(
                Ok(ModelSettings::Off),
                saved_local(Some(&chosen), big),
                ready
            ),
            Choice::Local(ModelSpec::by_name("Qwen3.5-2B").unwrap()),
            "the chosen model, not the memory default"
        );
        assert_eq!(
            choose(
                Ok(ModelSettings::Off),
                saved_local(Some(&chosen), big),
                missing
            ),
            Choice::None(NOT_DOWNLOADED.into())
        );
        assert_eq!(
            *checked.borrow(),
            ["Ministral-3-3B-Instruct-2512", "Qwen3.5-2B", "Qwen3.5-2B"],
            "only the chosen model is checked on disk"
        );
    }
}

#[cfg(windows)]
pub(super) use tray::{Ask, Tasks, ask_on_ui};

/// The tray's live side: the window and desktop, the chosen model, the question box,
/// and the task kept while the model waits for the user's answer.
#[cfg(windows)]
#[allow(unsafe_code)]
mod tray {
    use super::*;
    use crate::{
        live::{self, TargetWindow},
        shell::PendingClarification,
    };
    use howlpc::{
        actions::{
            NativeDesktop,
            desktop::{AppSpec, DesktopAction, DesktopExecutor, DesktopReport, WindowSelector},
        },
        app::driver::window::WindowScope,
        brain::{
            CredentialStore,
            models::{self, SettingsFile},
        },
        llm::{LocalInstall, LocalModel, LocalModelConfig, memory::system_memory},
        planner::SystemClock,
    };
    use std::sync::mpsc::{self, RecvTimeoutError};
    use windows::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{
            GA_ROOT, GUITHREADINFO, GetAncestor, GetForegroundWindow, GetGUIThreadInfo,
            GetWindowThreadProcessId,
        },
    };

    /// Shown while the local model starts or reloads after an idle unload.
    const LOADING_MODEL: &str = "Loading the local model...";
    const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
    const VERIFY_TIMEOUT: Duration = Duration::from_millis(750);
    const ANSWER_POLL: Duration = Duration::from_millis(15);

    /// A question the worker waits on while the tray window shows it.
    pub struct Ask {
        pub question: String,
        /// Howl's own fixed wording of why it asks, safe to say aloud.
        pub reason: &'static str,
        answer: mpsc::SyncSender<Answer>,
    }

    impl Ask {
        pub fn answer(self, answer: Answer) {
            let _ = self.answer.send(answer);
        }
    }

    /// Hand `question` to the tray window and wait for the answer. A stop, or a tray
    /// that cannot show the box, gives no answer, which counts as no.
    pub fn ask_on_ui(
        post: &dyn Fn(Ask) -> bool,
        stopped: &dyn Fn() -> bool,
        question: &Question,
    ) -> Option<Answer> {
        let (answer, answered) = mpsc::sync_channel(1);
        if !post(Ask {
            question: question.text(),
            reason: question.reason,
            answer,
        }) {
            return None;
        }
        loop {
            if stopped() {
                return None;
            }
            match answered.recv_timeout(ANSWER_POLL) {
                Ok(answer) => return Some(answer),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    /// Whether the keyboard focus is in `window` itself, not in another window or one
    /// of its dialogs.
    fn focus_in(window: HWND) -> bool {
        unsafe {
            let foreground = GetForegroundWindow();
            let thread = GetWindowThreadProcessId(foreground, None);
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let focus =
                if GetGUIThreadInfo(thread, &mut info).is_ok() && !info.hwndFocus.is_invalid() {
                    info.hwndFocus
                } else {
                    foreground
                };
            !focus.is_invalid() && GetAncestor(focus, GA_ROOT) == window
        }
    }

    struct LiveDesk {
        scope: WindowScope,
        desktop: NativeDesktop,
    }

    impl LiveDesk {
        fn window(&self) -> TargetWindow {
            TargetWindow {
                hwnd: self.scope.window().0 as isize,
                title: self.scope.window_title().to_owned(),
            }
        }
    }

    impl Desk for LiveDesk {
        fn scope(&mut self) -> &mut dyn Scope {
            &mut self.scope
        }

        fn open(&mut self, app: &str) -> Result<bool, String> {
            let report = self
                .desktop
                .execute(&DesktopAction::Open {
                    app: AppSpec::Name(app.to_owned()),
                    timeout: OPEN_TIMEOUT,
                })
                .map_err(|error| format!("could not open {app}: {error}"))?;
            let DesktopReport::Opened(report) = report else {
                return Err(format!("could not open {app}"));
            };
            let Some((window, _)) = report.window else {
                return Err(format!("{app} started, but its window was not found"));
            };
            self.scope = WindowScope::attach(HWND(window.window.handle as *mut _), window.title)
                .map_err(|_| format!("could not read the {app} window"))?;
            Ok(true)
        }

        fn press(&mut self, chord: &Chord) -> Result<bool, PressRefused> {
            let window = self.scope.window();
            let handle = window.0 as usize;
            let target = self
                .desktop
                .windows()
                .ok()
                .and_then(|windows| {
                    windows
                        .into_iter()
                        .find(|info| info.window.handle == handle)
                })
                .ok_or_else(|| PressRefused::Other("the window is no longer open".into()))?
                .window;
            match self
                .desktop
                .execute(&DesktopAction::SwitchTo(WindowSelector::Window(target)))
            {
                Ok(DesktopReport::Switched(report)) if report.activated() => {}
                _ => {
                    return Err(PressRefused::Other(
                        "the window could not be brought to the front".into(),
                    ));
                }
            }
            // Look again now that the window is in front, right before sending.
            press_check(chord, focus_in(window), self.scope.focused_is_password())?;
            // A key such as Ctrl+A or Delete in an editor changes only the focused
            // control's selection or text, not the window.
            let text = self.scope.focused_text_state();
            match self.desktop.execute(&DesktopAction::Press {
                target: WindowSelector::Window(target),
                chord: *chord,
            }) {
                Ok(DesktopReport::Pressed(report)) => Ok(!report.changes.is_empty()
                    || text.is_some_and(|before| self.scope.focused_text_state() != Some(before))),
                Ok(_) => Ok(false),
                Err(error) => Err(PressRefused::Other(format!(
                    "could not press {chord}: {error}"
                ))),
            }
        }

        fn identity(&mut self, element: ElementRef) -> Option<Vec<i32>> {
            self.scope.runtime_id(element)
        }

        fn is_password(&mut self, element: ElementRef) -> Option<bool> {
            self.scope.is_password(element)
        }

        fn focused_is_password(&mut self) -> Option<bool> {
            self.scope.focused_is_password()
        }
    }

    /// The tray's multi-step tasks. Kept on the worker thread between requests.
    #[derive(Default)]
    pub struct Tasks {
        asked: Asked,
        /// The local model stays loaded between tasks.
        local: Option<LocalModel>,
        /// The last request went to the planner and ran at least one step.
        planned: bool,
        /// See [`Ended::note`].
        note: Option<String>,
    }

    impl Tasks {
        /// Run a typed or spoken instruction. The fixed grammar runs it first, so a
        /// single command always runs as itself, unless it chains clauses the grammar
        /// cannot all carry out: then the planner gets the whole sentence before
        /// anything acts. When the grammar finds nothing to do and nothing ran, the
        /// planner takes over: `answer` continues the task whose
        /// question the user is answering in this window; otherwise a new task starts.
        /// `status` shows what Howl waits on, such as the local model loading.
        /// Returns the window the request ended in, its result, and whether the model
        /// asked a question.
        #[allow(clippy::too_many_arguments)]
        pub fn run(
            &mut self,
            target: &TargetWindow,
            text: &str,
            spoken: bool,
            pending: Option<&PendingClarification>,
            answer: bool,
            presenter: &mut dyn Presenter,
            ask: &mut dyn FnMut(&Question) -> Option<Answer>,
            log: &dyn Fn(Entry),
            stopped: &dyn Fn() -> bool,
            status: &dyn Fn(&str),
        ) -> (TargetWindow, StepResult, bool) {
            self.planned = false;
            self.note = None;
            let waiting = self.asked.take(target.hwnd, answer, Instant::now());
            if waiting.is_none() {
                match live::route(target, text, pending) {
                    Handler::Planner => {
                        let people = People {
                            presenter,
                            ask,
                            log,
                            stopped,
                            // `plan` asks the model it picks.
                            model_on: &|| false,
                        };
                        return self.plan(target, task(text), None, people, status);
                    }
                    Handler::Unread => return (target.clone(), unread_window(), false),
                    Handler::Grammar => {}
                }
            }
            let (window, result) = live::run_on_window(target, text, spoken, pending, presenter);
            if !takes_over(text, &result, pending, stopped()) {
                return (window, result, false);
            }
            let (task, grammar) = match waiting {
                Some(mut task) => {
                    task.instruct(text);
                    (task, None)
                }
                None => (task(text), Some(result)),
            };
            let people = People {
                presenter,
                ask,
                log,
                stopped,
                // `plan` asks the model it picks.
                model_on: &|| false,
            };
            let planned = self.plan(&window, task, grammar, people, status);
            self.planned = planned.1.executed_any;
            planned
        }

        /// Whether the last request went to the planner and ran at least one step.
        pub fn planned(&self) -> bool {
            self.planned
        }

        /// Why the last task stopped on its own, for the activity log (see [`Ended::note`]).
        pub fn take_note(&mut self) -> Option<String> {
            self.note.take()
        }

        #[allow(clippy::too_many_arguments)]
        fn plan(
            &mut self,
            target: &TargetWindow,
            mut task: PlanTask,
            grammar: Option<StepResult>,
            people: People<'_>,
            status: &dyn Fn(&str),
        ) -> (TargetWindow, StepResult, bool) {
            let not_run = |message: String| {
                let mut result = grammar.clone().unwrap_or_else(|| StepResult {
                    outcome: StepOutcome::Unmatched,
                    message: String::new(),
                    clarification: None,
                    confirmation: None,
                    executed_any: false,
                    bounds: None,
                    dialog: None,
                });
                result.message = format!("{} {message}", result.message).trim().to_owned();
                (target.clone(), result, false)
            };
            let saved_cloud = || {
                SettingsFile::default_location().map_or(Ok(ModelSettings::Off), |file| file.load())
            };
            let install = LocalInstall::default_root().map(LocalInstall::new);
            let total = system_memory().map(|memory| memory.total);
            let local = saved_local(LocalSettingsFile::default_location().as_ref(), total);
            let choice = choose(saved_cloud(), local, |spec| match &install {
                Some(install) => install.check(spec).map(drop),
                None => Err(LocalModelError::NotDownloaded {
                    item: spec.name.to_owned(),
                }),
            });
            // The settings are read again before each request, so switching the cloud
            // model off in the Models window stops a running task.
            let model_on = {
                let choice = choice.clone();
                move || choice.still_on(saved_cloud())
            };
            let mut cloud_model;
            let model: &mut dyn Model = match choice {
                Choice::None(message) => return not_run(message),
                Choice::Cloud(settings) => {
                    match models::open(&settings, CredentialStore::default()) {
                        Ok(Some(model)) => {
                            cloud_model = model;
                            &mut cloud_model
                        }
                        Ok(None) => return not_run(NEEDS_MODEL.into()),
                        Err(failure) => {
                            return not_run(format!("{} Nothing was run.", failure.message()));
                        }
                    }
                }
                Choice::Local(spec) => {
                    let Some(install) = install else {
                        return not_run(NOT_DOWNLOADED.into());
                    };
                    let config = LocalModelConfig::new(install, spec.clone());
                    if self
                        .local
                        .as_ref()
                        .is_none_or(|model| *model.config() != config)
                    {
                        self.local = Some(LocalModel::new(config));
                    }
                    let local = self.local.as_mut().expect("just set");
                    if !local.is_loaded() {
                        status(LOADING_MODEL);
                    }
                    local
                }
            };
            let Ok(scope) = WindowScope::attach(HWND(target.hwnd as *mut _), target.title.clone())
            else {
                return not_run(format!("Could not connect to \"{}\".", target.title));
            };
            let mut desk = LiveDesk {
                scope,
                desktop: NativeDesktop::new(),
            };
            let ended = run(
                &mut task,
                model,
                &mut desk,
                People {
                    presenter: people.presenter,
                    ask: people.ask,
                    log: people.log,
                    stopped: people.stopped,
                    model_on: &model_on,
                },
                &SystemClock::default(),
                VERIFY_TIMEOUT,
            );
            let window = desk.window();
            self.note = ended.note;
            if ended.asked {
                self.asked.keep(window.hwnd, task, Instant::now());
            }
            (window, ended.result, ended.asked)
        }
    }
}
