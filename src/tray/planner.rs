//! Multi-step tasks in the tray. An instruction the fixed grammar cannot run as one
//! command goes to the planner: the chosen model writes the steps, and each step runs
//! through the shared instruction loop with the same outline, stop key, safety and
//! verification as a typed command. The planner's trusted safety decides what asks;
//! a model can add a question but never remove one.

use crate::{
    activity_log::{self, Answer, Entry, Typed},
    correction::CorrectionLine,
    reply_speech,
    safety_controls::CONFIRM_TIMEOUT,
    shell::{self, Presenter, Preview, StepResult},
};
use howlpc::{
    actions::{
        contract::{Action as UiAction, ActionError, Operation, Receipt, Route},
        desktop::{Chord, DesktopError, WindowInfo},
        gesture::{Found, Gesture},
        open::{self, Opening},
    },
    brain::models::{self, ModelFailure, ModelSettings},
    commands::{
        contract::{CommandResolver, Resolution},
        guide,
        instant::{self, Instant as InstantKey},
        speech::SpeechResolver,
    },
    core::contract::{
        InstructionLoop, Operator, Planned, Proceed, Report, Resolved, Scope, Step, StepOutcome,
    },
    llm::{
        LocalModel, LocalModelError, LocalSettings, LocalSettingsFile, ModelSpec,
        server::{LocalGuard, SharedModel},
    },
    planner::{
        ActState, Action, Aim, AimEnd, Approval, ApprovalRequest, Approver, Boundaries, Clock,
        Control, Evidence, Execution, Executor, Image, Impact, Inbox, Limits, Model, ModelError,
        Observer, Op, Outcome, Point, Pointer, Prompt, Snapshot as Table, StepState, Stuck, Task,
        safety::{self, Slot},
    },
    safety::{
        FixedPolicy,
        contract::{Impact as ProductImpact, Proposal},
        secret_field, typing_into,
    },
    skills::{
        record::Executed,
        replay::{classify_press, stricter},
        session::Rest,
        task::{AppRef, WindowView},
    },
    uia::contract::{
        Bounds, Element, ElementRef, Role, Snapshot, TreeQuality, UiEvent, UiEvents, UiReader,
    },
    verification::{EventVerifier, contract::Verification},
    vision::{self, Area, Frame, View},
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    time::{Duration, Instant},
};

/// Shown while the local model starts or reloads after an idle unload.
const LOADING_MODEL: &str = "Loading the local model...";

/// Shown after a copy wrote the picture: it replaced whatever was on the clipboard.
const COPIED: &str = "Howl put a picture on your clipboard.";

/// The local model, started and holding its system prompt, so that loading it counts
/// toward no task's time limit. `status` says when the task waits for it. A load that
/// fails, or a stop while waiting, comes back as a model that only gives that error,
/// so the task reports it with the steps it has already done.
fn ready_local<'a>(
    shared: &'a SharedModel,
    wanted: LocalModel,
    stopped: &dyn Fn() -> bool,
    status: &dyn Fn(&str),
) -> Result<LocalGuard<'a>, Unready> {
    let waiting = || status(LOADING_MODEL);
    let Some(mut local) = shared.lock(wanted, stopped, &waiting) else {
        return Err(Unready(ModelError::not_sent()));
    };
    if !local.is_loaded() {
        status(LOADING_MODEL);
    }
    match local.warm(&mut || !stopped()) {
        Ok(_) => Ok(local),
        Err(error) => Err(Unready(error.into())),
    }
}

/// A task's window attached again, or `None` when it could not be because it closed
/// after the user pressed Stop: the task then ends as stopped, with the steps already
/// done. Any other failure to attach is the error.
fn reattached<S, E>(attached: Result<S, E>, stopped: &dyn Fn() -> bool) -> Result<Option<S>, E> {
    match attached {
        Ok(scope) => Ok(Some(scope)),
        Err(_) if stopped() => Ok(None),
        Err(error) => Err(error),
    }
}

/// A local model that could not be readied: every reply is its error.
struct Unready(ModelError);

impl Model for Unready {
    fn follows_grammar(&self) -> bool {
        true
    }

    fn reply<'a>(
        &'a mut self,
        _: &Prompt,
    ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
        Box::new(std::iter::once(Err(self.0.clone())))
    }
}

/// Shown when no model is on, after what the grammar said.
pub const NEEDS_MODEL: &str = "A multi-step task needs a model. Switch on a cloud model in model settings, or turn on the local model, then try again.";
/// Shown when no app window is in front and no model is on to open one.
const NO_WINDOW: &str = "No app window is in front. Open the app you want Howl to use, then try again, or switch on a model in model settings so Howl can open it for you.";
pub(crate) const NOT_DOWNLOADED: &str = "A multi-step task needs a model. The local model is on but not downloaded yet: download it in model settings, or switch on a cloud model.";
const STOPPED_BY_USER: &str = "the user stopped the task";
/// Why an app Howl asked about, after seeing what it starts, did not open.
const DECLINED_BY_USER: &str = "the user said no to what this opens";
/// Said after why a task could not start.
const NOTHING_RUN: &str = "Nothing was run.";
/// Why a step the user chose Skip for, when it was shown in preview, did not run.
const SKIPPED_BY_USER: &str = "the user chose Skip in preview, so this step did not run";
/// Shown when the cloud model a task uses was switched off while the task ran.
const MODEL_OFF: &str =
    "The cloud model was switched off, so the task stopped. Nothing more was sent.";
const SUMMARY_LIMIT: usize = 120;
const TYPE_ANSWER: &str = "Type your answer to continue.";
/// What the planner is told when a step needed the user's screen and did not run.
const NEEDS_SCREEN: &str = "the step needs the pointer, keyboard or focus, so it did not run";
/// A table with fewer controls than this shows the model too little of the window, so a
/// model that sees gets a screenshot too.
const THIN_TABLE: usize = 4;
/// The client-area pixels around a point that must look as in the screenshot when a
/// point action is sent.
const NEAR_POINT: (u32, u32) = (240, 120);
/// Half the side of the outline shown around a point before a point action.
const POINT_OUTLINE: i32 = 12;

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
        Err(failure) => return Choice::None(format!("{} {NOTHING_RUN}", failure.message())),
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
    /// What opening an app, folder, file, link or mail draft comes to, as
    /// [`howlpc::actions::open::resolve`] reads it, launching nothing yet.
    fn opening(&mut self, app: &str) -> Result<Opening, String>;
    /// Carry out what opening `app` came to. On success the scope is the window it
    /// opened, or the window it ended in, which is returned when there is one; `true`
    /// when that window was seen.
    fn open(
        &mut self,
        app: &str,
        opening: &Opening,
    ) -> Result<(bool, Option<WindowView>), Unopened>;
    /// Bring the open window `window` names (see [`howlpc::actions::open::running`]) to
    /// the front, launching nothing. On success the scope is that window. Returns `true`
    /// once it is in front, and its program's image name for the activity log.
    fn switch(&mut self, window: &str) -> Result<(bool, String), String>;
    /// Whether `program` is a file only an administrator could have put in place, as
    /// the PC itself says (see [`howlpc::actions::NativeDesktop::protected`]).
    fn protected(&self, program: &str) -> bool;
    /// The open app windows, front first, named as [`open::selectors`] names them.
    fn windows(&mut self) -> Vec<String>;
    /// Whether an app window is in front for the desk to act in.
    fn window_in_front(&self) -> bool;
    /// The scope's window as the desktop lists it, with its handle, when it can be read.
    /// It need not be the window in front.
    fn scope_window(&mut self) -> Option<(WindowView, usize)>;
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
    /// Whether the desk may take the user's screen: open or switch windows, press
    /// keys, move the pointer or write the clipboard. A background job's desk may not,
    /// so such a step pauses the job before any other check, the launch question and
    /// the password guard included, can end it another way.
    fn takes_screen(&self) -> bool {
        true
    }

    /// A capture of the scope window's client area, kept in memory, for a model that
    /// sees. The desk refuses while a password field has, or may have, the keyboard
    /// focus, and for a window that asks not to be captured.
    fn capture(&mut self) -> Result<Frame, String> {
        Err("Howl cannot capture this window".into())
    }

    /// What is at client-area pixel `at` of the scope window, read now. Refused when the
    /// client area is no longer `size`, the size it had in the screenshot, or when
    /// another window covers the point.
    fn spot(&mut self, _at: Point, _size: (u32, u32)) -> Result<Spot, String> {
        Err("Howl cannot point in this window".into())
    }

    /// The text Windows' own OCR, on this PC, reads in a small area around client-area
    /// pixel `at` of the scope window, empty where there is none; `None` when it cannot
    /// read there.
    fn text_at(&mut self, _at: Point) -> Option<String> {
        None
    }

    /// Play `pointer` at client-area pixel `at`; a drag's end is a client-area pixel
    /// too. Immediately before sending, after bringing the window to the front, the
    /// desk looks again and refuses when the window around a point no longer looks as
    /// in `chosen`, the capture the point was chosen on, or what is at each point is no
    /// longer as in `spots`. Every button it presses is released on every path, `stop`
    /// included. What it was seen to do when the window's pixels changed afterwards.
    fn point(
        &mut self,
        _at: Point,
        _pointer: Pointer,
        _size: (u32, u32),
        _spots: &[Spot],
        _chosen: &Frame,
        _stop: &dyn Fn() -> bool,
    ) -> Result<Option<PointEffect>, String> {
        Err("Howl cannot point in this window".into())
    }

    /// Put `picture` on the clipboard as a picture, replacing what was there. Only a
    /// copy the user asked for reaches here.
    fn copy_picture(&mut self, _picture: &Frame) -> Result<(), String> {
        Err("Howl cannot copy from this window".into())
    }
}

/// Why opening an app, folder, file, link or mail draft did not end in a window to act in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unopened {
    /// Nothing was started.
    Refused(String),
    /// It was started, but its window was not found or could not be read.
    NoWindow(String),
}

impl Unopened {
    pub fn message(self) -> String {
        match self {
            Unopened::Refused(message) | Unopened::NoWindow(message) => message,
        }
    }
}

/// What a point action was seen to do: the window right before the press, once the
/// pointer rested on its start (for a hover, before the pointer moved), and once the
/// change it made settled.
pub struct PointEffect {
    before: Frame,
    after: Frame,
}

/// A point of the scope window as the desk read it: where it is on screen, in physical
/// pixels, and the element UI Automation finds there, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spot {
    pub screen: (i32, i32),
    pub found: Option<Found>,
}

/// The desk's scope while no app window is in front: it shows no controls and acts on
/// nothing, so the model's first move is to open an app or ask which one.
pub struct NoWindow;

impl UiReader for NoWindow {
    fn snapshot(&mut self) -> Snapshot {
        Snapshot {
            version: 0,
            quality: TreeQuality::Usable,
            elements: Vec::new(),
        }
    }
}

impl UiEvents for NoWindow {
    fn discard_pending(&mut self) {}

    fn next_event(&mut self, _timeout: Duration) -> Option<UiEvent> {
        None
    }
}

impl Scope for NoWindow {
    fn execute(&mut self, _action: &UiAction, _route: Route) -> Result<Receipt, ActionError> {
        Err(ActionError::Unavailable)
    }

    fn title(&mut self) -> Option<String> {
        Some("No app window is in front.".into())
    }
}

/// Why a key press did not complete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PressRefused {
    /// The chord would type or paste into a password field. Nothing was sent.
    Password,
    /// Nothing was sent.
    Other(String),
    /// Sending began but did not finish, so some of the keys may have arrived.
    Interrupted(String),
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
    /// An administrator control, by its name and as the activity log names it.
    Blocked {
        name: String,
        logged: String,
    },
    Password,
    ModelOff,
    /// The step, described as the activity log names it, needs the pointer, keyboard,
    /// focus or clipboard, which this task may not take.
    NeedsScreen(String),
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

/// How a saved task reopens what `app` opened: through the shell route it took, or by
/// the name, which a replay resolves the same way.
fn saved_route(app: &str, opening: &Opening) -> AppRef {
    match opening {
        Opening::Launch {
            app: howlpc::actions::desktop::AppSpec::Shell { target, .. },
            ..
        } => AppRef::Shell {
            target: target.clone(),
            program: None,
        },
        _ => AppRef::Name(app.to_owned()),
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
        Impact::Move => ProductImpact::Move,
        Impact::Unknown => ProductImpact::Unknown,
        Impact::Unrequested => ProductImpact::Unknown,
    }
}

/// Whether the window, once the pointer rests on a point action's start, still reads as
/// in `chosen`, the capture the action was chosen on, near each of `points`: the same
/// shapes there, and the same pixels or the same words as OCR (`read`) reads them in
/// both, as under a hover tint. A pointer that reveals something, such as a hover that
/// paints a new label or icon, however small, changes the shapes; the same words, or
/// none, never make up for that. What flickers on its own before the pointer moves,
/// marked in `flickers` (see [`vision::mark_flicker`]), such as a blinking caret,
/// changes no shape.
#[cfg(any(windows, test))]
fn reads_the_same(
    chosen: &Frame,
    rested: &Frame,
    flickers: &[bool],
    points: &[(u32, u32)],
    mut read: impl FnMut(&Frame, (u32, u32)) -> Option<String>,
) -> bool {
    let words = |text: String| -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    points.iter().all(|&point| {
        !vision::restructured_near(chosen, rested, flickers, &[point], NEAR_POINT)
            && (!vision::changed_near(chosen, rested, &[point], NEAR_POINT)
                || matches!(
                    (read(chosen, point).map(words), read(rested, point).map(words)),
                    (Some(before), Some(after)) if before == after
                ))
    })
}

/// Whether UI Automation found the same element at both spots: by its runtime id when
/// both have one, otherwise by all it read.
fn same_element(first: &Spot, second: &Spot) -> bool {
    match (&first.found, &second.found) {
        (Some(a), Some(b)) => match (&a.identity, &b.identity) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        },
        _ => false,
    }
}

fn planner_impact(impact: ProductImpact) -> Impact {
    match impact {
        ProductImpact::Routine => Impact::Routine,
        ProductImpact::Send => Impact::Send,
        ProductImpact::Delete => Impact::Delete,
        ProductImpact::Pay => Impact::Pay,
        ProductImpact::Install => Impact::Install,
        ProductImpact::Move => Impact::Move,
        ProductImpact::Permissions | ProductImpact::AdminOrUac => Impact::Permissions,
        ProductImpact::Unknown => Impact::Unknown,
    }
}

/// The instruction loop's operation for a control action; `None` for a key press or
/// opening an app, which run outside the loop.
fn loop_operation(op: &Op) -> Option<Operation> {
    match op {
        Op::Click { .. } => Some(Operation::Invoke),
        Op::Double { .. } => Some(Operation::DoubleClick),
        Op::Focus { .. } => Some(Operation::Focus),
        Op::Type { text, .. } => Some(Operation::SetValue(text.clone())),
        Op::Toggle { .. } => Some(Operation::Toggle),
        Op::Scroll { lines, .. } => Some(Operation::Scroll { lines: *lines }),
        Op::Select { .. } => Some(Operation::Select),
        Op::Open { .. }
        | Op::Switch { .. }
        | Op::Press { .. }
        | Op::Wait { .. }
        | Op::Drag { .. }
        | Op::Point { .. }
        | Op::Inspect { .. }
        | Op::Copy { .. } => None,
    }
}

/// `element` named for the activity log as [`log_control`] names it, judged against
/// `words`, the user's own instructions: Howl's description always quotes the name, so
/// it cannot show whether the user said it. Text in `typed`, which the task typed
/// before, is left out of it.
fn log_target(element: &Element, op: &Op, words: &str, typed: &Typed, seen: &[String]) -> String {
    let operation = loop_operation(op);
    log_label(log_control(
        &element.name,
        element.role,
        operation.as_ref(),
        typed,
        words,
        seen,
    ))
}

/// A control's name as [`activity_log::control_text`] writes it, or as "a window" when
/// the name, as it is or as written, repeats or holds a window title in `seen`, as
/// [`activity_log::names_a_window`] judges it.
fn log_control(
    name: &str,
    role: Role,
    operation: Option<&Operation>,
    typed: &Typed,
    words: &str,
    seen: &[String],
) -> String {
    if activity_log::names_a_window(seen, name) {
        return activity_log::window_label(None, typed);
    }
    unless_a_window(
        activity_log::control_text(name, role, operation, typed, words),
        typed,
        seen,
    )
}

/// `label` as the activity log may hold it: "a window" when it repeats or holds a window
/// title in `seen`.
fn unless_a_window(label: String, typed: &Typed, seen: &[String]) -> String {
    if activity_log::names_a_window(seen, &label) {
        activity_log::window_label(None, typed)
    } else {
        label
    }
}

/// A control's name as [`log_control`] wrote it, quoted as [`safety::describe`] quotes a
/// name unless it is a kind such as "edit box" or "a window".
fn log_label(label: String) -> String {
    match label.as_str() {
        "edit box" | "document" | "control" | "a window" => label,
        _ => safety::quote(&label, 60),
    }
}

/// The latest table the planner was given and the loop's snapshot it was read from.
#[derive(Clone)]
struct Read {
    version: u64,
    snapshot: Snapshot,
    refs: HashMap<u32, ElementRef>,
    /// The table the planner was given from it.
    table: Table,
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
    /// Where the last point action was aimed, for the planner's queue.
    aimed: Option<Aim>,
    /// The window and end of every point action this task aimed, as in [`Aim`].
    pointed: Vec<(Option<u64>, Point)>,
    /// The window the latest app launch produced, for the step hook.
    launched: Option<WindowView>,
    /// How the last open was resolved, as a saved task reopens it, and the class its
    /// launch was judged at.
    opened: Option<(AppRef, Impact)>,
    halt: Option<Halt>,
    timeout: Duration,
    /// The user's own instructions, which alone show whether they named a control.
    words: String,
    /// The text the task has typed so far.
    typed: Typed,
    /// The program of the window the last switch went to, which the activity log names
    /// it by.
    switched: Option<String>,
    /// An open whose name is an open window's title, or came to an open window, and that
    /// window's program when it was found, which the activity log names it by.
    opens_window: Option<(String, Option<String>)>,
    /// The window titles the model was last shown, which an open may name.
    shown_windows: Vec<String>,
    /// Every window title the task listed or read, in this run and the task's earlier
    /// ones, which the activity log never names an open by.
    seen_windows: Vec<String>,
    /// Text is typed in front, key by key: the user turned on Drive mode, and the task
    /// is not finishing a saved task's replay, which never drives.
    drive: bool,
    /// The line the task's corrections come on, read before an outlined action runs:
    /// a correction given while it was outlined replaces it.
    corrections: CorrectionLine,
    /// The outline that just ran was given up for a correction, not stopped by the
    /// user: the action stays queued for the model's next turn.
    corrected: Cell<bool>,
    seeing: Seeing,
}

/// What the model has been shown of the window's pixels. Only a model that sees images
/// is ever asked to look.
#[derive(Default)]
struct Seeing {
    /// The model asked to see this window on the next turn, with the client area to
    /// show enlarged, if any.
    asked: Option<(Option<u64>, Option<Area>)>,
    /// The latest screenshot taken for a prompt.
    taken: Option<Shot>,
    /// The screenshot the latest request sent: points refer to it.
    sent: Option<Shot>,
}

/// A screenshot as taken: how it maps to the window, the window, and its pixels.
struct Shot {
    view: View,
    window: Option<u64>,
    frame: Frame,
}

impl State<'_, '_> {
    fn stopped(&self) -> bool {
        (self.people.stopped)()
    }

    /// The control with `id` in the latest read.
    fn element_of(&self, id: u32) -> Option<&Element> {
        let read = self.last.as_ref()?;
        let reference = read.refs.get(&id)?;
        read.snapshot
            .elements
            .iter()
            .find(|element| element.reference == *reference)
    }

    /// The control `op` acts on in the latest read.
    fn element(&self, op: &Op) -> Option<&Element> {
        self.element_of(op.control()?)
    }

    /// Whether `app` repeats, or starts, a window title the task listed or read.
    fn quotes_a_window(&self, app: &str) -> bool {
        self.seen_windows
            .iter()
            .any(|caption| open::quotes_caption(app, caption))
    }

    /// Whether `text` repeats or holds a window title the task listed or read, as
    /// [`activity_log::names_a_window`] judges it.
    fn names_a_window(&self, text: &str) -> bool {
        activity_log::names_a_window(&self.seen_windows, text)
    }

    /// A control's name as [`log_control`] names it in this task.
    fn log_control(&self, name: &str, role: Role, operation: Option<&Operation>) -> String {
        log_control(
            name,
            role,
            operation,
            &self.typed,
            &self.words,
            &self.seen_windows,
        )
    }

    fn saw_windows<'a>(&mut self, titles: impl IntoIterator<Item = &'a String>) {
        for title in titles {
            if !self.seen_windows.contains(title) {
                self.seen_windows.push(title.clone());
            }
        }
    }

    /// The activity log's instruction, control and action for `op`. The instruction is
    /// worded as [`safety::describe`] words it on the latest table, with each part that
    /// is not Howl's own wording written for the log in its own place: text to type and
    /// a character key hidden, a control named as [`log_target`] names it, an option or
    /// app without the text the task typed, this step's included, and the window as
    /// "a window", never by its title. An open or switch to a window, or an open that
    /// repeats a title the model was shown, names the window by its program or as
    /// "a window". Nothing else is searched.
    fn log_words(&self, op: &Op) -> (String, String, String) {
        let mut typed = self.typed.clone();
        typed.note(loop_operation(op).as_ref());
        let to_window = match op {
            Op::Switch { .. } => Some(("Switch to", self.switched.as_deref())),
            Op::Open { app } => self
                .opens_window
                .as_ref()
                .filter(|(opened, _)| opened == app)
                .map(|(_, program)| ("Open", program.as_deref()))
                .or_else(|| self.quotes_a_window(app).then_some(("Open", None))),
            _ => None,
        };
        if let Some((verb, program)) = to_window {
            let window = activity_log::window_label(program, &typed);
            return (
                format!("{verb} {window}"),
                "-".to_owned(),
                format!("{} {window}", verb.to_lowercase()),
            );
        }
        let target = |id| {
            self.element_of(id).map_or_else(
                || "control".to_owned(),
                |element| log_target(element, op, &self.words, &self.typed, &self.seen_windows),
            )
        };
        let instruction = match &self.last {
            None => activity_log::HIDDEN_INSTRUCTION.to_owned(),
            Some(read) => safety::describe_with(op, &read.table, &|slot| match slot {
                Slot::Text(_) => safety::quote(activity_log::HIDDEN_TEXT, 80),
                Slot::Keys(keys) if activity_log::types_a_character(keys) => {
                    activity_log::HIDDEN_TEXT.to_owned()
                }
                Slot::Keys(keys) => keys.to_owned(),
                Slot::Control(row) => target(row.id),
                Slot::Option(option)
                    if self.element(op).is_some_and(|element| {
                        option.trim().eq_ignore_ascii_case(element.name.trim())
                    }) =>
                {
                    op.control().map_or_else(|| "control".to_owned(), target)
                }
                Slot::Window(_) => activity_log::window_label(None, &typed),
                Slot::Option(text) | Slot::Label(text) if self.names_a_window(text) => {
                    activity_log::window_label(None, &typed)
                }
                Slot::App(text) => safety::quote(&typed.hide(text), 60),
                Slot::Option(text) | Slot::Label(text) => safety::quote(&typed.hide(text), 60),
            }),
        };
        let action = match (op, loop_operation(op)) {
            (_, Some(operation)) => activity_log::action_text(&operation),
            (Op::Press { keys, .. }, None) if activity_log::types_a_character(keys) => {
                activity_log::CHARACTER_KEY.to_owned()
            }
            (Op::Press { keys, .. }, None) => format!("press {keys}"),
            (Op::Wait { ms }, None) => format!("wait {ms} ms"),
            (Op::Copy { .. }, None) => "picture of a screen area".to_owned(),
            (Op::Open { app }, None) => format!("open {}", typed.hide(app)),
            (Op::Point { at, .. }, None) => format!("{} at {},{}", op.verb(), at.x, at.y),
            (_, None) => op.verb().to_owned(),
        };
        let control = self.control_name(op).unwrap_or_else(|| "-".to_owned());
        (instruction, control, action)
    }

    /// The controls `op` acts on in the latest read, named for the activity log as
    /// [`activity_log::control_text`] names them against the user's own words: one
    /// control, or for a drag both, as "Report.txt onto Archive".
    fn control_name(&self, op: &Op) -> Option<String> {
        let operation = loop_operation(op);
        let controls = op
            .controls()
            .into_iter()
            .map(|control| {
                self.element_of(control)
                    .map(|element| (element.name.as_str(), element.role))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(self.log_controls(&controls, operation.as_ref()))
    }

    /// `controls`, by name and role, named for the activity log as [`log_control`] names
    /// each and joined as "Report.txt onto Archive", or as "a window" when they repeat or
    /// hold a window title the task saw, as they are or joined as written.
    fn log_controls(&self, controls: &[(&str, Role)], operation: Option<&Operation>) -> String {
        let names: Vec<&str> = controls.iter().map(|(name, _)| *name).collect();
        if self.names_a_window(&names.join(" onto ")) {
            return activity_log::window_label(None, &self.typed);
        }
        let labels: Vec<String> = controls
            .iter()
            .map(|(name, role)| self.log_control(name, *role, operation))
            .collect();
        unless_a_window(labels.join(" onto "), &self.typed, &self.seen_windows)
    }

    /// Write the user's answer about `op` to the activity log.
    /// Ask before opening `app` when what it resolved to starts something the name alone
    /// did not show, such as an installer behind a Start menu entry. `true` when the
    /// user approved; otherwise the task halts, as after any declined step.
    fn confirm_launch(&mut self, op: &Op, app: &str, impact: Impact) -> bool {
        if self.stopped() {
            return false;
        }
        let description = format!("Open {}", safety::quote(app, 60));
        let answer = (self.people.ask)(&Question {
            description: description.clone(),
            reason: impact.reason(),
            model_note: None,
        });
        // Stop logs its own line where it closed the question.
        if let Some(answer) = answer.filter(|answer| *answer != Answer::Stopped) {
            self.log_answer(op, answer);
        }
        match answer {
            Some(Answer::Approved) => return true,
            Some(Answer::TimedOut) => self.halt = Some(Halt::NoAnswer(description)),
            Some(Answer::Declined | Answer::Stopped) | None => {
                self.halt = Some(Halt::Declined(description));
            }
        }
        false
    }

    /// Note what an open comes to, so the activity log names an open window by its
    /// program, or as "a window" when it was not found, never by the title the model
    /// chose. What was noted before a question stands if the window has closed since.
    fn note_opening(&mut self, app: &str, opening: Option<&Opening>) {
        let caption = self
            .shown_windows
            .iter()
            .any(|shown| open::is_shown(app, shown));
        let noted = match opening {
            Some(Opening::Switch(window)) => Some((app.to_owned(), Some(window.process.clone()))),
            _ if caption => Some((app.to_owned(), None)),
            _ => None,
        };
        let earlier = self
            .opens_window
            .take()
            .filter(|(opened, program)| opened == app && program.is_some());
        self.opens_window = match (noted, earlier) {
            (Some((_, None)) | None, Some(earlier)) => Some(earlier),
            (noted, _) => noted,
        };
    }

    fn log_answer(&self, op: &Op, answer: Answer) {
        let (instruction, control, action) = self.log_words(op);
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
        self.saw_windows([&window]);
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
        let table = Table {
            version: self.version,
            window,
            window_id,
            controls,
            focus: None,
        };
        self.last = Some(Read {
            version: self.version,
            snapshot,
            refs,
            table: table.clone(),
        });
        table
    }

    /// Show a window-level action for the outline's second, or until the user picks Go
    /// or Skip in preview.
    fn show(&mut self, text: String) -> Proceed {
        self.show_at(text, None, false)
    }

    /// Show what an action left behind, once it ran. Unlike [`Self::show`], a
    /// correction given while it is up does not make the action one that did not run:
    /// the action already happened, and the correction is for the steps after it.
    fn notice(&mut self, text: String) {
        let text = format!("{}: {text}", self.progress);
        self.people.presenter.about_to_act(&Preview {
            text,
            bounds: None,
            approved: false,
        });
    }

    /// [`Self::show`], outlining `bounds` on screen.
    fn show_at(&mut self, text: String, bounds: Option<Bounds>, approved: bool) -> Proceed {
        let text = format!("{}: {text}", self.progress);
        if self.stopped() {
            return Proceed::Stop;
        }
        let shown = self.people.presenter.about_to_act(&Preview {
            text,
            bounds,
            approved,
        });
        // The user may have paused while it was outlined to correct it: the action
        // then waits for the model's next turn instead of running on the old plan.
        if shown == Proceed::Act && self.corrections.waiting() {
            self.corrected.set(true);
            return Proceed::Stop;
        }
        shown
    }

    /// A screenshot of the window for this turn's prompt, while the cloud model is on:
    /// when the table shows the model too little, or once, in the window it asked in,
    /// when the model asked to see it or a part of it. None when the desk refuses to
    /// capture, such as while a password field has the focus.
    fn look(&mut self) -> Option<Image> {
        let asked = self.seeing.asked.take();
        self.seeing.taken = None;
        if !(self.people.model_on)() {
            return None;
        }
        let read = self.last.as_ref()?;
        let window = read.table.window_id;
        let (wanted, zoom) = match asked {
            Some((asked_in, zoom)) if asked_in == window => (true, zoom),
            _ => (false, None),
        };
        let thin =
            read.snapshot.quality != TreeQuality::Usable || read.table.controls.len() < THIN_TABLE;
        if !(thin || wanted) {
            return None;
        }
        let frame = self.desk.capture().ok()?;
        let (view, picture) = vision::picture(&frame, zoom)?;
        let image = Image {
            png: vision::png(&picture),
            width: view.width,
            height: view.height,
            zoomed: zoom.is_some(),
        };
        self.seeing.taken = Some(Shot {
            view,
            window,
            frame,
        });
        Some(image)
    }

    /// Show the model the window next turn, or that part of this turn's screenshot.
    /// Refused when Howl cannot capture the window now; it counts once the screenshot is
    /// shown.
    fn inspect(&mut self, area: Option<Area>, table: &Table) -> Execution {
        let zoom = match area {
            None => None,
            Some(area) => match self
                .seeing
                .sent
                .as_ref()
                .and_then(|shot| shot.view.area_to_window(area))
            {
                Some(zoom) => Some(zoom),
                None => {
                    return Execution::Failed("the box is not in this turn's screenshot".into());
                }
            },
        };
        if let Err(problem) = self.desk.capture() {
            return Execution::Failed(format!("Howl cannot show the window: {problem}"));
        }
        // Confirmed only once the next turn shows the screenshot to the model.
        self.seeing.asked = Some((table.window_id, zoom));
        Execution::Performed
    }

    /// Ask the user about a point action Howl found to be `impact`. False, with the
    /// reason the task halts, unless they said yes.
    fn ask_point(&mut self, action: &Action, table: &Table, impact: Impact) -> bool {
        let description = safety::describe(action, table);
        if self.stopped() {
            return false;
        }
        let answer = (self.people.ask)(&Question {
            description: description.clone(),
            reason: impact.reason(),
            model_note: action.confirm.clone(),
        });
        if let Some(answer) = answer.filter(|answer| *answer != Answer::Stopped) {
            self.log_answer(&action.op, answer);
        }
        match answer {
            Some(Answer::Approved) => return true,
            Some(Answer::TimedOut) => self.halt = Some(Halt::NoAnswer(description)),
            Some(Answer::Declined | Answer::Stopped) | None => {
                self.halt = Some(Halt::Declined(description));
            }
        }
        false
    }

    /// The window as it is now, captured, when it is the window of the model's last
    /// screenshot and still shows what that showed; otherwise why `act` cannot run on
    /// it. Point actions and copy both check this before they act.
    fn unchanged_since_looked(&mut self, table: &Table, act: &str) -> Result<Frame, String> {
        let window = match self.seeing.sent.as_ref() {
            Some(shot) => shot.window,
            None => {
                return Err(format!(
                    "no screenshot was sent, so there is nothing to {act}"
                ));
            }
        };
        if window != table.window_id {
            return Err("the window changed since the screenshot".into());
        }
        let now = self.desk.capture()?;
        if self
            .seeing
            .sent
            .as_ref()
            .is_none_or(|shot| vision::changed(&shot.frame, &now))
        {
            return Err(format!(
                "the window changed since the screenshot; {act} again into the next one"
            ));
        }
        Ok(now)
    }

    /// Play a point action at the pixels of the screenshot the model was sent, while the
    /// window still shows what it showed. Howl reads what is at each point now and
    /// judges by that, never by an older read or the model's label alone, which can
    /// only add a question: a named element gets every rule a click on it gets, an
    /// unnamed area, such as a canvas, by the text Windows' OCR reads around the point,
    /// and a drag between two distinct elements asks as a move, onto a bin as a delete.
    /// The desk looks again right before sending. The action counts as seen only when
    /// the window's pixels changed.
    fn run_pointer(
        &mut self,
        action: &Action,
        table: &Table,
        approved: Option<Impact>,
    ) -> Execution {
        let Op::Point { at, pointer, what } = &action.op else {
            return Execution::Failed("not a point action".into());
        };
        let Some((view, window)) = self
            .seeing
            .sent
            .as_ref()
            .map(|shot| (shot.view, shot.window))
        else {
            return Execution::Failed(
                "no screenshot was sent, so there is nothing to point into".into(),
            );
        };
        let client = |point: Point| {
            view.to_window(point.x, point.y)
                .map(|(x, y)| Point { x, y })
        };
        let outside = || Execution::Failed("the point is outside the screenshot".into());
        let Some(from) = client(*at) else {
            return outside();
        };
        let (pointer, ends) = match pointer {
            Pointer::Drag(to) => match client(*to) {
                Some(to) => (Pointer::Drag(to), vec![from, to]),
                None => return outside(),
            },
            other => (*other, vec![from]),
        };
        if let Err(problem) = self.unchanged_since_looked(table, "point") {
            return Execution::Failed(problem);
        }
        let mut spots = Vec::new();
        for end in &ends {
            match self.desk.spot(*end, view.window) {
                Ok(spot) => spots.push(spot),
                Err(problem) => return Execution::Failed(problem),
            }
        }
        self.aimed = Some(Aim {
            window,
            ends: ends
                .iter()
                .zip(&spots)
                .map(|(end, spot)| AimEnd {
                    at: *end,
                    element: spot.found.as_ref().and_then(|found| found.identity.clone()),
                    click_target: spot.found.as_ref().is_some_and(|found| found.click_target),
                })
                .collect(),
            changed: Vec::new(),
        });
        let earlier = self.pointed.clone();
        self.pointed.extend(ends.iter().map(|end| (window, *end)));
        let password = |spot: &Spot| spot.found.as_ref().and_then(|found| found.password);
        if let Pointer::Drag(_) = pointer
            && (password(&spots[0]) == Some(true) || password(&spots[1]) != Some(false))
        {
            self.halt = Some(Halt::Password);
            return Execution::Failed(secret_field::PASSWORD_REFUSAL.into());
        }
        let activates = !matches!(pointer, Pointer::Hover | Pointer::Scroll(_));
        let control = |name: String, role: &str| Control {
            id: 0,
            role: role.into(),
            name,
            value: String::new(),
            enabled: true,
        };
        // What Howl reads at each end: the element's own name, unless it is no click
        // target and named only as its window is, and the text OCR reads around the
        // point, as a harmless name can sit on a painted Send.
        let mut read: Vec<Vec<Control>> = Vec::new();
        let mut named_onto: Vec<Control> = Vec::new();
        let mut unread = false;
        for (end, spot) in ends.iter().zip(&spots) {
            if !activates {
                break;
            }
            let found = spot.found.as_ref();
            let named = found.filter(|found| {
                let name = found.name.trim();
                !name.is_empty() && (found.click_target || name != table.window.trim())
            });
            let mut here: Vec<Control> = named
                .map(|found| control(found.name.clone(), role_name(found.role)))
                .into_iter()
                .collect();
            if !read.is_empty() {
                named_onto.clone_from(&here);
            }
            match self.desk.text_at(*end) {
                Some(text) => here.push(control(text, "text")),
                None => unread = true,
            }
            read.push(here);
        }
        let hits: Vec<Control> = read.iter().flatten().cloned().collect();
        if let Some(name) = safety::point_blocked(what, &hits) {
            let name = name.to_owned();
            let logged = log_label(self.log_control(&name, Role::Other, None));
            self.halt = Some(Halt::Blocked { name, logged });
            return Execution::Failed("Howl never runs administrator actions".into());
        }
        let between = matches!(pointer, Pointer::Drag(_)) && !same_element(&spots[0], &spots[1]);
        // The element UI Automation finds at the drop decides whether it moves or deletes
        // what is dropped; a bin OCR reads near it can only add the delete.
        let mut impacts = safety::point_impacts(pointer, what, &hits, &named_onto, between, table);
        let bin_read = read
            .get(1)
            .is_some_and(|onto| onto.iter().any(|read| safety::drops_into_bin(&read.name)));
        for (asks, impact) in [(bin_read, Impact::Delete), (unread, Impact::Unknown)] {
            if asks && !impacts.contains(&impact) {
                impacts.push(impact);
            }
        }
        let mut approved_any = approved.is_some();
        for impact in impacts {
            if Some(impact) == approved {
                continue;
            }
            if !self.ask_point(action, table, impact) {
                return Execution::Failed("the user declined this action".into());
            }
            approved_any = true;
        }
        let approved = approved_any;
        let (instruction, _, words) = self.log_words(&action.op);
        let found: Vec<(&str, Role)> = spots
            .iter()
            .filter_map(|spot| spot.found.as_ref())
            .filter(|found| !found.name.trim().is_empty())
            .map(|found| (found.name.as_str(), found.role))
            .collect();
        let control = self.log_controls(&found, None);
        let control = if found.is_empty() {
            "-".to_owned()
        } else {
            control
        };
        let log = |state: &Self, outcome| {
            (state.people.log)(Entry::window_step(
                instruction.clone(),
                control.clone(),
                words.clone(),
                outcome,
                approved,
            ));
        };
        let (x, y) = spots[0].screen;
        let bounds = Bounds {
            left: x - POINT_OUTLINE,
            top: y - POINT_OUTLINE,
            right: x + POINT_OUTLINE,
            bottom: y + POINT_OUTLINE,
        };
        match self.show_at(safety::describe(action, table), Some(bounds), approved) {
            Proceed::Act => {}
            Proceed::Skip => {
                log(self, StepOutcome::Skipped);
                return Execution::Failed(SKIPPED_BY_USER.into());
            }
            Proceed::Stop => {
                log(self, StepOutcome::Stopped);
                return Execution::Failed(STOPPED_BY_USER.into());
            }
        }
        let stopped = self.people.stopped;
        let Some(shot) = self.seeing.sent.as_ref() else {
            return Execution::Failed("the screenshot is gone".into());
        };
        let played = self
            .desk
            .point(from, pointer, view.window, &spots, &shot.frame, stopped);
        if pointer != Pointer::Hover {
            self.typed.note(None);
        }
        match played {
            Ok(effect) => {
                let changed = effect.is_some();
                if let (Some(effect), Some(aimed)) = (effect, self.aimed.as_mut()) {
                    aimed.changed = earlier
                        .iter()
                        .filter(|(earlier, at)| {
                            *earlier == window
                                && vision::changed_at(&effect.before, &effect.after, (at.x, at.y))
                        })
                        .map(|(_, at)| *at)
                        .collect();
                }
                log(
                    self,
                    StepOutcome::Completed(if changed {
                        Verification::Verified
                    } else {
                        Verification::Unknown
                    }),
                );
                self.seen =
                    changed.then(|| format!("the window changed after the {}", action.op.verb()));
                Execution::Performed
            }
            Err(problem) => {
                log(self, StepOutcome::ActionFailed(ActionError::Unavailable));
                Execution::Failed(problem)
            }
        }
    }

    fn execute(&mut self, action: &Action, table: &Table) -> Execution {
        let mut approved = self
            .approved
            .take()
            .filter(|(act, _)| *act == action.id)
            .map(|(_, impact)| impact);
        self.seen = None;
        self.aimed = None;
        if self.stopped() {
            return Execution::Failed(STOPPED_BY_USER.into());
        }
        if takes_screen(&action.op) && !self.desk.takes_screen() {
            return self.needs_screen(&action.op);
        }
        let window = self.desk.scope_window();
        self.people.presenter.acting_in(window);
        match &action.op {
            Op::Open { .. }
            | Op::Switch { .. }
            | Op::Press { .. }
            | Op::Wait { .. }
            | Op::Copy { .. } => {
                let (execution, ran) = self.run_on_desk(&action.op, table, &mut approved);
                let launched = self.launched.take();
                let step = match &action.op {
                    Op::Press { keys, .. } => Some(Executed::Press(keys.clone())),
                    Op::Open { app }
                        if self
                            .opens_window
                            .as_ref()
                            .is_some_and(|(opened, _)| opened == app) =>
                    {
                        launched.map(Executed::SwitchTo)
                    }
                    Op::Open { app } => self
                        .opened
                        .clone()
                        .map(|(route, _)| Executed::Open {
                            app: route,
                            window: launched,
                        })
                        .or_else(|| {
                            Some(Executed::Open {
                                app: AppRef::Name(app.clone()),
                                window: None,
                            })
                        }),
                    Op::Switch { .. } => launched.map(Executed::SwitchTo),
                    _ => None,
                };
                if let (Some(step), Some(outcome)) = (step, &ran) {
                    let launch = self
                        .opened
                        .take()
                        .map_or(Impact::Routine, |(_, impact)| impact);
                    let impact = stricter(
                        product_impact(safety::classify(action, table)),
                        product_impact(launch),
                    );
                    self.people.presenter.desk_step(&step, outcome, impact);
                }
                if let Some(outcome) = ran {
                    let (instruction, control, words) = self.log_words(&action.op);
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
            Op::Point { .. } => self.run_pointer(action, table, approved),
            Op::Inspect { area } => self.inspect(*area, table),
            _ => self.run_in_loop(action, table, approved),
        }
    }

    /// A step that needs the screen, on a desk that may not take it: nothing is sent and
    /// the task halts. The step is named in the log's masked words, so the end notice
    /// never echoes typed text.
    fn needs_screen(&mut self, op: &Op) -> Execution {
        let (instruction, control, words) = self.log_words(op);
        self.halt = Some(Halt::NeedsScreen(instruction.clone()));
        (self.people.log)(Entry::window_step(
            instruction,
            control,
            words,
            StepOutcome::ActionFailed(ActionError::NeedsForeground),
            false,
        ));
        Execution::Failed(NEEDS_SCREEN.into())
    }

    /// Open an app or press keys, outside the instruction loop, noting in the typed
    /// record any keys that may have been sent. Also returns how the action ended once it
    /// was shown, for the activity log; `None` when it was refused before then.
    fn run_on_desk(
        &mut self,
        op: &Op,
        table: &Table,
        approved: &mut Option<Impact>,
    ) -> (Execution, Option<StepOutcome>) {
        let held_back = |shown| match shown {
            Proceed::Skip => Some((
                Execution::Failed(SKIPPED_BY_USER.into()),
                Some(StepOutcome::Skipped),
            )),
            Proceed::Stop => Some((
                Execution::Failed(STOPPED_BY_USER.into()),
                Some(StepOutcome::Stopped),
            )),
            Proceed::Act => None,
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
            Op::Wait { ms } => {
                let shown = self.show(format!("Waiting {ms} ms"));
                if let Some(held_back) = held_back(shown) {
                    return held_back;
                }
                let deadline = Instant::now() + Duration::from_millis(u64::from(*ms));
                loop {
                    if Instant::now() >= deadline {
                        break;
                    }
                    if self.stopped() {
                        return (
                            Execution::Failed(STOPPED_BY_USER.into()),
                            Some(StepOutcome::Stopped),
                        );
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    std::thread::sleep(left.min(Duration::from_millis(25)));
                }
                self.seen = Some(format!("waited {ms} ms"));
                (
                    Execution::Performed,
                    Some(StepOutcome::Completed(Verification::Verified)),
                )
            }
            Op::Open { app } => {
                let opening = self.desk.opening(app);
                self.note_opening(app, opening.as_ref().ok());
                let opening = match opening {
                    Ok(opening) => opening,
                    Err(problem) => return failed(problem),
                };
                let desk = &*self.desk;
                let impact =
                    safety::launch_impact(app, &opening, &|program| desk.protected(program));
                self.opened = Some((saved_route(app, &opening), impact));
                if impact.needs_approval() && *approved != Some(impact) {
                    if !self.confirm_launch(op, app, impact) {
                        return (Execution::Failed(DECLINED_BY_USER.into()), None);
                    }
                    *approved = Some(impact);
                }
                let shown = self.show(format!("Opening \"{}\"", shell::brief(app, 28)));
                if let Some(held_back) = held_back(shown) {
                    return held_back;
                }
                match self.desk.open(app, &opening) {
                    Ok((opened, window)) => {
                        self.typed.note(None);
                        self.seen = opened.then(|| format!("{app} is open"));
                        self.launched = window;
                        (Execution::Performed, Some(seen(opened)))
                    }
                    Err(Unopened::Refused(problem)) => failed(problem),
                    Err(Unopened::NoWindow(problem)) => (
                        Execution::Unfinished(problem),
                        Some(StepOutcome::ActionFailed(ActionError::Unavailable)),
                    ),
                }
            }
            Op::Switch { window } => {
                let shown = self.show(format!("Switching to \"{}\"", shell::brief(window, 28)));
                if let Some(held_back) = held_back(shown) {
                    return held_back;
                }
                match self.desk.switch(window) {
                    Ok((front, program)) => {
                        self.switched = Some(program);
                        self.launched = self.desk.scope_window().map(|(window, _)| window);
                        self.typed.note(None);
                        self.seen = front.then(|| format!("{window} is in front"));
                        (Execution::Performed, Some(seen(front)))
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
                if !self.desk.window_in_front() {
                    return failed("no app window is in front to press keys in; open an app first".into());
                }
                let focused = self.desk.focused_is_password();
                if secret_field::check_chord_into_focus(&chord, focused).is_err() {
                    self.halt = Some(Halt::Password);
                    return (Execution::Failed(secret_field::PASSWORD_REFUSAL.into()), None);
                }
                if let Some(held_back) = held_back(self.show(format!("Pressing {keys}"))) {
                    return held_back;
                }
                let pressed = self.desk.press(&chord);
                if matches!(pressed, Ok(_) | Err(PressRefused::Interrupted(_))) {
                    self.typed.note_key(keys);
                }
                match pressed {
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
                    Err(PressRefused::Interrupted(problem)) => (
                        Execution::Unfinished(problem),
                        Some(StepOutcome::ActionFailed(ActionError::Unavailable)),
                    ),
                }
            }
            Op::Copy { area } => {
                if !asks_to_copy(&self.words) {
                    return failed("Howl copies to the clipboard only when you ask it to".into());
                }
                let frame = match self.unchanged_since_looked(table, "copy") {
                    Ok(frame) => frame,
                    Err(problem) => return failed(problem),
                };
                let area = match self
                    .seeing
                    .sent
                    .as_ref()
                    .and_then(|shot| shot.view.area_to_window(*area))
                {
                    Some(area) => area,
                    None => return failed("the box is not in this turn's screenshot".into()),
                };
                let Some(picture) = frame.part(area) else {
                    return failed("the box is not in this window".into());
                };
                // The outline comes before the write, so a correction, Skip or Stop
                // here leaves the clipboard alone.
                if let Some(held_back) = held_back(self.show(format!(
                    "Copying {}x{} pixels",
                    picture.width, picture.height
                ))) {
                    return held_back;
                }
                match self.desk.copy_picture(&picture) {
                    Ok(()) => {
                        self.seen = Some("the picture is on the clipboard".into());
                        self.notice(COPIED.into());
                        (Execution::Performed, Some(seen(true)))
                    }
                    Err(problem) => failed(format!("Howl cannot copy the picture: {problem}")),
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
        let before = self.typed.clone();
        let resolved = match (&action.op, loop_operation(&action.op)) {
            (Op::Drag { onto, .. }, _) => {
                let Some(&to) = read.refs.get(onto) else {
                    return Execution::Failed(format!("control {onto} is no longer on screen"));
                };
                // The gesture runner checks each end as a click, asks once as a move
                // when neither end asks, and refuses a drop onto a password field.
                Resolved::Gesture(Gesture::Drag { from: target, to })
            }
            (_, None) => return Execution::Failed("not a control action".into()),
            (_, Some(operation)) => {
                if secret_field::check_secret_field(self.desk.is_password(target), &operation)
                    .is_err()
                {
                    self.halt = Some(Halt::Password);
                    return Execution::Failed(secret_field::PASSWORD_REFUSAL.into());
                }
                self.typed.note(Some(&operation));
                Resolved::Proposal(Proposal {
                    action: UiAction { target, operation },
                    impact: product_impact(safety::classify(action, table)),
                })
            }
        };
        let description = safety::describe(action, table);
        let (log_description, log_control, _) = self.log_words(&action.op);
        let State {
            desk,
            people,
            progress,
            timeout,
            drive,
            corrections,
            corrected,
            ..
        } = self;
        let mut operator = TaskOperator {
            people,
            progress,
            corrections,
            corrected,
            approved,
            description,
            log_description,
            log_control: log_control.clone(),
            model_note: action.confirm.clone(),
            halt: None,
        };
        let approved_by_you = approved.is_some();
        let settings = shell::tray_settings(*timeout, *drive);
        let mut report = InstructionLoop {
            scope: desk.scope(),
            safety: &FixedPolicy,
            verifier: &mut EventVerifier,
            operator: &mut operator,
            settings,
        }
        .run_on(
            read.snapshot,
            Step::new(move |_: &Snapshot| resolved.clone()),
        );
        // A step that waited for an approval it did not get never ran: the answer's own
        // entry records it, or the stop's. A step given up for a correction is not
        // logged as stopped: the correction's own line records it.
        let corrected = corrected.get();
        if !corrected && !matches!(report.outcome, StepOutcome::NeedsConfirmation(_)) {
            // A yes the user gave through the planner, such as to a question the model
            // added to a routine step, is the step's approval too.
            report.approved |= approved_by_you;
            // The step hook would judge the control against Howl's words, which quote
            // its name; the log names it as the answer did, from the user's.
            operator.people.presenter.step_done_naming(
                &operator.log_description,
                &report,
                &log_control,
            );
            // A write asked about as text the user did not give is saved at least as
            // unknown, so its replay asks again; the live step keeps its own class.
            let mut saved = report.clone();
            if approved == Some(Impact::Unrequested) {
                saved.impact = saved
                    .impact
                    .map(|impact| stricter(impact, product_impact(Impact::Unrequested)));
            }
            operator.people.presenter.reported(desk.scope(), &saved);
        }
        if let Some(halt) = operator.halt {
            self.halt = Some(halt);
        }
        // Named in the log's masked words: the end notice must not echo typed text.
        let step_name = operator.log_description;
        self.typed = before;
        self.typed
            .note_outcome(&report.outcome, loop_operation(&action.op).as_ref());
        if report.outcome == StepOutcome::ActionFailed(ActionError::NeedsForeground) {
            self.halt = Some(Halt::NeedsScreen(step_name));
            return Execution::Failed(NEEDS_SCREEN.into());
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
                let logged = report.target.as_ref().map_or_else(
                    || "-".to_owned(),
                    |target| {
                        log_label(self.log_control(
                            &target.name,
                            target.role,
                            report.operation.as_ref(),
                        ))
                    },
                );
                self.halt = Some(Halt::Blocked { name, logged });
                Execution::Failed("Howl never runs administrator actions".into())
            }
            StepOutcome::Stopped => Execution::Failed(STOPPED_BY_USER.into()),
            StepOutcome::UnreadWindow => {
                Execution::Failed("the window could not be read yet".into())
            }
            StepOutcome::Skipped => Execution::Failed(SKIPPED_BY_USER.into()),
            StepOutcome::ActionFailed(ActionError::Interrupted) => Execution::Unfinished(format!(
                "the action on \"{name}\" failed ({:?})",
                ActionError::Interrupted
            )),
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
    /// The line the task's corrections come on (see [`State::show_at`]).
    corrections: &'a CorrectionLine,
    /// Set when this outline is given up for a correction (see [`State::corrected`]).
    corrected: &'a Cell<bool>,
    approved: Option<Impact>,
    description: String,
    /// `description` as the activity log writes it: without the text it types or the
    /// control's name where it may hold field contents.
    log_description: String,
    /// How the activity log names the step's controls, as [`State::control_name`] does.
    log_control: String,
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
            // A question about one control of a gesture is about the whole gesture, such
            // as the drag of both its controls, never a click on that control.
            let action = planned.words.map_or_else(
                || activity_log::action_text(planned.operation),
                |words| words.action.to_owned(),
            );
            (self.people.log)(Entry::answered(
                self.log_description.clone(),
                self.log_control.clone(),
                action,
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

    fn about_to_act(&mut self, planned: &Planned<'_>) -> Proceed {
        if (self.people.stopped)() {
            return Proceed::Stop;
        }
        let shown = self.people.presenter.about_to_act(&Preview {
            text: format!("{}: {}", self.progress, shell::planned_text(planned)),
            bounds: planned.bounds,
            approved: planned.approved,
        });
        // As in [`State::show_at`]: a correction given while it was outlined wins.
        if shown == Proceed::Act && self.corrections.waiting() {
            self.corrected.set(true);
            return Proceed::Stop;
        }
        shown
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

    fn aimed(&mut self) -> Option<Aim> {
        self.0.borrow_mut().aimed.take()
    }

    fn corrected(&mut self) -> bool {
        self.0.borrow().corrected.replace(false)
    }
}

impl Observer for Bridge<'_, '_, '_> {
    fn snapshot(&mut self) -> Table {
        self.0.borrow_mut().snapshot()
    }

    fn look(&mut self) -> Option<Image> {
        self.0.borrow_mut().look()
    }

    fn shown(&mut self) -> Option<(Option<u64>, Area)> {
        let state = self.0.borrow();
        let shot = state.seeing.taken.as_ref()?;
        Some((shot.window, shot.view.shows))
    }

    fn windows(&mut self) -> Vec<String> {
        let mut state = self.0.borrow_mut();
        let windows = state.desk.windows();
        state.saw_windows(&windows);
        state.shown_windows = windows.clone();
        windows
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
        if let Op::Open { app } = &request.op {
            let opening = state.desk.opening(app).ok();
            state.note_opening(app, opening.as_ref());
        }
        let answer = (state.people.ask)(&Question::from_request(&request));
        // Stop logs its own line where it closed the question.
        if let Some(answer) = answer.filter(|answer| *answer != Answer::Stopped) {
            state.log_answer(&request.op, answer);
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

/// The task's inbox, with each correction it takes written to the activity log, masked
/// as an instruction is, and a stop from either side ending the task.
struct LoggedInbox<'s, 'i, 'd, 'p> {
    state: &'s RefCell<State<'d, 'p>>,
    inner: &'i mut dyn Inbox,
}

impl Inbox for LoggedInbox<'_, '_, '_, '_> {
    fn poll(&mut self) -> Option<String> {
        let text = self.inner.poll()?;
        let state = self.state.borrow();
        (state.people.log)(Entry::correction());
        Some(text)
    }

    fn stopped(&mut self) -> bool {
        if self.inner.stopped() {
            return true;
        }
        let state = self.state.borrow();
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
    fn follows_grammar(&self) -> bool {
        self.model.follows_grammar()
    }

    fn sees_images(&self) -> bool {
        self.model.sees_images()
    }

    /// Each screenshot that leaves is listed in the activity log by its size, never its
    /// window's title or its pixels, and becomes the one point actions refer to.
    fn reply<'a>(
        &'a mut self,
        prompt: &Prompt,
    ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
        let state = self.state;
        let size = prompt
            .image
            .as_ref()
            .map(|image| (image.width, image.height));
        self.model.reply_if(prompt, &mut || {
            let mut state = state.borrow_mut();
            if state.stopped() {
                return false;
            }
            if !(state.people.model_on)() {
                state.halt = Some(Halt::ModelOff);
                return false;
            }
            let taken = state.seeing.taken.take();
            state.seeing.sent = size.and(taken);
            if let Some((width, height)) = size {
                let window = activity_log::window_label(None, &state.typed);
                (state.people.log)(Entry::screenshot(window, width, height));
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
    /// What to say aloud instead of the outcome's own sentence, from
    /// [`crate::reply_speech`]'s fixed wording. It never holds text Howl typed.
    pub reply: Option<&'static str>,
    /// The task stopped before a step that needs the user's screen.
    pub needs_screen: bool,
}

/// A task and the control ids its model has seen. The ids stay with the task, so
/// steps queued before a question still reach the same controls after the answer, as
/// does the text it typed, so the log leaves it out of later lines too.
pub struct PlanTask {
    task: Task,
    ids: Ids,
    typed: Typed,
    /// See [`State::pointed`].
    pointed: Vec<(Option<u64>, Point)>,
    /// Every window title the task listed or read, kept in memory across its questions.
    seen_windows: Vec<String>,
    /// For a task that finishes a saved task's replay: why the replay stopped, said
    /// first when the task itself runs nothing.
    replayed: Option<String>,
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
    task_within(instruction, Limits::default())
}

/// A fresh task for `instruction` within `limits`.
pub fn task_within(instruction: &str, limits: Limits) -> PlanTask {
    PlanTask {
        task: Task::new(instruction, limits),
        ids: Ids::default(),
        typed: Typed::default(),
        pointed: Vec::new(),
        seen_windows: Vec::new(),
        replayed: None,
    }
}

/// A task that finishes a saved task whose replay stopped at a step it could no longer
/// find: `rest` is what the replay left (see `session::ReplayReply::rest`), `typed` the
/// text the replay typed, and `replayed` why it stopped. It is a fresh task, so no
/// approval given during the replay carries over, and every action asks at least as the
/// saved steps left would. The saved steps are Howl's words, never the user's, and the
/// window titles they name count as seen, so the activity log never names an open by one.
pub fn finish_replay(rest: &Rest, typed: Typed, replayed: &str) -> PlanTask {
    PlanTask {
        task: Task::resume(
            rest.instruction.as_str(),
            planner_impact(rest.floor),
            Limits::default(),
        ),
        ids: Ids::default(),
        typed,
        pointed: Vec::new(),
        seen_windows: rest.windows.clone(),
        replayed: Some(replayed.to_owned()),
    }
}

/// `message` from a task that ran nothing, after why the replay it finishes stopped
/// when there is one. Steps the replay ran may have acted, so it never says nothing was
/// run.
fn after_replay(replayed: Option<&str>, message: String) -> String {
    match replayed {
        Some(replayed) => format!(
            "{replayed} {}",
            message.trim().trim_end_matches(NOTHING_RUN).trim_end()
        )
        .trim_end()
        .to_owned(),
        None => message,
    }
}

/// Whether the planner takes over after the fixed grammar ran `text`: only when the
/// grammar found nothing to do, nothing ran or was skipped, no reply was pending and the
/// user did not stop. A guide question ("where is X") never goes to the planner, even when the
/// guide found nothing: guide mode reads the window and never acts on it.
pub fn takes_over(
    text: &str,
    grammar: &StepResult,
    pending: Option<&shell::PendingClarification>,
    stopped: bool,
) -> bool {
    grammar.outcome == StepOutcome::Unmatched
        && !grammar.executed_any
        && !grammar.skipped_any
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

/// What the tray reports for an instruction with no app window in front, when it does
/// not go to the planner: a guide question only reads a window, as on every path with
/// one, so with none to read it acts on nothing. `None` sends it to the planner.
pub fn without_window(text: &str) -> Option<StepResult> {
    guide::parse(text)?;
    Some(StepResult {
        outcome: StepOutcome::Unmatched,
        message:
            "No app window is in front, so there is nothing to look in. Open the app, then ask again."
                .into(),
        clarification: None,
        confirmation: None,
        executed_any: false,
        skipped_any: false,
        bounds: None,
        dialog: None,
        tour: None,
    })
}

/// What a no-model open or switch needs from the PC.
pub trait OpenDesk {
    /// Open app windows, front first.
    fn windows(&mut self) -> Result<Vec<WindowInfo>, DesktopError>;
    /// What opening `text` comes to, as [`open::resolve`] reads it, launching nothing.
    fn opening(&mut self, text: &str) -> Result<Opening, DesktopError>;
    /// Carry out `opening`: the window it ended in, if any, and whether that window was
    /// seen in front or opening.
    fn carry_out(
        &mut self,
        name: &str,
        opening: &Opening,
    ) -> Result<(Option<WindowInfo>, bool), String>;
    /// Whether `program` is a file only an administrator could have put in place, as
    /// the PC itself says (see [`howlpc::actions::NativeDesktop::protected`]).
    fn protected(&self, program: &str) -> bool;
}

/// How a no-model open or switch ended.
#[derive(Debug, PartialEq)]
pub enum QuickEnd {
    /// Nothing on the PC has the name, so the grammar or the planner takes the request.
    NotFound,
    /// It ran, or was held back, declined or refused, as the result says, ending in the
    /// window given, if any.
    Done(StepResult, Option<WindowInfo>),
    /// Several windows or apps have the name: the result asks which one, and nothing
    /// opens until an answer picks one of the choices.
    Asked(StepResult, Choosing),
}

/// A "Which one?" question a no-model open asked, waiting for its answer.
#[derive(Debug, PartialEq)]
pub struct Choosing {
    name: String,
    choices: Vec<(String, Opening)>,
}

impl Choosing {
    /// Open the choice `answer` picks (see [`open::pick`]), as any quick open runs; an
    /// answer that picks none of them, or several, opens nothing and asks again.
    pub fn answer(
        self,
        desk: &mut dyn OpenDesk,
        people: &mut People<'_>,
        answer: &str,
    ) -> QuickEnd {
        let labels = self
            .choices
            .iter()
            .map(|(label, _)| label.clone())
            .collect::<Vec<_>>();
        match open::pick(answer, &labels) {
            Some(index) => {
                let (result, window) =
                    quick_carry_out(desk, people, &self.name, &self.choices[index].1);
                QuickEnd::Done(result, window)
            }
            None => QuickEnd::Asked(
                quick_result(
                    StepOutcome::Unmatched,
                    format!(
                        "That picks no single one, so nothing was opened. {}",
                        open::which_one(&labels)
                    ),
                ),
                self,
            ),
        }
    }
}

fn quick_result(outcome: StepOutcome, message: impl Into<String>) -> StepResult {
    StepResult {
        executed_any: matches!(
            outcome,
            StepOutcome::Completed(_) | StepOutcome::ActionFailed(_)
        ),
        skipped_any: outcome == StepOutcome::Skipped,
        outcome,
        message: message.into(),
        clarification: None,
        confirmation: None,
        bounds: None,
        dialog: None,
        tour: None,
    }
}

/// Open `name`, or with `switch_only` bring its open window forward, with no model.
pub fn quick_open(
    desk: &mut dyn OpenDesk,
    people: &mut People<'_>,
    name: &str,
    switch_only: bool,
) -> QuickEnd {
    let found = match switch_only {
        true => desk
            .windows()
            .and_then(|windows| open::running(name, &windows))
            .map(Opening::Switch),
        false => desk.opening(name),
    };
    match found {
        Ok(opening) => {
            let (result, window) = quick_carry_out(desk, people, name, &opening);
            QuickEnd::Done(result, window)
        }
        Err(DesktopError::NoMatch | DesktopError::AppNotFound | DesktopError::InvalidApp) => {
            QuickEnd::NotFound
        }
        Err(error) => match open::choices(&error) {
            Some(choices) => {
                let labels = choices
                    .iter()
                    .map(|(label, _)| label.clone())
                    .collect::<Vec<_>>();
                QuickEnd::Asked(
                    quick_result(StepOutcome::Unmatched, open::which_one(&labels)),
                    Choosing {
                        name: name.to_owned(),
                        choices,
                    },
                )
            }
            None => QuickEnd::Done(
                quick_result(
                    StepOutcome::ActionFailed(ActionError::Unavailable),
                    open::refusal(name, &error),
                ),
                None,
            ),
        },
    }
}

/// Carry out what opening or switching to `name` came to, as a typed command runs: it
/// asks first when trusted safety says so, judged by what really starts; it is shown
/// first, so Preview and Stop apply; and Stop is honoured up to the moment it starts.
/// The activity log names a switched-to window by its program and hides a mail draft
/// and a link's query.
pub fn quick_carry_out(
    desk: &mut dyn OpenDesk,
    people: &mut People<'_>,
    name: &str,
    opening: &Opening,
) -> (StepResult, Option<WindowInfo>) {
    let stopped = |people: &People<'_>| (people.stopped)() || people.presenter.stopped();
    let stop = || {
        (
            quick_result(StepOutcome::Stopped, "Stopped. Nothing was opened."),
            None,
        )
    };
    if stopped(people) {
        return stop();
    }
    let (verb, shown, impact, logged) = match opening {
        Opening::Switch(window) => (
            "switch to",
            "Switching to",
            Impact::Routine,
            activity_log::window_label(Some(&window.process), &Typed::default()),
        ),
        Opening::Launch { .. } => (
            "open",
            "Opening",
            safety::launch_impact(name, opening, &|program| desk.protected(program)),
            safety::quote(&open::for_log(name), 60),
        ),
    };
    let instruction = format!("{}{} {logged}", verb[..1].to_uppercase(), &verb[1..]);
    let action = format!("{verb} {logged}");
    let approved = impact.needs_approval();
    if approved {
        let answer = (people.ask)(&Question {
            description: format!("Open {}", safety::quote(name, 60)),
            reason: impact.reason(),
            model_note: None,
        });
        // Stop logs its own line where it closed the question.
        if let Some(answer) = answer.filter(|answer| *answer != Answer::Stopped) {
            (people.log)(Entry::answered(
                instruction.clone(),
                "-".into(),
                action.clone(),
                answer,
                CONFIRM_TIMEOUT.as_secs(),
            ));
        }
        match answer {
            Some(Answer::Approved) => {}
            Some(Answer::Stopped) => return stop(),
            _ => {
                return (
                    quick_result(StepOutcome::Unmatched, "Nothing was opened."),
                    None,
                );
            }
        }
    }
    if stopped(people) {
        return stop();
    }
    let preview = Preview {
        text: format!("{shown} \"{}\"", shell::brief(name, 28)),
        bounds: None,
        approved,
    };
    match people.presenter.about_to_act(&preview) {
        Proceed::Act => {}
        Proceed::Skip => {
            return (
                quick_result(StepOutcome::Skipped, "Skipped. Nothing was opened."),
                None,
            );
        }
        Proceed::Stop => return stop(),
    }
    if stopped(people) {
        return stop();
    }
    let (outcome, message, window) = match desk.carry_out(name, opening) {
        Ok((window, seen)) => {
            let done = match opening {
                Opening::Switch(_) => "Switched to",
                Opening::Launch { .. } => "Opened",
            };
            let (verification, unseen) = match seen {
                true => (Verification::Verified, ""),
                false => (Verification::Unknown, " Its window was not seen."),
            };
            (
                StepOutcome::Completed(verification),
                format!("{done} {}.{unseen}", safety::quote(name, 60)),
                window,
            )
        }
        Err(problem) => (
            StepOutcome::ActionFailed(ActionError::Unavailable),
            shell::brief(&problem, SUMMARY_LIMIT),
            None,
        ),
    };
    (people.log)(Entry::window_step(
        instruction,
        "-".into(),
        action,
        outcome,
        approved,
    ));
    (quick_result(outcome, message), window)
}

/// What the tray says when an instant command has no app window to press in.
const NO_WINDOW_TO_PRESS: &str = "No active app window found. Click an app window and try again.";

/// Run an instant key command, as a typed command runs: it is shown first, so Preview,
/// Skip and Stop apply; it asks first when trusted safety says so, judged from the chord
/// and the live window, and a close always asks; and Stop is honoured up to the moment a
/// key is sent. The class trusted code gives the command can only be made stricter by
/// the window. The activity log keeps one line and no text the user typed.
pub fn instant_carry_out(
    desk: &mut dyn Desk,
    people: &mut People<'_>,
    instant: InstantKey,
) -> StepResult {
    let stopped = |people: &People<'_>| (people.stopped)() || people.presenter.stopped();
    let stop = || quick_result(StepOutcome::Stopped, "Stopped. Nothing was pressed.");
    if stopped(people) {
        return stop();
    }
    let Some((window, handle)) = desk.scope_window() else {
        return quick_result(StepOutcome::Unmatched, NO_WINDOW_TO_PRESS);
    };
    let Ok(chord) = instant.chord().parse::<Chord>() else {
        return quick_result(
            StepOutcome::ActionFailed(ActionError::Unavailable),
            format!("Howl cannot press {}.", instant.chord()),
        );
    };
    // The command's own class, the window's reading of the chord, and the planner's
    // classification of the same press with the focus unknown: each can only add a
    // question to the one before, never take one away.
    let press = Action {
        id: 0,
        step: 0,
        op: Op::Press {
            control: None,
            keys: instant.chord().into(),
        },
        confirm: None,
        name: None,
    };
    let table = Table {
        version: 0,
        window: window.title.clone(),
        window_id: None,
        controls: Vec::new(),
        focus: None,
    };
    let impact = [
        instant.impact(),
        classify_press(instant.chord(), &window),
        product_impact(safety::classify(&press, &table)),
    ]
    .into_iter()
    .fold(ProductImpact::Routine, stricter);
    let approved = impact != ProductImpact::Routine;
    people.presenter.acting_in(Some((window, handle)));
    let instruction = match instant {
        InstantKey::CloseTab => "Close the tab".to_owned(),
        _ => format!("Press {} where the focus is", instant.chord()),
    };
    let action = format!("press {}", instant.chord());
    if approved {
        let description = match instant {
            InstantKey::CloseTab => "Close the tab".to_owned(),
            _ => format!("Press {chord}"),
        };
        let reason = match instant {
            InstantKey::CloseTab => "This may close something with unsaved work.",
            _ => planner_impact(impact).reason(),
        };
        let answer = (people.ask)(&Question {
            description,
            reason,
            model_note: None,
        });
        // Stop logs its own line where it closed the question.
        if let Some(answer) = answer.filter(|answer| *answer != Answer::Stopped) {
            (people.log)(Entry::answered(
                instruction.clone(),
                "-".into(),
                action.clone(),
                answer,
                CONFIRM_TIMEOUT.as_secs(),
            ));
        }
        match answer {
            Some(Answer::Approved) => {}
            Some(Answer::Stopped) => return stop(),
            _ => return quick_result(StepOutcome::Unmatched, "Nothing was pressed."),
        }
    }
    if stopped(people) {
        return stop();
    }
    let preview = Preview {
        text: format!("Pressing {chord}"),
        bounds: None,
        approved,
    };
    match people.presenter.about_to_act(&preview) {
        Proceed::Act => {}
        Proceed::Skip => {
            let skipped = StepOutcome::Skipped;
            (people.log)(Entry::window_step(
                instruction.clone(),
                "-".into(),
                action.clone(),
                skipped,
                approved,
            ));
            return quick_result(skipped, "Skipped. Nothing was pressed.");
        }
        Proceed::Stop => return stop(),
    }
    if stopped(people) {
        return stop();
    }
    let (outcome, message) = match desk.press(&chord) {
        Ok(true) => (
            StepOutcome::Completed(Verification::Verified),
            format!("Pressed {chord}."),
        ),
        Ok(false) => (
            StepOutcome::Completed(Verification::Unknown),
            format!("Pressed {chord}, but no change was confirmed."),
        ),
        Err(PressRefused::Password) => (
            StepOutcome::PasswordField,
            secret_field::PASSWORD_REFUSAL.to_owned(),
        ),
        Err(PressRefused::Other(problem) | PressRefused::Interrupted(problem)) => {
            (StepOutcome::ActionFailed(ActionError::Unavailable), problem)
        }
    };
    // What ran goes to the task journal, as a planner key press does, so "remember
    // this as" can save it.
    people.presenter.desk_step(
        &Executed::Press(instant.chord().to_owned()),
        &outcome,
        impact,
    );
    (people.log)(Entry::window_step(
        instruction,
        "-".into(),
        action,
        outcome,
        approved,
    ));
    quick_result(outcome, message)
}

/// Run `text` as an instant key command on `desk`, when it is one and this is the place
/// for it: only in a browser, where the chords mean what the phrases say, and only when
/// the fixed grammar resolves nothing on this window, so a control the request names on
/// screen still wins. `None` leaves the request to the ordinary path.
pub fn run_instant(desk: &mut dyn Desk, people: &mut People<'_>, text: &str) -> Option<StepResult> {
    let instant = instant::parse(text)?;
    let (window, _) = desk.scope_window()?;
    if !instant::runs_in(&window.process) {
        return None;
    }
    // The same speech resolver the ordinary path uses, so a phrase it resolves to an
    // on-screen control (polite wrappers included) takes that control instead of a key.
    let snapshot = desk.scope().snapshot();
    let title = desk.scope().title().unwrap_or_else(|| window.title.clone());
    if SpeechResolver::default()
        .with_window_title(&title)
        .resolve(text, &snapshot)
        != Resolution::Unmatched
    {
        return None;
    }
    Some(instant_carry_out(desk, people, instant))
}

/// What a recognised instant phrase comes to with no app window in front: nothing
/// runs, and no model is asked.
pub fn instant_without_window(text: &str) -> Option<StepResult> {
    instant::parse(text).map(|_| quick_result(StepOutcome::Unmatched, "No active app window."))
}

/// Whether "open `name`" opens the app: unless the window has a control with exactly
/// that name, which the grammar clicks, as "open File" clicks the File menu. A control
/// whose name only holds the word, such as "Word wrap", does not count.
pub fn opens_app(name: &str, controls: &[String]) -> bool {
    !controls
        .iter()
        .any(|control| control.trim().eq_ignore_ascii_case(name.trim()))
}

/// What the tray says when no model can run a task, given why. With no app window in
/// front and no model on, it says what to open; any other reason stays as it is.
pub fn no_model(window_in_front: bool, reason: String) -> String {
    if !window_in_front && reason == NEEDS_MODEL {
        NO_WINDOW.to_owned()
    } else {
        reason
    }
}

/// Reads of a window that [`route`] makes, at most, before it decides.
pub const ROUTE_READS: usize = 3;

/// What the tray reports for [`Handler::Unread`]: nothing ran.
pub fn unread_window() -> StepResult {
    StepResult {
        outcome: StepOutcome::UnreadWindow,
        message: "Howl could not read this window yet, so it did nothing. Try again.".into(),
        clarification: None,
        confirmation: None,
        executed_any: false,
        skipped_any: false,
        bounds: None,
        dialog: None,
        tour: None,
    }
}

/// Run a new instruction in the grammar. When it finds nothing to do and nothing ran or
/// was skipped, the window's tree may not have been ready, as a browser builds its tree
/// lazily on the first query: after `wait`, the instruction is routed again on the tree
/// as it is now and runs once more only if it is still the grammar's. Otherwise it returns the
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
    let mut first = HoldMisses {
        inner: presenter,
        held: Vec::new(),
    };
    let result = shell::execute_command_in_window(
        scope, &mut first, command, spoken, pending, None, None, timeout,
    );
    let HoldMisses { inner, held } = first;
    if result.outcome != StepOutcome::Unmatched || result.executed_any || result.skipped_any {
        held.into_iter().for_each(|miss| miss.pass_to(inner));
        return result;
    }
    wait();
    match route(scope, command, pending, wait) {
        Handler::Grammar => shell::execute_command_in_window(
            scope, inner, command, spoken, pending, None, None, timeout,
        ),
        Handler::Planner => {
            held.into_iter().for_each(|miss| miss.pass_to(inner));
            result
        }
        Handler::Unread => {
            held.into_iter().for_each(|miss| miss.pass_to(inner));
            unread_window()
        }
    }
}

/// Passes everything on to `inner`, except that a step which found nothing to do is
/// reported only when the caller passes it on: an instruction the grammar runs again
/// then has its miss written to the activity log once, by the run that counts.
struct HoldMisses<'a> {
    inner: &'a mut dyn Presenter,
    held: Vec<Miss>,
}

enum Miss {
    Done(String, Report, Typed),
    Named(String, Report, String),
}

impl Miss {
    fn pass_to(self, presenter: &mut dyn Presenter) {
        match self {
            Miss::Done(clause, report, typed) => presenter.step_done(&clause, &report, &typed),
            Miss::Named(clause, report, control) => {
                presenter.step_done_naming(&clause, &report, &control)
            }
        }
    }
}

impl Presenter for HoldMisses<'_> {
    fn about_to_act(&mut self, preview: &Preview) -> Proceed {
        self.inner.about_to_act(preview)
    }

    fn drive(&self) -> bool {
        self.inner.drive()
    }

    fn step_done(&mut self, clause: &str, report: &Report, typed: &Typed) {
        if report.outcome == StepOutcome::Unmatched {
            self.held
                .push(Miss::Done(clause.to_owned(), report.clone(), typed.clone()));
        } else {
            self.inner.step_done(clause, report, typed);
        }
    }

    fn step_done_naming(&mut self, clause: &str, report: &Report, control: &str) {
        if report.outcome == StepOutcome::Unmatched {
            self.held.push(Miss::Named(
                clause.to_owned(),
                report.clone(),
                control.to_owned(),
            ));
        } else {
            self.inner.step_done_naming(clause, report, control);
        }
    }

    fn acting_in(&mut self, window: Option<(WindowView, usize)>) {
        self.inner.acting_in(window);
    }

    fn reported(&mut self, scope: &mut dyn Scope, report: &Report) {
        self.inner.reported(scope, report);
    }

    fn desk_step(&mut self, step: &Executed, outcome: &StepOutcome, impact: ProductImpact) {
        self.inner.desk_step(step, outcome, impact);
    }

    fn stopped(&self) -> bool {
        self.inner.stopped()
    }

    fn paused(&self) -> bool {
        self.inner.paused()
    }
}

/// Run `planned` until it is done or needs the user. While it runs, the tray hands it
/// what the user types or says as a correction, through `corrections`.
#[allow(clippy::too_many_arguments)]
pub fn run(
    planned: &mut PlanTask,
    model: &mut dyn Model,
    desk: &mut dyn Desk,
    people: People<'_>,
    inbox: &mut dyn Inbox,
    corrections: &CorrectionLine,
    clock: &dyn Clock,
    timeout: Duration,
) -> Ended {
    // While this task runs, the tray hands it what the user types or says. A task
    // opened by [`Tasks::plan`] already opened the line, before the model loaded: it is
    // not cleared here, or a correction given during the load would be lost.
    let _taking = (!corrections.takes()).then(|| corrections.taking());
    let drive = people.presenter.drive() && planned.replayed.is_none();
    let state = RefCell::new(State {
        desk,
        people,
        drive,
        corrections: corrections.clone(),
        corrected: Cell::default(),
        ids: std::mem::take(&mut planned.ids),
        version: 0,
        last: None,
        approved: None,
        progress: "Step 1".into(),
        seen: None,
        aimed: None,
        pointed: std::mem::take(&mut planned.pointed),
        launched: None,
        opened: None,
        halt: None,
        timeout,
        words: planned.task.user_instructions().join("\n"),
        typed: std::mem::take(&mut planned.typed),
        seeing: Seeing::default(),
        switched: None,
        opens_window: None,
        shown_windows: Vec::new(),
        seen_windows: std::mem::take(&mut planned.seen_windows),
    });
    let task = &mut planned.task;
    let mut inbox = LoggedInbox {
        state: &state,
        inner: inbox,
    };
    let outcome = task.run(&mut Boundaries {
        model: &mut Gate {
            model,
            state: &state,
        },
        executor: &mut Bridge(&state),
        observer: &mut Bridge(&state),
        approver: &mut Bridge(&state),
        inbox: &mut inbox,
        clock,
    });
    let state = state.into_inner();
    let stopped = (state.people.stopped)();
    planned.ids = state.ids;
    let last = state.last;
    let words = state.words;
    planned.typed = state.typed;
    planned.pointed = state.pointed;
    planned.seen_windows = state.seen_windows;
    let typed = &planned.typed;
    let seen = &planned.seen_windows;
    let target_of = |op: &Op| {
        let read = last.as_ref()?;
        let reference = read.refs.get(&op.control()?)?;
        read.snapshot
            .elements
            .iter()
            .find(|element| element.reference == *reference)
            .map(|element| log_target(element, op, &words, typed, seen))
    };
    let mut ended = ended(&planned.task, outcome, state.halt, stopped, &target_of);
    if !ended.result.executed_any {
        ended.result.message = after_replay(planned.replayed.as_deref(), ended.result.message);
    }
    ended
}

/// What the activity log keeps of why a task stopped on its own. It is written by Howl
/// alone: model output and the text of a typing action may hold text Howl typed, so
/// neither appears. An action is named by its kind, step and control, which is named as
/// [`log_target`] names it, and so is a blocked control.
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
        (_, Some(Halt::Blocked { logged, .. })) => {
            format!("Howl never runs administrator actions ({logged}).")
        }
        (_, Some(Halt::Password)) => secret_field::PASSWORD_REFUSAL.to_owned(),
        // Stop closes an open step question as a no; the user stopped, not declined.
        _ if stopped => return None,
        (_, Some(Halt::NeedsScreen(_))) => format!(
            "Needs your screen to {}.",
            action(latest()).unwrap_or_else(|| "run a step".to_owned())
        ),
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
        (Outcome::Stuck(Stuck::Model(error)), None)
            if error.text.starts_with(models::SERVER_UNREACHABLE) =>
        {
            "Howl can't reach the model server on this PC.".to_owned()
        }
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
    // A point action sent with no change seen, or held and never sent, stays unconfirmed,
    // even if its step was cancelled afterwards, unless a later action of its step had a
    // confirmed effect. So does the last action sent, of any kind, when it showed no change
    // or failed once sent, and a point action no screenshot shown to the model showed since.
    let mut named = Vec::new();
    let mut unconfirmed = Vec::new();
    // A point action that was held back and never sent: "Sent, but not confirmed"
    // would be false about it.
    let mut unsent = false;
    for act in queue.unconfirmed_points().chain(queue.unproven_last()) {
        if named.contains(&act.action.id) {
            continue;
        }
        named.push(act.action.id);
        let (verb, step) = (act.action.op.verb(), act.action.step);
        unconfirmed.push(match (&act.state, &act.action.op) {
            (ActState::Failed(_), Op::Point { .. }) => {
                unsent = true;
                format!("Howl did not send the {verb} in step {step}")
            }
            (ActState::Failed(_), _) => format!("the {verb} in step {step} did not finish"),
            _ => format!("Howl saw no change after the {verb} in step {step}"),
        });
    }
    if let Some(act) = task
        .unseen_point()
        .filter(|act| !named.contains(&act.action.id))
    {
        unconfirmed.push(format!(
            "the model saw no screenshot after the {} in step {}",
            act.action.op.verb(),
            act.action.step
        ));
    }
    let progress = match done {
        1 => "1 step done.".to_owned(),
        done => format!("{done} steps done."),
    };
    let note = stop_note(task, &outcome, halt.as_ref(), stopped, target_of)
        .map(|reason| format!("planner stopped: {reason} {progress}"));
    let stop = |message: String, reply: Option<&'static str>| {
        (StepOutcome::Stopped, message, false, reply)
    };
    let needs_screen = !stopped && matches!(halt, Some(Halt::NeedsScreen(_)));
    let (outcome, message, asked, reply) = match (outcome, halt) {
        (_, Some(Halt::Blocked { name, .. })) => (
            StepOutcome::Blocked,
            format!(
                "Stopped: Howl never runs administrator actions (\"{}\"). {progress}",
                shell::brief(&name, 32)
            ),
            false,
            Some(reply_speech::blocked(executed_any)),
        ),
        (_, Some(Halt::Password)) => (
            StepOutcome::Blocked,
            format!("{} {progress}", secret_field::PASSWORD_REFUSAL),
            false,
            Some(reply_speech::PASSWORD),
        ),
        (_, Some(Halt::ModelOff)) => stop(
            format!("{MODEL_OFF} {progress}"),
            Some(reply_speech::MODEL_OFF),
        ),
        // Stop closes an open step question as a no; the user stopped, not declined.
        _ if stopped => stop(format!("Stopped. {progress}"), Some(reply_speech::STOPPED)),
        // Only a background job's desk refuses the screen, and a job speaks nothing.
        (_, Some(Halt::NeedsScreen(description))) => (
            StepOutcome::ActionFailed(ActionError::NeedsForeground),
            format!(
                "Needs your screen: Howl did not {}, because it needs the pointer, keyboard or focus. {progress}",
                shell::brief(&lowercase_first(&description), SUMMARY_LIMIT)
            ),
            false,
            None,
        ),
        (_, Some(Halt::NoAnswer(description))) => stop(
            format!(
                "Stopped: no answer in {} s, so Howl did not {}. {progress}",
                CONFIRM_TIMEOUT.as_secs(),
                shell::brief(&lowercase_first(&description), SUMMARY_LIMIT)
            ),
            Some(reply_speech::NO_ANSWER_STOP),
        ),
        (_, Some(Halt::Declined(description)))
        | (Outcome::Declined(ApprovalRequest { description, .. }), None) => stop(
            format!(
                "Stopped: you declined to {}. {progress}",
                shell::brief(&lowercase_first(&description), SUMMARY_LIMIT)
            ),
            Some(reply_speech::DECLINED),
        ),
        (Outcome::Stopped, None) => {
            stop(format!("Stopped. {progress}"), Some(reply_speech::STOPPED))
        }
        (Outcome::Done(summary), None) if unconfirmed.is_empty() => (
            StepOutcome::Completed(Verification::Verified),
            format!("Done: {}", shell::brief(summary.trim(), SUMMARY_LIMIT)),
            false,
            None,
        ),
        (Outcome::Done(summary), None) => (
            StepOutcome::Completed(Verification::Unknown),
            format!(
                "Not confirmed: {}. The model says: {}",
                unconfirmed.join(" and "),
                shell::brief(summary.trim(), SUMMARY_LIMIT)
            ),
            false,
            Some(if unsent {
                reply_speech::NOT_SENT
            } else {
                reply_speech::UNCONFIRMED
            }),
        ),
        (Outcome::Asked(question), None) => (
            StepOutcome::Ambiguous,
            format!(
                "{} {TYPE_ANSWER}",
                shell::brief(question.trim(), SUMMARY_LIMIT)
            ),
            true,
            Some(reply_speech::ASKED),
        ),
        (Outcome::Stuck(Stuck::Model(error)), None) if !executed_any => (
            StepOutcome::Unmatched,
            format!("{} {NOTHING_RUN}", sentence(&error.text)),
            false,
            Some(reply_speech::model_error(&error)),
        ),
        (Outcome::Stuck(Stuck::Model(error)), None) => stop(
            format!("{} {progress}", sentence(&error.text)),
            Some(reply_speech::model_error(&error)),
        ),
        (Outcome::Stuck(stuck), None) => stop(
            format!("Stopped: {stuck} {progress}"),
            Some(reply_speech::stuck(&stuck)),
        ),
    };
    Ended {
        result: StepResult {
            outcome,
            message,
            clarification: None,
            confirmation: None,
            executed_any,
            skipped_any: false,
            bounds: None,
            dialog: None,
            tour: None,
        },
        asked,
        note,
        reply,
        needs_screen,
    }
}

/// The model's question in a task's message, without the line that says how to answer
/// it in the foreground.
pub fn question_only(message: &str) -> &str {
    message
        .strip_suffix(TYPE_ANSWER)
        .unwrap_or(message)
        .trim_end()
}

/// Whether `op` needs the user's screen: it opens or switches windows, presses keys,
/// moves the pointer or writes the clipboard.
fn takes_screen(op: &Op) -> bool {
    matches!(
        op,
        Op::Open { .. } | Op::Switch { .. } | Op::Press { .. } | Op::Point { .. } | Op::Copy { .. }
    )
}

/// Whether the user's own words ask for a copy, as the whole word "copy" anywhere in
/// them, so a model cannot put the screen on the clipboard unasked.
fn asks_to_copy(words: &str) -> bool {
    words
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("copy"))
}

fn lowercase_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod quick_tests {
    use super::*;
    use crate::shell::Preview;
    use howlpc::actions::desktop::{AppSpec, ShellWindow, WindowRef};
    use std::{cell::Cell, cell::RefCell, rc::Rc};

    fn window(handle: usize, title: &str, process: &str) -> WindowInfo {
        WindowInfo {
            window: WindowRef {
                handle,
                process_id: handle as u32,
                thread_id: 1,
            },
            title: title.into(),
            class: "Window".into(),
            process: process.into(),
            owner: None,
        }
    }

    fn launch(runs: &str) -> Opening {
        Opening::Launch {
            app: AppSpec::Shell {
                target: runs.into(),
                window: ShellWindow::Unknown,
            },
            runs: runs.into(),
        }
    }

    /// A PC whose lookups answer from a list and whose launches are only recorded.
    #[derive(Default)]
    struct Pc {
        windows: Vec<WindowInfo>,
        openings: Vec<(&'static str, Result<Opening, DesktopError>)>,
        carried: Vec<Opening>,
        /// Set while a lookup runs, as a Stop pressed then would be.
        stop_during_lookup: Option<Rc<Cell<bool>>>,
    }

    /// The programs a test PC says only an administrator could have put in place.
    fn system_program(program: &str) -> bool {
        program.starts_with(r"C:\Windows\System32\") || program.starts_with(r"C:\Program Files\")
    }

    impl OpenDesk for Pc {
        fn windows(&mut self) -> Result<Vec<WindowInfo>, DesktopError> {
            Ok(self.windows.clone())
        }

        fn protected(&self, program: &str) -> bool {
            system_program(program)
        }

        fn opening(&mut self, text: &str) -> Result<Opening, DesktopError> {
            if let Some(stop) = &self.stop_during_lookup {
                stop.set(true);
            }
            self.openings
                .iter()
                .find(|(name, _)| *name == text)
                .map_or(Err(DesktopError::AppNotFound), |(_, found)| found.clone())
        }

        fn carry_out(
            &mut self,
            _name: &str,
            opening: &Opening,
        ) -> Result<(Option<WindowInfo>, bool), String> {
            self.carried.push(opening.clone());
            let window = match opening {
                Opening::Switch(window) => Some(window.clone()),
                Opening::Launch { .. } => None,
            };
            Ok((window, true))
        }
    }

    struct Shown {
        previews: Vec<String>,
        proceed: Proceed,
    }

    impl Presenter for Shown {
        fn about_to_act(&mut self, preview: &Preview) -> Proceed {
            self.previews.push(preview.text.clone());
            self.proceed
        }

        fn stopped(&self) -> bool {
            false
        }

        fn paused(&self) -> bool {
            false
        }
    }

    struct Run {
        result: StepResult,
        questions: Vec<Question>,
        previews: Vec<String>,
        logged: Vec<String>,
    }

    /// Run `act` with a presenter that answers `proceed` and questions answered `answer`.
    fn run(
        proceed: Proceed,
        answer: Answer,
        stopped: &dyn Fn() -> bool,
        act: impl FnOnce(&mut People<'_>) -> StepResult,
    ) -> Run {
        let mut shown = Shown {
            previews: Vec::new(),
            proceed,
        };
        let mut questions = Vec::new();
        let logged = RefCell::new(Vec::new());
        let result = {
            let mut ask = |question: &Question| {
                questions.push(question.clone());
                Some(answer)
            };
            let log = |entry: Entry| logged.borrow_mut().push(entry.line());
            let mut people = People {
                presenter: &mut shown,
                ask: &mut ask,
                log: &log,
                stopped,
                model_on: &|| false,
            };
            act(&mut people)
        };
        Run {
            result,
            questions,
            previews: shown.previews,
            logged: logged.into_inner(),
        }
    }

    fn done(end: QuickEnd) -> StepResult {
        match end {
            QuickEnd::Done(result, _) => result,
            other => panic!("not done: {other:?}"),
        }
    }

    #[test]
    fn a_quick_open_is_shown_first_so_skip_and_stop_in_preview_open_nothing() {
        for (proceed, outcome) in [
            (Proceed::Skip, StepOutcome::Skipped),
            (Proceed::Stop, StepOutcome::Stopped),
            (Proceed::Act, StepOutcome::Completed(Verification::Verified)),
        ] {
            let mut pc = Pc {
                openings: vec![("Word", Ok(launch(r"C:\Office\WINWORD.EXE")))],
                ..Pc::default()
            };
            let ran = run(proceed, Answer::Approved, &|| false, |people| {
                done(quick_open(&mut pc, people, "Word", false))
            });
            assert_eq!(ran.previews, ["Opening \"Word\""]);
            assert_eq!(ran.result.outcome, outcome, "{proceed:?}");
            assert_eq!(pc.carried.len(), usize::from(proceed == Proceed::Act));
        }
    }

    #[test]
    fn a_stop_pressed_while_the_app_is_looked_up_opens_nothing() {
        let stop = Rc::new(Cell::new(false));
        let mut pc = Pc {
            openings: vec![("Word", Ok(launch(r"C:\Office\WINWORD.EXE")))],
            stop_during_lookup: Some(stop.clone()),
            ..Pc::default()
        };
        let ran = run(Proceed::Act, Answer::Approved, &|| stop.get(), |people| {
            done(quick_open(&mut pc, people, "Word", false))
        });
        assert_eq!(ran.result.outcome, StepOutcome::Stopped);
        assert!(pc.carried.is_empty());
        assert!(ran.previews.is_empty());
    }

    #[test]
    fn a_quick_open_asks_by_what_really_starts_and_no_opens_nothing() {
        for answer in [Answer::Declined, Answer::Approved] {
            let mut pc = Pc {
                openings: vec![(
                    "Word",
                    Ok(launch(r"C:\Users\me\Downloads\ExampleSetup.exe")),
                )],
                ..Pc::default()
            };
            let ran = run(Proceed::Act, answer, &|| false, |people| {
                done(quick_open(&mut pc, people, "Word", false))
            });
            assert_eq!(ran.questions.len(), 1);
            assert_eq!(ran.questions[0].reason, Impact::Install.reason());
            assert_eq!(pc.carried.len(), usize::from(answer == Answer::Approved));
            if answer == Answer::Approved {
                assert!(
                    ran.logged
                        .last()
                        .unwrap()
                        .ends_with("approval: approved by you")
                );
            }
        }
    }

    #[test]
    fn several_apps_with_the_name_ask_which_and_the_answer_opens_that_one() {
        let store = howlpc::actions::open::InstalledApp {
            name: "Paint".into(),
            id: "Microsoft.Paint_8wekyb3d8bbwe!App".into(),
            target: None,
        };
        let classic = howlpc::actions::open::InstalledApp {
            name: "Paint".into(),
            id: "paint".into(),
            target: Some(r"C:\Windows\System32\mspaint.exe".into()),
        };
        let mut pc = Pc {
            openings: vec![(
                "Paint",
                Err(DesktopError::AmbiguousApp(vec![store, classic])),
            )],
            ..Pc::default()
        };
        let mut choosing = None;
        let asked = run(
            Proceed::Act,
            Answer::Approved,
            &|| false,
            |people| match quick_open(&mut pc, people, "Paint", false) {
                QuickEnd::Asked(result, pending) => {
                    choosing = Some(pending);
                    result
                }
                other => panic!("{other:?}"),
            },
        );
        assert_eq!(
            asked.result.message,
            "Which one? 1. \"Paint (Microsoft.Paint_8wekyb3d8bbwe!App)\", 2. \"Paint (mspaint.exe)\""
        );
        assert!(pc.carried.is_empty(), "nothing opens before the answer");
        let answered = run(
            Proceed::Act,
            Answer::Approved,
            &|| false,
            |people| match choosing
                .take()
                .unwrap()
                .answer(&mut pc, people, "the second one")
            {
                QuickEnd::Done(result, _) => result,
                other => panic!("{other:?}"),
            },
        );
        assert_eq!(
            answered.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        let [Opening::Launch { runs, .. }] = pc.carried.as_slice() else {
            panic!("{:?}", pc.carried);
        };
        assert_eq!(runs, r"C:\Windows\System32\mspaint.exe");
    }

    #[test]
    fn the_app_picker_speaks_a_question_not_a_failure() {
        let store = howlpc::actions::open::InstalledApp {
            name: "Paint".into(),
            id: "Microsoft.Paint_8wekyb3d8bbwe!App".into(),
            target: None,
        };
        let classic = howlpc::actions::open::InstalledApp {
            name: "Paint".into(),
            id: "paint".into(),
            target: Some(r"C:\Windows\System32\mspaint.exe".into()),
        };
        let mut pc = Pc {
            openings: vec![(
                "Paint",
                Err(DesktopError::AmbiguousApp(vec![store, classic])),
            )],
            ..Pc::default()
        };
        let asked = run(
            Proceed::Act,
            Answer::Approved,
            &|| false,
            |people| match quick_open(&mut pc, people, "Paint", false) {
                QuickEnd::Asked(result, _) => result,
                other => panic!("{other:?}"),
            },
        );
        assert_eq!(asked.result.outcome, StepOutcome::Unmatched);
        let said = reply_speech::sentence(Some(asked.result.outcome), None, true);
        assert_eq!(said, reply_speech::WHICH_ONE);
        assert_ne!(said, reply_speech::FAILED, "it waits for a choice");
        assert!(!said.contains("Paint"), "no app label is spoken: {said}");
    }

    #[test]
    fn an_answer_that_still_names_several_windows_opens_nothing_and_asks_again() {
        let mut pc = Pc {
            windows: vec![
                window(1, "Untitled - Notepad", "notepad.exe"),
                window(2, "Untitled - Notepad", "notepad.exe"),
            ],
            ..Pc::default()
        };
        let mut choosing = None;
        let answer = |pc: &mut Pc, choosing: &mut Option<Choosing>, text: &str| {
            run(Proceed::Act, Answer::Approved, &|| false, |people| {
                let end = match choosing.take() {
                    None => quick_open(pc, people, "Notepad", true),
                    Some(pending) => pending.answer(pc, people, text),
                };
                match end {
                    QuickEnd::Asked(result, pending) => {
                        *choosing = Some(pending);
                        result
                    }
                    QuickEnd::Done(result, _) => result,
                    QuickEnd::NotFound => panic!("found"),
                }
            })
        };
        answer(&mut pc, &mut choosing, "switch to Notepad");
        let again = answer(&mut pc, &mut choosing, "Untitled - Notepad");
        assert!(pc.carried.is_empty(), "a shared title opens nothing");
        assert!(again.result.message.contains("Which one?"));
        answer(&mut pc, &mut choosing, "2");
        let [Opening::Switch(chosen)] = pc.carried.as_slice() else {
            panic!("{:?}", pc.carried);
        };
        assert_eq!(chosen.window.handle, 2);
    }

    #[test]
    fn a_quick_switch_logs_the_window_by_its_program_never_its_title() {
        let mut pc = Pc {
            windows: vec![window(
                1,
                "Personnel SyntheticTitle - Notepad",
                "notepad.exe",
            )],
            ..Pc::default()
        };
        let ran = run(Proceed::Act, Answer::Approved, &|| false, |people| {
            done(quick_open(&mut pc, people, "Notepad", true))
        });
        assert_eq!(pc.carried.len(), 1);
        assert!(
            ran.logged[0].contains("switch to the notepad window"),
            "{:?}",
            ran.logged
        );
        assert!(
            !ran.logged
                .iter()
                .any(|line| line.contains("SyntheticTitle"))
        );
    }

    #[test]
    fn a_quick_open_never_logs_a_mail_drafts_recipient_or_words() {
        let draft = "mailto:review@example.test?body=SyntheticDraftBody";
        let mut pc = Pc {
            openings: vec![(draft, Ok(launch(draft)))],
            ..Pc::default()
        };
        let ran = run(Proceed::Act, Answer::Approved, &|| false, |people| {
            done(quick_open(&mut pc, people, draft, false))
        });
        assert_eq!(pc.carried.len(), 1);
        assert!(
            ran.logged[0].contains("open \"mailto:[draft hidden]\""),
            "{:?}",
            ran.logged
        );
        assert!(
            !ran.logged[0].contains("SyntheticDraftBody") && !ran.logged[0].contains("review@")
        );
    }

    #[test]
    fn a_name_nothing_has_goes_on_to_the_grammar_or_the_planner() {
        let mut pc = Pc::default();
        let mut end = None;
        run(Proceed::Act, Answer::Approved, &|| false, |people| {
            end = Some(quick_open(&mut pc, people, "Photoshop", false));
            quick_result(StepOutcome::Unmatched, "")
        });
        assert_eq!(end, Some(QuickEnd::NotFound));
    }

    #[test]
    fn open_x_opens_the_app_unless_a_control_has_exactly_that_name() {
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>()
        };
        assert!(opens_app("Word", &names(&["Word wrap", "Font"])));
        assert!(opens_app("Excel", &names(&["Export to Excel"])));
        assert!(opens_app("Spotify", &names(&["Spotify Premium"])));
        assert!(!opens_app("File", &names(&["File", "Edit"])));
        assert!(!opens_app("settings", &names(&["Settings"])));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::correction::CorrectionLine;
    use howlpc::{
        actions::{
            contract::{ActionError, Receipt},
            gesture::{
                Click, Effect, Field, GestureError, GestureExecutor, GestureReport, MenuSource,
                Method, OpenedMenu,
            },
        },
        brain::models::SettingsFile,
        llm::{LocalInstall, LocalModelConfig, catalog::QWEN3_5_4B},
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
        /// The title every read after the first shows, as when a dialog closes.
        title_after_first_read: Option<String>,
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
        /// What every control holds now, read at each look, and unreadable when `None`;
        /// unset, `texts` decides.
        live_value: Option<Rc<RefCell<Option<String>>>>,
        /// Whether the focused control is a password field; unreadable when unset.
        focus: Option<Rc<Cell<bool>>>,
        /// Typing delivers its text, then fails, as a partly accepted SendInput does.
        typing_fails_after_delivery: bool,
        /// Acting on the control with this name fails before anything is sent, as on a
        /// disabled button.
        refuses: Option<&'static str>,
        /// A drag fails this way instead of running.
        drag_fails: Option<GestureError>,
        /// The route each action ran on.
        routes: Vec<Route>,
        /// Its window handle, when the test tells windows apart by it.
        handle: Option<u64>,
        /// Its own pixels, captured instead of the desk's canvas.
        pixels: Option<Frame>,
    }

    impl Window {
        fn new(title: &str, controls: &[(Role, &'static str)], log: &Log) -> Self {
            let base = title.len() as i32 * 100;
            Self {
                title: title.into(),
                title_after_first_read: None,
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
                live_value: None,
                focus: None,
                typing_fails_after_delivery: false,
                refuses: None,
                drag_fails: None,
                routes: Vec::new(),
                handle: None,
                pixels: None,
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
            if self.version > 1
                && let Some(title) = self.title_after_first_read.take()
            {
                self.title = title;
            }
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
            if let Some(value) = &self.live_value {
                return value.borrow().clone();
            }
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
        fn window_id(&mut self) -> Option<u64> {
            self.handle
        }

        fn execute(&mut self, action: &UiAction, route: Route) -> Result<Receipt, ActionError> {
            self.routes.push(route);
            let (_, _, name) = self
                .at(action.target)
                .ok_or(ActionError::StaleTarget)?
                .clone();
            let (verb, kind) = match &action.operation {
                Operation::Invoke => ("click".to_owned(), ChangeKind::Invoked),
                Operation::DoubleClick => ("double-click".to_owned(), ChangeKind::Invoked),
                Operation::Focus => ("focus".to_owned(), ChangeKind::FocusChanged),
                Operation::SetValue(text) => {
                    (format!("type {text:?} into"), ChangeKind::ValueChanged)
                }
                other => (format!("{other:?}"), ChangeKind::StateChanged),
            };
            if self.refuses == Some(name.as_str()) {
                return Err(ActionError::Unavailable);
            }
            self.log.borrow_mut().push(format!("{verb} {name}"));
            if self.typing_fails_after_delivery
                && matches!(action.operation, Operation::SetValue(_))
            {
                return Err(ActionError::Interrupted);
            }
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

        fn gestures(&mut self) -> Option<&mut dyn GestureExecutor> {
            Some(self)
        }
    }

    /// A drag moves its source out of the window, unless the window is silent: then
    /// nothing moves. Other gestures are not used here.
    impl GestureExecutor for Window {
        fn click(
            &mut self,
            _: ElementRef,
            _: Click,
            _: &dyn Fn() -> bool,
        ) -> Result<GestureReport, GestureError> {
            Err(GestureError::Unavailable)
        }

        fn drag(
            &mut self,
            from: ElementRef,
            to: ElementRef,
            _: &dyn Fn() -> bool,
        ) -> Result<GestureReport, GestureError> {
            let (source, onto) = match (self.at(from), self.at(to)) {
                (Some(source), Some(onto)) => (source.clone(), onto.2.clone()),
                _ => return Err(GestureError::StaleTarget),
            };
            if let Some(error) = self.drag_fails {
                return Err(error);
            }
            self.log
                .borrow_mut()
                .push(format!("drag {} onto {onto}", source.2));
            if !self.silent {
                self.controls.retain(|control| control.0 != source.0);
            }
            Ok(GestureReport {
                method: Method::Input,
                expected: Effect::Dropped,
                observed: !self.silent,
            })
        }

        fn slide(&mut self, _: ElementRef, _: f64) -> Result<GestureReport, GestureError> {
            Err(GestureError::Unavailable)
        }

        fn slides(&mut self, _: ElementRef) -> bool {
            false
        }

        fn open_menu(
            &mut self,
            _: MenuSource,
            _: &dyn Fn() -> bool,
        ) -> Result<OpenedMenu, GestureError> {
            Err(GestureError::Unavailable)
        }

        fn choose(
            &mut self,
            _: ElementRef,
            _: &dyn Fn() -> bool,
        ) -> Result<GestureReport, GestureError> {
            Err(GestureError::Unavailable)
        }

        fn close_menu(&mut self) {}

        fn is_password(&mut self, field: Field) -> Option<bool> {
            match field {
                Field::Control(element) => self
                    .at(element)
                    .map(|(_, _, name)| name.contains("Password")),
                _ => Some(false),
            }
        }
    }

    struct FakeDesk {
        windows: Vec<Window>,
        current: usize,
        log: Log,
        /// Shared, so a test can move the focus while an action is outlined.
        focused_password: Rc<Cell<bool>>,
        /// The keyboard focus is outside the window the first time this key is pressed.
        focus_outside_for: Option<&'static str>,
        /// The first press of this key is delivered, then reported as failed, as a
        /// partly accepted SendInput is.
        fails_after_delivery: Option<&'static str>,
        /// A press is reported as having changed the window.
        press_changes: bool,
        /// The window's pixels, for a model that sees.
        canvas: Option<Canvas>,
        /// No app window is in front until an app is opened.
        nothing_in_front: bool,
        nowhere: NoWindow,
        /// What opening an app by this name really starts, as a Start menu entry's
        /// shortcut says; an app not listed starts its own program.
        starts: Vec<(&'static str, &'static str)>,
        /// Titles of windows closed so far, such as while a question was open.
        closed: Rc<RefCell<Vec<String>>>,
        /// Looking up what an open comes to fails.
        lookup_fails: bool,
        /// When set, the open windows: opens resolve and the list names them as
        /// [`open::running`] and [`open::selectors`] do.
        selector_windows: Vec<WindowInfo>,
        /// Opening this app starts it, but no window of it is found.
        starts_without_window: Option<&'static str>,
        /// Every picture put on the fake clipboard, in order.
        copied: Vec<Frame>,
    }

    /// A custom-drawn window: its pixels, what UI Automation finds at any point of it,
    /// and whether point actions change it.
    struct Canvas {
        frame: Frame,
        found: Option<Found>,
        /// Found instead in the right half of the window, when set.
        found_right: Option<Found>,
        /// What OCR reads around any point; `None` when it cannot read.
        text: Option<String>,
        /// The window paints near a point while OCR reads there.
        repaints_when_read: bool,
        still: bool,
        /// A hover tint over the 10 by 10 pixels from this point fades back to white as
        /// the pointer leaves it for a point action's own spot.
        fades: Option<Point>,
    }

    impl Canvas {
        fn blank(width: u32, height: u32) -> Self {
            Self {
                frame: Frame {
                    width,
                    height,
                    bgra: vec![255; width as usize * height as usize * 4],
                },
                found: Some(Found {
                    name: String::new(),
                    role: Role::Other,
                    identity: Some(vec![-1]),
                    password: Some(false),
                    click_target: false,
                }),
                found_right: None,
                text: Some(String::new()),
                repaints_when_read: false,
                still: false,
                fades: None,
            }
        }
    }

    impl FakeDesk {
        fn window(&self) -> &Window {
            &self.windows[self.current]
        }
    }

    impl Desk for FakeDesk {
        fn protected(&self, program: &str) -> bool {
            program.starts_with(r"C:\Windows\System32\")
                || program.starts_with(r"C:\Program Files\")
        }

        fn scope(&mut self) -> &mut dyn Scope {
            if self.nothing_in_front {
                return &mut self.nowhere;
            }
            &mut self.windows[self.current]
        }

        fn opening(&mut self, app: &str) -> Result<Opening, String> {
            if !self.selector_windows.is_empty() {
                return open::running(app, &self.selector_windows)
                    .map(Opening::Switch)
                    .map_err(|error| open::refusal(app, &error));
            }
            if self.lookup_fails || self.closed.borrow().iter().any(|closed| closed == app) {
                return Err(format!("No open window is \"{app}\"."));
            }
            if let Some(open) = self.windows.iter().position(|window| window.title == app) {
                let program = app.rsplit(" - ").next().unwrap_or(app);
                return Ok(Opening::Switch(WindowInfo {
                    window: howlpc::actions::desktop::WindowRef {
                        handle: open,
                        process_id: open as u32,
                        thread_id: 1,
                    },
                    title: app.into(),
                    class: "Main".into(),
                    process: format!("{program}.exe"),
                    owner: None,
                }));
            }
            let runs = self
                .starts
                .iter()
                .find(|(name, _)| *name == app)
                .map_or_else(
                    || format!(r"C:\Program Files\{app}\{app}.exe"),
                    |(_, runs)| runs.to_string(),
                );
            let spec = match runs.contains('!') {
                true => howlpc::actions::desktop::AppSpec::Shell {
                    target: format!(r"shell:AppsFolder\{runs}"),
                    window: howlpc::actions::desktop::ShellWindow::App(runs.clone()),
                },
                false => howlpc::actions::desktop::AppSpec::Name(app.into()),
            };
            Ok(Opening::Launch { app: spec, runs })
        }

        fn open(
            &mut self,
            app: &str,
            _opening: &Opening,
        ) -> Result<(bool, Option<WindowView>), Unopened> {
            self.log.borrow_mut().push(format!("open {app}"));
            if self.starts_without_window == Some(app) {
                return Err(Unopened::NoWindow(format!(
                    "{app} started, but its window was not found"
                )));
            }
            let index = self
                .windows
                .iter()
                .position(|window| window.title.contains(app))
                .ok_or_else(|| Unopened::Refused(format!("{app} is not installed")))?;
            self.current = index;
            self.nothing_in_front = false;
            Ok((
                true,
                Some(WindowView {
                    title: self.windows[index].title.clone(),
                    class: String::new(),
                    process: format!("{}.exe", app.to_lowercase()),
                }),
            ))
        }

        fn switch(&mut self, window: &str) -> Result<(bool, String), String> {
            self.log.borrow_mut().push(format!("switch to {window}"));
            self.current = self
                .windows
                .iter()
                .position(|open| open.title == window)
                .ok_or_else(|| format!("No open window is \"{window}\"."))?;
            let program = window.rsplit(" - ").next().unwrap_or(window);
            Ok((true, format!("{program}.exe")))
        }

        fn windows(&mut self) -> Vec<String> {
            if !self.selector_windows.is_empty() {
                return open::selectors(&self.selector_windows);
            }
            if self.nothing_in_front {
                return Vec::new();
            }
            let front = self.window().title.clone();
            let closed = self.closed.borrow();
            std::iter::once(front.clone())
                .chain(
                    self.windows
                        .iter()
                        .map(|window| window.title.clone())
                        .filter(|title| *title != front),
                )
                .filter(|title| !closed.contains(title))
                .collect()
        }

        fn window_in_front(&self) -> bool {
            !self.nothing_in_front
        }

        fn scope_window(&mut self) -> Option<(WindowView, usize)> {
            (!self.nothing_in_front).then(|| {
                let window = &self.windows[self.current];
                let program = window.title.rsplit(" - ").next().unwrap_or_default();
                let view = WindowView {
                    title: window.title.clone(),
                    class: String::new(),
                    process: format!("{program}.exe"),
                };
                (view, self.current)
            })
        }

        fn press(&mut self, chord: &Chord) -> Result<bool, PressRefused> {
            if self.nothing_in_front {
                return Err(PressRefused::Other("no app window is in front".into()));
            }
            let outside = self
                .focus_outside_for
                .take_if(|key| key.parse::<Chord>().ok() == Some(*chord))
                .is_some();
            press_check(chord, !outside, Some(self.focused_password.get()))?;
            self.log.borrow_mut().push(format!("press {chord}"));
            if self
                .fails_after_delivery
                .take_if(|key| key.parse::<Chord>().ok() == Some(*chord))
                .is_some()
            {
                return Err(PressRefused::Interrupted(format!(
                    "Windows took only part of {chord}"
                )));
            }
            Ok(self.press_changes)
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
            (!self.nothing_in_front).then(|| self.focused_password.get())
        }

        fn capture(&mut self) -> Result<Frame, String> {
            if self.focused_password.get() {
                return Err("a password field has the keyboard focus".into());
            }
            if let Some(pixels) = &self.window().pixels {
                return Ok(pixels.clone());
            }
            let canvas = self.canvas.as_ref().ok_or("no pixels")?;
            self.log.borrow_mut().push("capture".into());
            Ok(canvas.frame.clone())
        }

        fn spot(&mut self, at: Point, size: (u32, u32)) -> Result<Spot, String> {
            let canvas = self.canvas.as_ref().ok_or("no pixels")?;
            if (canvas.frame.width, canvas.frame.height) != size {
                return Err("the window changed size since the screenshot".into());
            }
            Ok(Spot {
                screen: (at.x as i32 + 100, at.y as i32 + 50),
                found: canvas
                    .found_right
                    .clone()
                    .filter(|_| at.x >= canvas.frame.width / 2)
                    .or_else(|| canvas.found.clone()),
            })
        }

        fn text_at(&mut self, at: Point) -> Option<String> {
            let canvas = self.canvas.as_mut()?;
            if canvas.repaints_when_read {
                let width = canvas.frame.width as usize;
                for y in at.y as usize..at.y as usize + 10 {
                    for x in at.x as usize..at.x as usize + 10 {
                        canvas.frame.bgra[(y * width + x) * 4..][..3].copy_from_slice(&[0, 0, 0]);
                    }
                }
            }
            canvas.text.clone()
        }

        fn copy_picture(&mut self, picture: &Frame) -> Result<(), String> {
            self.copied.push(picture.clone());
            Ok(())
        }

        fn point(
            &mut self,
            at: Point,
            pointer: Pointer,
            _size: (u32, u32),
            _spots: &[Spot],
            chosen: &Frame,
            _stop: &dyn Fn() -> bool,
        ) -> Result<Option<PointEffect>, String> {
            let canvas = self.canvas.as_mut().ok_or("no pixels")?;
            if vision::changed_near(chosen, &canvas.frame, &[(at.x, at.y)], NEAR_POINT) {
                return Err("the window changed near the point since the screenshot".into());
            }
            self.log
                .borrow_mut()
                .push(format!("point {pointer:?} at {},{}", at.x, at.y));
            if canvas.still {
                return Ok(None);
            }
            let width = canvas.frame.width as usize;
            if let Some(faded) = canvas.fades.take() {
                for y in faded.y as usize..faded.y as usize + 10 {
                    for x in faded.x as usize..faded.x as usize + 10 {
                        canvas.frame.bgra[(y * width + x) * 4..][..3].fill(255);
                    }
                }
            }
            let before = canvas.frame.clone();
            for y in at.y as usize..at.y as usize + 10 {
                for x in at.x as usize..at.x as usize + 10 {
                    canvas.frame.bgra[(y * width + x) * 4..][..3].copy_from_slice(&[0, 0, 255]);
                }
            }
            Ok(Some(PointEffect {
                before,
                after: canvas.frame.clone(),
            }))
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
        /// This window closes while a step question is open.
        close_while_asked: Option<&'static str>,
        /// The user turned on Drive mode.
        drive: bool,
        /// How long the Stop check takes, to model a loaded machine.
        slow_stop: Option<Duration>,
        /// A correction the user gives while the task runs, pushed at the outline of
        /// this act (1-based) with this text.
        correction: Option<(CorrectionLine, usize, String)>,
        /// A correction the user gives while the copy's clipboard notice is up.
        correct_at_notice: Option<(CorrectionLine, String)>,
        /// The text is pushed into this line when a step question is asked, as the
        /// user saying "yes" while the question is open.
        correct_on_ask: Option<CorrectionLine>,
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
                focus_outside_for: None,
                fails_after_delivery: None,
                press_changes: false,
                canvas: None,
                nothing_in_front: false,
                nowhere: NoWindow,
                starts: Vec::new(),
                closed: Rc::default(),
                lookup_fails: false,
                selector_windows: Vec::new(),
                starts_without_window: None,
                copied: Vec::new(),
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
                close_while_asked: None,
                drive: false,
                slow_stop: None,
                correction: None,
                correct_at_notice: None,
                correct_on_ask: None,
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
            self.run_inbox(
                task,
                model,
                answer,
                stop_after,
                &mut (),
                &CorrectionLine::default(),
            )
        }

        /// [`Rig::run_answering`], with `inbox` delivering corrections while the task
        /// runs, and `line` the same correction line the tray shares with it.
        fn run_inbox(
            &mut self,
            task: &mut PlanTask,
            model: &mut dyn Model,
            answer: Answer,
            stop_after: usize,
            inbox: &mut dyn Inbox,
            line: &CorrectionLine,
        ) -> Ended {
            let shown = Cell::new(0);
            let stop = self.stop.clone();
            let stopped_while_asked = Cell::new(false);
            let slow_stop = self.slow_stop;
            let stopped = || {
                if let Some(slow) = slow_stop {
                    std::thread::sleep(slow);
                }
                shown.get() >= stop_after || stop.get() || stopped_while_asked.get()
            };
            let mut presenter = Recorder {
                previews: &mut self.previews,
                logged: &self.logged,
                shown: &shown,
                stop_after,
                focus: self
                    .focus_moves_to_password
                    .then(|| self.desk.focused_password.clone()),
                drive: self.drive,
                correction: self.correction.take(),
                correct_at_notice: self.correct_at_notice.take(),
            };
            let questions = &mut self.questions;
            let stop_while_asked = self.stop_while_asked;
            let closes = self.close_while_asked;
            let closed = self.desk.closed.clone();
            let correct_on_ask = self.correct_on_ask.clone();
            let mut ask = |question: &Question| {
                questions.push(question.clone());
                if let Some(line) = &correct_on_ask {
                    line.push("yes");
                }
                closed.borrow_mut().extend(closes.map(str::to_owned));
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
                inbox,
                line,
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
        drive: bool,
        /// A correction to push before this outline (1-based) plays.
        correction: Option<(CorrectionLine, usize, String)>,
        /// A correction to push while the copy's clipboard notice is up.
        correct_at_notice: Option<(CorrectionLine, String)>,
    }

    impl Presenter for Recorder<'_> {
        fn stopped(&self) -> bool {
            false
        }

        fn paused(&self) -> bool {
            false
        }

        fn drive(&self) -> bool {
            self.drive
        }

        fn about_to_act(&mut self, preview: &Preview) -> Proceed {
            if let Some(focus) = &self.focus {
                focus.set(true);
            }
            self.previews.push(preview.text.clone());
            self.shown.set(self.shown.get() + 1);
            if let Some((line, at, text)) = &self.correction
                && *at == self.shown.get()
            {
                line.push(text);
            }
            if let Some((line, text)) = &self.correct_at_notice
                && preview.text.ends_with(COPIED)
            {
                line.push(text);
            }
            (self.shown.get() < self.stop_after).into()
        }

        fn step_done(&mut self, clause: &str, report: &Report, typed: &Typed) {
            self.logged
                .borrow_mut()
                .push(Entry::step_after(clause, report, typed));
        }

        fn step_done_naming(&mut self, clause: &str, report: &Report, control: &str) {
            self.logged.borrow_mut().push(Entry {
                instruction: clause.to_owned(),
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

    /// Typed text given while a task runs goes to that task as a correction, and the
    /// activity log records it masked, instead of being turned away.
    #[test]
    fn typed_text_during_a_task_becomes_a_correction() {
        let mut rig = Rig::new();
        let line = CorrectionLine::default();
        line.begin();
        let mut planned = task("fill in the form and send it");
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The name is filled"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
                r#"{"step":2,"goal":"The message is sent"}"#,
                r#"{"act":2,"step":2,"do":"click","control":3}"#,
            ],
            &[
                r#"{"cancel":2}"#,
                r#"{"done":"Filled in the name; nothing was sent."}"#,
            ],
        ]);
        // The correction comes while the task works: after the first step played,
        // before the second.
        rig.correction = Some((line.clone(), 2, "actually, use the Clear button".into()));
        let ended = rig.run_inbox(
            &mut planned,
            &mut model,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );

        assert!(
            model.prompts[1]
                .user
                .contains("actually, use the Clear button"),
            "{}",
            model.prompts[1].user
        );
        assert!(
            rig.log_lines()
                .iter()
                .any(|logged| logged.contains("Correction received")),
            "{:?}",
            rig.log_lines()
        );
        assert!(
            !rig.log_lines()
                .iter()
                .any(|logged| logged.contains("Clear button")),
            "the correction's words are never logged: {:?}",
            rig.log_lines()
        );
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified),
            "{}",
            ended.result.message
        );
    }

    /// A correction mid-reply: the steps already played stay, the queued ones can be
    /// replaced or cancelled, and the model plans again with the correction.
    #[test]
    fn a_correction_replaces_steps_not_yet_played_and_keeps_played_ones() {
        let mut rig = Rig::new();
        let line = CorrectionLine::default();
        line.begin();
        let mut planned = task("fill in the form and send it");
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The name is filled"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
                r#"{"step":2,"goal":"The message is sent"}"#,
                r#"{"act":2,"step":2,"do":"click","control":3}"#,
            ],
            &[
                r#"{"cancel":2}"#,
                r#"{"step":3,"goal":"The email is filled"}"#,
                r#"{"act":3,"step":3,"do":"type","control":2,"text":"asha@work.example"}"#,
                r#"{"done":"Filled in the name and the work email; nothing was sent."}"#,
            ],
        ]);
        // The correction comes after act 1 played, before act 2.
        rig.correction = Some((line.clone(), 2, "actually, use my work email".into()));
        let ended = rig.run_inbox(
            &mut planned,
            &mut model,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );

        let actions = rig.actions();
        assert!(
            actions.iter().any(|action| action.contains("into Name")),
            "the played step stays played: {actions:?}"
        );
        assert!(
            !actions.iter().any(|action| action.contains("Send message")),
            "the queued step did not play: {actions:?}"
        );
        let next = &model.prompts[1].user;
        assert!(next.contains("step 1 done"), "{next}");
        assert!(next.contains("step 2 queued"), "{next}");
        assert!(next.contains("actually, use my work email"), "{next}");
        assert!(
            actions.iter().any(|action| action.contains("into Email")),
            "the replaced plan ran: {actions:?}"
        );
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
    }

    /// While a question is open, text answers it as before and is never a correction.
    #[test]
    fn text_during_an_open_question_answers_it_not_corrects() {
        let mut rig = Rig::new();
        let mut planned = task("email Asha");
        let mut asking = model(&[&[r#"{"ask":"Which Asha: work or home?"}"#]]);
        let line = CorrectionLine::default();
        line.begin();
        let asked = rig.run_inbox(
            &mut planned,
            &mut asking,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );
        assert!(asked.asked, "{}", asked.result.message);
        // The request is over while the question waits, so its line ends.
        line.end();
        assert!(
            !line.push("work"),
            "the text answers the question, not the inbox"
        );

        planned.instruct("work");
        let mut answering = model(&[&[r#"{"done":"Chose the work address."}"#]]);
        let ended = rig.run(&mut planned, &mut answering, true, usize::MAX);
        assert!(
            answering.prompts[0]
                .user
                .contains("Instruction 2 (later): work"),
            "{}",
            answering.prompts[0].user
        );
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
    }

    /// A correction that says yes never approves the question the task is asking.
    #[test]
    fn a_correction_saying_yes_does_not_approve_a_pending_question() {
        let mut rig = Rig::new();
        let line = CorrectionLine::default();
        line.begin();
        rig.correct_on_ask = Some(line.clone());
        let mut planned = task("send the message");
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The message is sent"}"#,
            r#"{"act":1,"step":1,"do":"click","control":3}"#,
        ]]);
        let ended = rig.run_inbox(
            &mut planned,
            &mut model,
            Answer::Declined,
            usize::MAX,
            &mut line.clone(),
            &line,
        );

        assert_eq!(rig.questions.len(), 1, "the question was still asked");
        assert_eq!(ended.result.outcome, StepOutcome::Stopped);
        assert!(
            ended.result.message.contains("declined"),
            "{}",
            ended.result.message
        );
    }

    /// Delivers a correction, then asks to stop on the next poll, as Esc twice does.
    struct CorrectThenStop {
        stop: Rc<Cell<bool>>,
        corrected: bool,
    }

    impl Inbox for CorrectThenStop {
        fn poll(&mut self) -> Option<String> {
            if !self.corrected {
                self.corrected = true;
                return Some("actually, use the other one".into());
            }
            self.stop.set(true);
            None
        }

        fn stopped(&mut self) -> bool {
            self.stop.get()
        }
    }

    #[test]
    fn esc_twice_stops_after_a_correction() {
        let mut rig = Rig::new();
        let mut planned = task("fill in the form");
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The name is filled"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            ],
            &[r#"{"done":"Never reached."}"#],
        ]);
        let mut inbox = CorrectThenStop {
            stop: rig.stop.clone(),
            corrected: false,
        };
        let ended = rig.run_inbox(
            &mut planned,
            &mut model,
            Answer::Approved,
            usize::MAX,
            &mut inbox,
            &CorrectionLine::default(),
        );

        assert_eq!(ended.result.outcome, StepOutcome::Stopped);
        assert!(
            ended.result.message.contains("Stopped"),
            "{}",
            ended.result.message
        );
    }

    /// A model that pushes a correction into the task's line just before its reply,
    /// as a correction given while the model writes arrives.
    struct CorrectingModel {
        inner: ScriptedModel,
        line: CorrectionLine,
        text: String,
        push_on_reply: usize,
    }

    impl Model for CorrectingModel {
        fn sees_images(&self) -> bool {
            self.inner.sees_images()
        }

        fn follows_grammar(&self) -> bool {
            self.inner.follows_grammar()
        }

        fn reply<'a>(
            &'a mut self,
            prompt: &Prompt,
        ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
            if self.push_on_reply > 0 {
                self.push_on_reply -= 1;
                self.line.push(&self.text);
            }
            self.inner.reply(prompt)
        }
    }

    /// A correction given before the task runs, while the local model is still
    /// loading (the tray opens the line then), is kept, not cleared when the task
    /// starts, and reaches the first turn. A task is never told it is a quick command.
    #[test]
    fn a_correction_while_the_local_model_loads_is_taken() {
        let mut rig = Rig::new();
        let line = CorrectionLine::default();
        // The tray opens the line before the model loads, and the user corrects
        // while it loads.
        line.begin();
        assert!(line.push("actually, use the other file"));
        let mut planned = task("open the file");
        let mut model = model(&[&[r#"{"done":"Opened the other file."}"#]]);
        rig.run_inbox(
            &mut planned,
            &mut model,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );

        assert!(
            model.prompts[0]
                .user
                .contains("actually, use the other file"),
            "{}",
            model.prompts[0].user
        );
        assert!(
            rig.log_lines()
                .iter()
                .any(|logged| logged.contains("Correction received")),
            "{:?}",
            rig.log_lines()
        );
        assert!(
            !rig.log_lines()
                .iter()
                .any(|logged| logged.contains(crate::correction::QUICK_COMMAND)),
            "a planner task is never refused as a quick command: {:?}",
            rig.log_lines()
        );
    }

    /// A correction given while an action is outlined stops that action from playing:
    /// the model's next turn decides what happens instead.
    #[test]
    fn a_correction_at_an_outline_stops_that_action_from_playing() {
        let mut rig = Rig::new();
        let line = CorrectionLine::default();
        let mut planned = task("fill in the form");
        let mut typing = model(&[
            &[
                r#"{"step":1,"goal":"The name is filled"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            ],
            &[r#"{"cancel":1}"#, r#"{"done":"Left the name empty."}"#],
        ]);
        // "Don't type anything" comes while the type action is outlined.
        rig.correction = Some((line.clone(), 1, "don't type anything".into()));
        rig.run_inbox(
            &mut planned,
            &mut typing,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );

        assert!(
            rig.actions().is_empty(),
            "the outlined action did not play: {:?}",
            rig.actions()
        );
        assert!(
            typing.prompts[1].user.contains("don't type anything"),
            "{}",
            typing.prompts[1].user
        );

        // The same for a key press, which the window-level path outlines.
        let mut rig = Rig::new();
        let line = CorrectionLine::default();
        let mut planned = task("press the keys");
        let mut pressing = model(&[
            &[
                r#"{"step":1,"goal":"The keys are pressed"}"#,
                r#"{"act":1,"step":1,"do":"press","keys":"ctrl+a"}"#,
            ],
            &[r#"{"cancel":1}"#, r#"{"done":"Pressed nothing."}"#],
        ]);
        rig.correction = Some((line.clone(), 1, "don't press anything".into()));
        rig.run_inbox(
            &mut planned,
            &mut pressing,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );

        assert!(
            rig.actions().is_empty(),
            "the outlined key press did not run: {:?}",
            rig.actions()
        );
    }

    /// A correction given during the reply before an ask is kept for the turn after
    /// the answer, never lost at the boundary and never answering the question.
    #[test]
    fn a_correction_before_an_ask_reaches_the_turn_after_the_answer() {
        let mut rig = Rig::new();
        let line = CorrectionLine::default();
        let mut planned = task("email Asha");
        let mut correcting = CorrectingModel {
            inner: model(&[
                &[r#"{"ask":"Which Asha: work or home?"}"#],
                &[r#"{"done":"Emailed her."}"#],
            ]),
            line: line.clone(),
            text: "actually, her work address".into(),
            push_on_reply: 1,
        };
        let asked = rig.run_inbox(
            &mut planned,
            &mut correcting,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );
        assert!(asked.asked, "{}", asked.result.message);
        // The user answers; the kept task runs again with the correction too.
        planned.task.instruct("work");
        rig.run_inbox(
            &mut planned,
            &mut correcting,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );

        let next = &correcting.inner.prompts[1].user;
        assert!(next.contains("actually, her work address"), "{next}");
        assert!(next.contains("work"), "{next}");
        assert!(
            rig.log_lines()
                .iter()
                .any(|logged| logged.contains("Correction received")),
            "{:?}",
            rig.log_lines()
        );
    }

    /// A correction given during the reply before done gets the model one more turn
    /// with it, instead of the task finishing and dropping it.
    #[test]
    fn a_correction_before_done_gets_one_more_turn() {
        let mut rig = Rig::new();
        let line = CorrectionLine::default();
        let mut planned = task("tidy the desk");
        let mut correcting = CorrectingModel {
            inner: model(&[
                &[r#"{"done":"Tidied."}"#],
                &[r#"{"done":"Tidied, with the correction."}"#],
            ]),
            line: line.clone(),
            text: "actually, use the second shelf".into(),
            push_on_reply: 1,
        };
        let ended = rig.run_inbox(
            &mut planned,
            &mut correcting,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );

        assert_eq!(
            correcting.inner.prompts.len(),
            2,
            "the model was asked again"
        );
        assert!(
            correcting.inner.prompts[1]
                .user
                .contains("actually, use the second shelf"),
            "{}",
            correcting.inner.prompts[1].user
        );
        assert!(
            rig.log_lines()
                .iter()
                .any(|logged| logged.contains("Correction received")),
            "{:?}",
            rig.log_lines()
        );
        assert!(!ended.asked);
    }

    /// The correction's log line never holds a window caption the planner has seen.
    #[test]
    fn the_correction_log_line_holds_no_private_caption() {
        let caption = "Invoice 2026 - Private Bank";
        let mut rig = Rig::new();
        rig.desk.windows[0].title = caption.into();
        let line = CorrectionLine::default();
        let mut planned = task("pay the invoice");
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The name is filled"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            ],
            &[r#"{"done":"Filled in the name."}"#],
        ]);
        rig.correction = Some((line.clone(), 1, format!("actually use {caption}")));
        rig.run_inbox(
            &mut planned,
            &mut model,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );

        for logged in rig.log_lines() {
            assert!(!logged.contains(caption), "{logged}");
        }
        assert!(
            rig.log_lines()
                .iter()
                .any(|logged| logged.contains("Correction received")),
            "the correction was delivered: {:?}",
            rig.log_lines()
        );
    }

    /// The correction's log line never holds text the task types only afterwards: the
    /// line is written when it is delivered, so a later type cannot hide it.
    #[test]
    fn the_correction_log_line_holds_no_value_the_task_types_next() {
        let typed = "rene@work.example";
        let mut rig = Rig::new();
        let line = CorrectionLine::default();
        let mut planned = task("fill in the form");
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The name is filled"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            ],
            &[
                r#"{"cancel":1}"#,
                r#"{"step":2,"goal":"The email is filled"}"#,
                r#"{"act":2,"step":2,"do":"type","control":2,"text":"rene@work.example"}"#,
            ],
            &[r#"{"done":"Filled in the email."}"#],
        ]);
        rig.correction = Some((line.clone(), 1, format!("actually use {typed}")));
        rig.run_inbox(
            &mut planned,
            &mut model,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );

        assert!(
            rig.actions()
                .iter()
                .any(|action| action.contains("into Email")),
            "the task typed it: {:?}",
            rig.actions()
        );
        for logged in rig.log_lines() {
            assert!(!logged.contains(typed), "{logged}");
        }
    }

    /// The correction's log line never holds a value a field already held, which the
    /// typed record does not know.
    #[test]
    fn the_correction_log_line_holds_no_existing_field_value() {
        let value = "Halvorsen 48291375";
        let mut rig = Rig::new();
        let name = rig.desk.windows[0].controls[0].0;
        rig.desk.windows[0].texts = vec![(name, value.into())];
        let line = CorrectionLine::default();
        let mut planned = task("check the account");
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The name is filled"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            ],
            &[r#"{"done":"Checked."}"#],
        ]);
        rig.correction = Some((line.clone(), 1, format!("the account is {value}")));
        rig.run_inbox(
            &mut planned,
            &mut model,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );

        for logged in rig.log_lines() {
            assert!(!logged.contains(value), "{logged}");
        }
    }

    /// A window that draws its own canvas: UI Automation finds no controls in it, and
    /// its client area is 2560x1440 pixels.
    fn canvas_rig() -> Rig {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new("Untitled - Sketch", &[], &rig.log);
        rig.desk.canvas = Some(Canvas::blank(2560, 1440));
        rig
    }

    fn drag_square() -> ScriptedModel {
        model(&[
            &[
                r#"{"step":1,"goal":"The square is drawn"}"#,
                r#"{"act":1,"step":1,"do":"drag","at":[100,100],"to":[300,200],"what":"empty canvas"}"#,
            ],
            &[r#"{"done":"Drew the square."}"#],
        ])
    }

    fn pixel(canvas: &Canvas, x: usize, y: usize) -> [u8; 3] {
        let at = (y * canvas.frame.width as usize + x) * 4;
        let bgra = &canvas.frame.bgra[at..at + 3];
        [bgra[2], bgra[1], bgra[0]]
    }

    #[test]
    fn a_point_logs_no_window_caption_its_label_or_the_element_under_it_repeats() {
        let caption = "Quarterly forecast - Sketch";
        for (instruction, what, element) in [
            ("paint the square red", caption, caption),
            (
                "paint the square red",
                "Square in Quarterly forecast - Sketch",
                caption,
            ),
            (
                "in Quarterly forecast - Sketch, paint the square red",
                "blue square",
                caption,
            ),
            (
                "paint the square red",
                "Square in QUARTERLY forecast\t- sketch",
                "blue square",
            ),
            (
                "paint the square red",
                "blue square",
                "Square in Quarterly forecast|- Sketch",
            ),
        ] {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(caption, &[], &rig.log);
            let mut canvas = Canvas::blank(800, 600);
            canvas.found = Some(Found {
                name: element.into(),
                role: Role::Other,
                identity: Some(vec![77]),
                password: Some(false),
                click_target: false,
            });
            rig.desk.canvas = Some(canvas);
            let click = format!(
                r#"{{"act":1,"step":1,"do":"click","at":[100,100],"what":{}}}"#,
                serde_json::to_string(what).unwrap()
            );
            let mut model = model(&[
                &[r#"{"step":1,"goal":"The square is red"}"#, &click],
                &[r#"{"done":"Done."}"#],
            ])
            .seeing();
            rig.run(&mut task(instruction), &mut model, true, usize::MAX);
            assert!(pointed(&rig), "{:?}", rig.actions());
            let lines = rig.log_lines();
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("action: click at 100,100")),
                "{lines:#?}"
            );
            assert!(
                lines
                    .iter()
                    .all(|line| !line.to_lowercase().contains("quarterly")),
                "{lines:#?}"
            );
        }
    }

    #[test]
    fn a_point_refused_as_an_administrator_action_logs_no_window_caption() {
        let name = "Run as administrator Atlas Quarterly";
        for (caption, what, element) in [
            ("Atlas Quarterly", name, None),
            ("Atlas Quarterly", "blue button", Some(name)),
            (name, name, None),
            (name, "blue button", Some(name)),
        ] {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(caption, &[], &rig.log);
            let mut canvas = Canvas::blank(800, 600);
            canvas.found = element.map(|element| Found {
                name: element.into(),
                role: Role::Button,
                identity: Some(vec![501]),
                password: Some(false),
                click_target: true,
            });
            rig.desk.canvas = Some(canvas);
            let click =
                format!(r#"{{"act":1,"step":1,"do":"click","at":[100,100],"what":"{what}"}}"#);
            let mut model = model(&[
                &[r#"{"step":1,"goal":"Run it"}"#, &click],
                &[r#"{"done":"Done."}"#],
            ])
            .seeing();
            let ended = rig.run(
                &mut task("Click Run as administrator Atlas Quarterly"),
                &mut model,
                true,
                usize::MAX,
            );
            assert!(!pointed(&rig), "{:?}", rig.actions());
            let mut lines = rig.log_lines();
            lines.push(Entry::note(&ended.note.expect("a stop note")).line());
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("never runs administrator actions")),
                "{lines:#?}"
            );
            assert!(
                lines.iter().all(|line| !line.contains("Atlas Quarterly")),
                "{lines:#?}"
            );
        }
    }

    #[test]
    fn a_model_that_sees_gets_the_canvas_window_and_its_drag_lands_where_it_pointed() {
        let mut rig = canvas_rig();
        let mut model = drag_square().seeing();
        let ended = rig.run(&mut task("draw a square"), &mut model, true, usize::MAX);
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified),
            "{}",
            ended.result.message
        );
        let image = model.prompts[0]
            .image
            .as_ref()
            .expect("the first prompt shows the window");
        assert_eq!((image.width, image.height), (1280, 720), "long edge 1280");
        assert!(image.png.starts_with(b"\x89PNG"));
        assert!(model.prompts[0].system.contains("Seeing the window:"));
        assert!(
            rig.actions()
                .contains(&"point Drag(Point { x: 601, y: 401 }) at 201,201".into()),
            "screenshot pixels scale back to the window's: {:?}",
            rig.actions()
        );
        let canvas = rig.desk.canvas.as_ref().unwrap();
        assert_eq!(
            pixel(canvas, 205, 205),
            [255, 0, 0],
            "the window really changed"
        );
        let lines = rig.log_lines();
        let sent: Vec<&String> = lines
            .iter()
            .filter(|line| line.contains("screenshot sent to the model"))
            .collect();
        assert_eq!(
            sent.len(),
            2,
            "one per request that carried one: {lines:#?}"
        );
        assert!(sent[0].contains("instruction: a window"), "{}", sent[0]);
        assert!(
            lines.iter().all(|line| !line.contains("Untitled - Sketch")),
            "{lines:#?}"
        );
        assert!(sent[0].contains("result: 1280x720 pixels of this window only"));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("action: drag at 100,100")
                    && line.contains("result: done")),
            "{lines:#?}"
        );
    }

    #[test]
    fn the_local_model_or_a_model_that_cannot_see_is_never_shown_the_window() {
        let mut rig = canvas_rig();
        let mut model = drag_square();
        rig.run(&mut task("draw a square"), &mut model, true, usize::MAX);
        assert!(model.prompts.iter().all(|prompt| prompt.image.is_none()));
        assert!(
            model
                .prompts
                .iter()
                .all(|prompt| !prompt.system.contains(howlpc::planner::prompt::SEEING))
        );
        assert!(
            !rig.actions().iter().any(|action| action == "capture"),
            "nothing was captured"
        );
        assert!(
            !rig.actions()
                .iter()
                .any(|action| action.starts_with("point")),
            "nothing was played"
        );
        assert!(
            !rig.log_lines()
                .iter()
                .any(|line| line.contains("screenshot"))
        );
        assert!(
            model.prompts[1]
                .user
                .contains("\"drag\" needs a model that sees the screen"),
            "{}",
            model.prompts[1].user
        );
    }

    #[test]
    fn no_screenshot_is_taken_while_a_password_field_has_the_focus() {
        let mut rig = canvas_rig();
        rig.desk.focused_password.set(true);
        let mut model = model(&[&[r#"{"ask":"What should I draw?"}"#]]).seeing();
        rig.run(&mut task("draw a square"), &mut model, true, usize::MAX);
        assert_eq!(model.prompts[0].image, None);
        assert!(
            model.prompts[0]
                .user
                .contains("Screenshot: none this turn.")
        );
        assert!(
            !rig.log_lines()
                .iter()
                .any(|line| line.contains("screenshot"))
        );
    }

    #[test]
    fn a_point_action_that_changes_no_pixels_is_not_confirmed() {
        let mut rig = canvas_rig();
        rig.desk.canvas.as_mut().unwrap().still = true;
        let mut model = drag_square().seeing();
        let ended = rig.run(&mut task("draw a square"), &mut model, true, usize::MAX);
        assert_ne!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert!(
            rig.log_lines()
                .iter()
                .any(|line| line.contains("action: drag at 100,100")
                    && line.contains("result: sent, no change confirmed")),
            "{:#?}",
            rig.log_lines()
        );
        assert!(
            model.prompts[1].user.contains("Step 1 did not finish"),
            "the done after it was refused: {}",
            model.prompts[1].user
        );
    }

    #[test]
    fn a_point_on_a_send_button_asks_whatever_the_model_calls_it() {
        let mut rig = canvas_rig();
        rig.desk.canvas.as_mut().unwrap().found = Some(Found {
            name: "Send".into(),
            role: Role::Button,
            identity: None,
            password: Some(false),
            click_target: true,
        });
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The square is red"}"#,
            r#"{"act":1,"step":1,"do":"click","at":[100,100],"what":"red square"}"#,
        ]])
        .seeing();
        let ended = rig.run(
            &mut task("click the red square"),
            &mut model,
            false,
            usize::MAX,
        );
        assert_eq!(rig.questions.len(), 1);
        assert_eq!(rig.questions[0].reason, Impact::Send.reason());
        assert_eq!(
            rig.questions[0].description,
            "Click \"red square\" at 100,100 in \"Untitled - Sketch\""
        );
        assert!(
            !rig.actions()
                .iter()
                .any(|action| action.starts_with("point")),
            "declined, nothing played"
        );
        assert_eq!(ended.result.outcome, StepOutcome::Stopped);
    }

    #[test]
    fn a_window_with_a_full_table_is_shown_only_after_the_model_asks_to_inspect() {
        let mut rig = notepad_rig();
        rig.desk.canvas = Some(Canvas::blank(800, 600));
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"I can see the window"}"#,
                r#"{"act":1,"step":1,"do":"inspect"}"#,
            ],
            &[
                r#"{"step":2,"goal":"I can see the logo closely"}"#,
                r#"{"act":2,"step":2,"do":"inspect","box":[100,100,200,100]}"#,
            ],
            &[r#"{"ask":"Which logo?"}"#],
        ])
        .seeing();
        rig.run(&mut task("look at the logo"), &mut model, true, usize::MAX);
        assert_eq!(model.prompts[0].image, None, "the table shows enough");
        let whole = model.prompts[1]
            .image
            .as_ref()
            .expect("inspect shows the window");
        assert_eq!((whole.width, whole.height, whole.zoomed), (800, 600, false));
        let zoomed = model.prompts[2].image.as_ref().expect("the box, enlarged");
        assert_eq!(
            (zoomed.width, zoomed.height, zoomed.zoomed),
            (800, 400, true)
        );
    }

    #[test]
    fn a_drag_within_one_surface_runs_and_a_drag_between_two_controls_asks_as_a_move() {
        let found = |name: &str, role, identity: i32| Found {
            name: name.into(),
            role,
            identity: Some(vec![identity]),
            password: Some(false),
            click_target: true,
        };
        let drag = |at: &str| {
            model(&[
                &[
                    r#"{"step":1,"goal":"I can see the window"}"#,
                    r#"{"act":1,"step":1,"do":"inspect"}"#,
                ],
                &[
                    r#"{"step":2,"goal":"It is moved"}"#,
                    &format!(r#"{{"act":2,"step":2,"do":"drag",{at},"what":"it"}}"#),
                ],
                &[r#"{"ask":"Anything else?"}"#],
            ])
            .seeing()
        };

        let mut rig = notepad_rig();
        let editor = rig.desk.window().controls[0].0;
        rig.desk.canvas = Some(Canvas {
            found: Some(found("Text Editor", Role::Edit, editor)),
            ..Canvas::blank(800, 600)
        });
        rig.run(
            &mut task("move it"),
            &mut drag(r#""at":[10,10],"to":[50,50]"#),
            false,
            usize::MAX,
        );
        assert!(
            rig.questions.is_empty(),
            "one surface, nothing moves between controls"
        );
        assert!(
            rig.actions()
                .iter()
                .any(|action| action.starts_with("point Drag"))
        );

        let mut rig = notepad_rig();
        let (editor, file) = (
            rig.desk.window().controls[0].0,
            rig.desk.window().controls[1].0,
        );
        rig.desk.canvas = Some(Canvas {
            found: Some(found("Text Editor", Role::Edit, editor)),
            found_right: Some(found("File", Role::Other, file)),
            ..Canvas::blank(800, 600)
        });
        rig.run(
            &mut task("move it"),
            &mut drag(r#""at":[10,10],"to":[500,50]"#),
            false,
            usize::MAX,
        );
        assert_eq!(
            rig.questions.len(),
            1,
            "as a drag of one control onto another"
        );
        assert_eq!(rig.questions[0].reason, Impact::Move.reason());
        assert!(
            !rig.actions()
                .iter()
                .any(|action| action.starts_with("point")),
            "declined"
        );
    }

    fn found(name: &str, role: Role, identity: i32) -> Found {
        Found {
            name: name.into(),
            role,
            identity: Some(vec![identity]),
            password: Some(false),
            click_target: true,
        }
    }

    fn one_point(line: &str) -> ScriptedModel {
        model(&[
            &[r#"{"step":1,"goal":"It is done"}"#, line],
            &[r#"{"done":"Did it."}"#],
        ])
        .seeing()
    }

    const CLICK_AT: &str = r#"{"act":1,"step":1,"do":"click","at":[90,90],"what":"blue button"}"#;
    const DRAG_ACROSS: &str =
        r#"{"act":1,"step":1,"do":"drag","at":[90,90],"to":[600,90],"what":"item"}"#;

    /// A window UI Automation reads well, with a canvas: `left` is found in its left
    /// half and `right` in its right half.
    fn split_rig(left: Option<Found>, right: Option<Found>) -> Rig {
        let mut rig = canvas_rig();
        rig.desk.canvas = Some(Canvas {
            found: left,
            found_right: right,
            ..Canvas::blank(800, 600)
        });
        rig
    }

    fn reasons(rig: &Rig) -> Vec<&'static str> {
        rig.questions
            .iter()
            .map(|question| question.reason)
            .collect()
    }

    fn pointed(rig: &Rig) -> bool {
        rig.actions()
            .iter()
            .any(|action| action.starts_with("point"))
    }

    #[test]
    fn switching_the_cloud_model_off_mid_task_stops_the_next_screenshot() {
        struct OffAfterReply {
            on: Rc<Cell<bool>>,
            script: ScriptedModel,
        }
        impl Model for OffAfterReply {
            fn sees_images(&self) -> bool {
                true
            }
            fn reply<'a>(
                &'a mut self,
                prompt: &Prompt,
            ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
                let on = self.on.clone();
                Box::new(self.script.reply(prompt).chain(std::iter::from_fn(move || {
                    on.set(false);
                    None
                })))
            }
        }
        let mut rig = canvas_rig();
        let on = Rc::new(Cell::new(true));
        let mut model = OffAfterReply {
            on: on.clone(),
            script: model(&[&[r#"{"step":1,"goal":"Find the painted icon"}"#]]),
        };
        rig.model_on = Box::new(move || on.get());
        rig.run(
            &mut task("find the painted icon"),
            &mut model,
            true,
            usize::MAX,
        );
        assert_eq!(model.script.prompts.len(), 1);
        assert_eq!(
            rig.actions()
                .iter()
                .filter(|action| *action == "capture")
                .count(),
            1,
            "nothing is captured once the cloud model is off: {:?}",
            rig.actions()
        );
    }

    #[test]
    fn an_inspect_shows_only_the_window_it_was_asked_in_and_only_once() {
        let mut rig = canvas_rig();
        rig.desk.windows[1] = Window::new("Untitled - Paint", FORM, &rig.log);
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Inspect the logo in Sketch"}"#,
                r#"{"act":1,"step":1,"do":"inspect"}"#,
            ],
            &[
                r#"{"step":2,"goal":"Paint is open"}"#,
                r#"{"act":2,"step":2,"do":"open","app":"Paint"}"#,
            ],
            &[r#"{"done":"Opened Paint."}"#],
        ])
        .seeing();
        rig.run(
            &mut task("inspect the logo in Sketch, then open Paint"),
            &mut model,
            true,
            usize::MAX,
        );
        assert!(model.prompts[1].image.is_some());
        assert!(model.prompts[2].user.contains("Window: Untitled - Paint"));
        assert!(model.prompts[2].image.is_none(), "{:?}", rig.log_lines());
    }

    #[test]
    fn on_an_unnamed_area_the_text_ocr_reads_around_the_point_decides_what_asks() {
        for (text, asked) in [
            (Some("SEND"), Some(Impact::Send)),
            (Some("Delete layer"), Some(Impact::Delete)),
            (Some(""), None),
            (None, Some(Impact::Unknown)),
        ] {
            let mut rig = canvas_rig();
            rig.desk.canvas.as_mut().unwrap().text = text.map(Into::into);
            rig.run(
                &mut task("click the blue button"),
                &mut one_point(CLICK_AT),
                false,
                usize::MAX,
            );
            assert_eq!(
                reasons(&rig),
                asked.map(Impact::reason).into_iter().collect::<Vec<_>>(),
                "{text:?}"
            );
            assert_eq!(
                pointed(&rig),
                asked.is_none(),
                "{text:?}: declined plays nothing"
            );
        }
    }

    #[test]
    fn what_is_at_the_point_now_counts_not_an_older_read_of_the_same_element() {
        let mut rig = canvas_rig();
        rig.desk.windows[0] = Window::new("Drawing", &[(Role::Button, "Preview")], &rig.log);
        let id = rig.desk.windows[0].controls[0].0;
        rig.desk.canvas.as_mut().unwrap().found = Some(found("Send", Role::Button, id));
        rig.run(
            &mut task("click preview"),
            &mut one_point(CLICK_AT),
            false,
            usize::MAX,
        );
        assert_eq!(reasons(&rig), [Impact::Send.reason()]);
        assert!(!pointed(&rig));
    }

    #[test]
    fn a_label_never_replaces_a_risk_and_both_ends_of_a_drag_ask() {
        let mut rig = canvas_rig();
        rig.desk.canvas.as_mut().unwrap().found = Some(found("Delete", Role::Button, 95));
        rig.run(
            &mut task("click it"),
            &mut one_point(&CLICK_AT.replace("blue button", "Send")),
            true,
            usize::MAX,
        );
        assert_eq!(
            reasons(&rig),
            [Impact::Send.reason(), Impact::Delete.reason()]
        );

        let mut rig = split_rig(
            Some(found("Send", Role::Button, 1)),
            Some(found("Delete", Role::Button, 2)),
        );
        rig.run(
            &mut task("drag it"),
            &mut one_point(DRAG_ACROSS),
            true,
            usize::MAX,
        );
        assert_eq!(
            reasons(&rig),
            [
                Impact::Send.reason(),
                Impact::Delete.reason(),
                Impact::Move.reason()
            ]
        );
        assert!(pointed(&rig), "approved all three");
    }

    #[test]
    fn a_drop_onto_the_recycle_bin_asks_as_a_delete_listed_or_not() {
        for listed in [false, true] {
            let mut rig = explorer_rig();
            let ids: Vec<i32> = rig.desk.window().controls.iter().map(|c| c.0).collect();
            let (file, bin) = if listed { (ids[0], ids[2]) } else { (901, 902) };
            rig.desk.canvas = Some(Canvas {
                found: Some(found("Report.txt", Role::Other, file)),
                found_right: Some(found("Recycle Bin", Role::Other, bin)),
                ..Canvas::blank(800, 600)
            });
            let mut model = model(&[
                &[
                    r#"{"step":1,"goal":"I can see the window"}"#,
                    r#"{"act":1,"step":1,"do":"inspect"}"#,
                ],
                &[
                    r#"{"step":2,"goal":"The report is in the bin"}"#,
                    r#"{"act":2,"step":2,"do":"drag","at":[90,90],"to":[600,90],"what":"report"}"#,
                ],
                &[r#"{"ask":"Anything else?"}"#],
            ])
            .seeing();
            rig.run(&mut task("bin the report"), &mut model, false, usize::MAX);
            assert_eq!(reasons(&rig), [Impact::Delete.reason()], "listed: {listed}");
            assert!(!pointed(&rig));
        }
    }

    #[test]
    fn ocr_reading_a_bin_beside_a_folder_adds_a_delete_to_the_move() {
        let mut rig = explorer_rig();
        let ids: Vec<i32> = rig.desk.window().controls.iter().map(|c| c.0).collect();
        rig.desk.canvas = Some(Canvas {
            found: Some(found("Report.txt", Role::Other, ids[0])),
            found_right: Some(found("Archive", Role::Other, ids[1])),
            text: Some("Archive\nRecycle Bin".into()),
            ..Canvas::blank(800, 600)
        });
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"I can see the window"}"#,
                r#"{"act":1,"step":1,"do":"inspect"}"#,
            ],
            &[
                r#"{"step":2,"goal":"The report is in Archive"}"#,
                r#"{"act":2,"step":2,"do":"drag","at":[90,90],"to":[600,90],"what":"report"}"#,
            ],
            &[r#"{"ask":"Anything else?"}"#],
        ])
        .seeing();
        rig.run(&mut task("file the report"), &mut model, true, usize::MAX);
        assert_eq!(
            reasons(&rig),
            [Impact::Move.reason(), Impact::Delete.reason()]
        );
    }

    #[test]
    fn every_risk_ocr_reads_at_a_point_asks_its_own_question() {
        for (text, asked) in [
            ("SEND\nDelete", [Impact::Send, Impact::Delete]),
            ("SEND\nInstall", [Impact::Send, Impact::Install]),
            ("Delete\nPay", [Impact::Delete, Impact::Pay]),
            ("Send  Delete", [Impact::Send, Impact::Delete]),
        ] {
            let mut rig = canvas_rig();
            rig.desk.canvas.as_mut().unwrap().text = Some(text.into());
            rig.run(
                &mut task("click it"),
                &mut one_point(CLICK_AT),
                true,
                usize::MAX,
            );
            let mut reasons = reasons(&rig);
            reasons.sort_unstable();
            let mut expected = asked.map(Impact::reason);
            expected.sort_unstable();
            assert_eq!(reasons, expected, "{text:?}");
        }
    }

    #[test]
    fn only_a_confirmed_click_on_the_same_element_makes_good_a_held_click() {
        for (retry, verified) in [
            (
                r#"{"act":2,"step":1,"do":"click","at":[133,60],"what":"Blue Square"}"#,
                false,
            ),
            (
                r#"{"act":2,"step":1,"do":"click","at":[118,62],"what":"Blue Square"}"#,
                true,
            ),
        ] {
            let mut rig = canvas_rig();
            let mut canvas = Canvas::blank(256, 128);
            canvas.found = Some(found("Blue Square", Role::Button, 111));
            canvas.found_right = Some(found("Grid", Role::Button, 222));
            canvas.repaints_when_read = true;
            rig.desk.canvas = Some(canvas);
            let mut plan = task("paint the blue square red");
            let mut first = model(&[
                &[
                    r#"{"step":1,"goal":"The blue square is painted red"}"#,
                    r#"{"act":1,"step":1,"do":"click","at":[123,60],"what":"Blue Square"}"#,
                ],
                &[r#"{"ask":"Try again?"}"#],
            ])
            .seeing();
            rig.run(&mut plan, &mut first, true, usize::MAX);
            assert!(!pointed(&rig), "held");
            rig.desk.canvas.as_mut().unwrap().repaints_when_read = false;
            plan.instruct("Try again.");
            let mut second = model(&[
                &[
                    r#"{"step":1,"goal":"The blue square is painted red"}"#,
                    retry,
                ],
                &[r#"{"done":"Painted the blue square red."}"#],
            ])
            .seeing();
            let ended = rig.run(&mut plan, &mut second, true, usize::MAX);
            assert!(pointed(&rig), "{retry}");
            assert_eq!(
                ended.result.outcome == StepOutcome::Completed(Verification::Verified),
                verified,
                "{retry}: {}",
                ended.result.message
            );
        }
    }

    #[test]
    fn a_click_on_a_canvas_makes_good_a_held_click_only_where_it_changed_the_held_spot() {
        let click_at = |x: u32, y: u32, what: &str| {
            format!(r#"{{"act":2,"step":1,"do":"click","at":[{x},{y}],"what":"{what}"}}"#)
        };
        let click = |x: u32, what: &str| click_at(x, 60, what);
        for (retry, faded, verified) in [
            (click(133, "Grid"), false, false),
            (click_at(125, 58, "Grid"), false, false),
            (click(135, "Grid"), false, false),
            (click(118, "Grid"), false, false),
            (click(127, "Grid"), true, false),
            (click(121, "Blue Square"), false, true),
        ] {
            let mut rig = canvas_rig();
            let mut canvas = Canvas::blank(256, 128);
            canvas.repaints_when_read = true;
            rig.desk.canvas = Some(canvas);
            let mut plan = task("paint the blue square red");
            let mut first = model(&[
                &[
                    r#"{"step":1,"goal":"The blue square is painted red"}"#,
                    r#"{"act":1,"step":1,"do":"click","at":[123,60],"what":"Blue Square"}"#,
                ],
                &[r#"{"ask":"Try again?"}"#],
            ])
            .seeing();
            rig.run(&mut plan, &mut first, true, usize::MAX);
            assert!(!pointed(&rig), "held");
            let canvas = rig.desk.canvas.as_mut().unwrap();
            canvas.repaints_when_read = false;
            if faded {
                let width = canvas.frame.width as usize;
                for y in 55..65 {
                    for x in 118..128 {
                        canvas.frame.bgra[(y * width + x) * 4..][..3]
                            .copy_from_slice(&[255, 224, 192]);
                    }
                }
                canvas.fades = Some(Point { x: 118, y: 55 });
            }
            plan.instruct("Try again.");
            let mut second = model(&[
                &[
                    r#"{"step":1,"goal":"The blue square is painted red"}"#,
                    &retry,
                ],
                &[r#"{"done":"Painted the blue square red."}"#],
            ])
            .seeing();
            let ended = rig.run(&mut plan, &mut second, true, usize::MAX);
            assert!(pointed(&rig), "{retry}");
            assert_eq!(
                ended.result.outcome == StepOutcome::Completed(Verification::Verified),
                verified,
                "{retry}: {}",
                ended.result.message
            );
        }
    }

    #[test]
    fn a_held_point_the_model_cancels_keeps_done_from_being_verified() {
        let mut rig = canvas_rig();
        rig.desk.canvas.as_mut().unwrap().repaints_when_read = true;
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The button is pressed"}"#,
                r#"{"act":1,"step":1,"do":"click","at":[90,90],"what":"blue button"}"#,
            ],
            &[r#"{"cancel":1}"#, r#"{"done":"Change made."}"#],
        ])
        .seeing();
        let ended = rig.run(&mut task("click the button"), &mut model, true, usize::MAX);
        assert!(!pointed(&rig), "held");
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Unknown)
        );
        assert_eq!(
            ended.result.message,
            "Not confirmed: Howl did not send the click in step 1. The model says: Change made."
        );
    }

    #[test]
    fn a_held_click_is_not_spoken_as_sent() {
        let mut rig = canvas_rig();
        rig.desk.canvas.as_mut().unwrap().repaints_when_read = true;
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The button is pressed"}"#,
                r#"{"act":1,"step":1,"do":"click","at":[90,90],"what":"blue button"}"#,
            ],
            &[r#"{"cancel":1}"#, r#"{"done":"Change made."}"#],
        ])
        .seeing();
        let ended = rig.run(&mut task("click the button"), &mut model, true, usize::MAX);
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Unknown)
        );
        assert_eq!(
            ended.reply,
            Some(reply_speech::NOT_SENT),
            "a click that was held back was not sent: {}",
            ended.result.message
        );
    }

    #[test]
    fn planner_failures_speak_their_own_reason() {
        let planned = task("fill the form");
        let no_target = |_: &Op| None;
        let said = |outcome, halt, stopped| {
            ended(&planned.task, outcome, halt, stopped, &no_target)
                .reply
                .expect("every reason is spoken")
        };
        let cases = [
            (
                Outcome::Stuck(Stuck::Model(ModelError::new("the model stopped"))),
                None,
                false,
                "a model error",
            ),
            (
                Outcome::Done("Filled in.".into()),
                Some(Halt::ModelOff),
                false,
                "the model switched off",
            ),
            (Outcome::Stopped, None, true, "the user's Stop"),
            (
                Outcome::Stuck(Stuck::StepLimit(16)),
                None,
                false,
                "the step limit",
            ),
            (
                Outcome::Stuck(Stuck::ActionLimit(48)),
                None,
                false,
                "the action limit",
            ),
            (
                Outcome::Stuck(Stuck::TimeLimit(Duration::from_secs(180))),
                None,
                false,
                "the time limit",
            ),
            (
                Outcome::Stuck(Stuck::InvalidReplies("bad".into())),
                None,
                false,
                "invalid replies",
            ),
        ];
        let mut heard: Vec<&str> = Vec::new();
        for (outcome, halt, stopped, case) in cases {
            let said = said(outcome, halt, stopped);
            assert_ne!(
                said,
                reply_speech::ADMIN,
                "{case} is not an administrator block"
            );
            assert_ne!(said, reply_speech::FAILED, "{case} has its own reason");
            assert!(
                !heard.contains(&said),
                "{case} repeats another reason: {said}"
            );
            heard.push(said);
        }
    }

    #[test]
    fn a_done_after_cancelling_a_last_click_that_changed_nothing_is_not_confirmed() {
        let mut rig = Rig::new();
        rig.desk.windows[0].silent = true;
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The form is cleared"}"#,
                r#"{"act":1,"step":1,"do":"click","control":4}"#,
            ],
            &[r#"{"cancel":1}"#, r#"{"done":"The form is clear."}"#],
        ]);
        let ended = rig.run(&mut task("clear the form"), &mut model, true, usize::MAX);
        assert_eq!(rig.actions(), ["click Clear"]);
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Unknown)
        );
        assert_eq!(
            ended.result.message,
            "Not confirmed: Howl saw no change after the click in step 1. The model says: The form is clear."
        );
    }

    #[test]
    fn a_key_press_that_played_last_and_changed_nothing_keeps_a_cancelled_task_unconfirmed() {
        let mut rig = Rig::new();
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Name is Ada"}"#,
                r#"{"act":1,"step":1,"do":"type","name":"Full name","text":"Ada"}"#,
                r#"{"step":2,"goal":"The focus moved"}"#,
                r#"{"act":2,"step":2,"do":"press","keys":"tab"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Name is Ada"}"#,
                r#"{"act":3,"step":1,"do":"type","control":1,"text":"Ada"}"#,
            ],
            &[
                r#"{"cancel":2}"#,
                r#"{"done":"Entered Ada and moved focus."}"#,
            ],
        ]);
        let ended = rig.run(
            &mut task("type Ada and press Tab"),
            &mut model,
            true,
            usize::MAX,
        );
        assert_eq!(rig.actions().len(), 2, "act 3, then the held act 2");
        assert!(model.prompts[2].user.contains("act 2 showed no change"));
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Unknown),
            "{}",
            ended.result.message
        );
    }

    #[test]
    fn an_action_that_worked_after_a_cancelled_one_that_changed_nothing_ends_done() {
        let mut rig = Rig::new();
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Name has focus"}"#,
                r#"{"act":1,"step":1,"do":"type","name":"Full name","text":"Ada"}"#,
                r#"{"step":2,"goal":"Name is Ada"}"#,
                r#"{"act":2,"step":2,"do":"type","control":1,"text":"Ada"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Name has focus"}"#,
                r#"{"act":3,"step":1,"do":"press","keys":"tab"}"#,
            ],
            &[r#"{"cancel":1}"#, r#"{"done":"Entered Ada."}"#],
        ]);
        let ended = rig.run(&mut task("enter Ada in Name"), &mut model, true, usize::MAX);
        assert_eq!(rig.actions().len(), 2, "act 3, then the held act 2");
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified),
            "{}",
            ended.result.message
        );
    }

    #[test]
    fn a_cancelled_drag_that_moved_nothing_keeps_done_unconfirmed() {
        let mut rig = explorer_rig();
        rig.desk.windows[0].silent = true;
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The report is in Archive"}"#,
                r#"{"act":1,"step":1,"do":"drag","control":1,"onto":2}"#,
            ],
            &[r#"{"cancel":1}"#, r#"{"done":"Moved the report."}"#],
        ]);
        let ended = rig.run(
            &mut task("move Report.txt into Archive"),
            &mut model,
            true,
            usize::MAX,
        );
        assert_eq!(rig.actions(), ["drag Report.txt onto Archive"]);
        assert!(model.prompts[1].user.contains("step 1 failed"));
        assert_eq!(
            ended.result.message,
            "Not confirmed: the drag in step 1 did not finish. The model says: Moved the report."
        );
    }

    #[test]
    fn a_cancelled_key_press_windows_took_only_part_of_keeps_done_unconfirmed() {
        let mut rig = Rig::new();
        rig.desk.fails_after_delivery = Some("ctrl+s");
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Document is saved"}"#,
                r#"{"act":1,"step":1,"do":"press","keys":"ctrl+s"}"#,
            ],
            &[r#"{"cancel":1}"#, r#"{"done":"Saved."}"#],
        ]);
        let ended = rig.run(
            &mut task("press Ctrl+S to save"),
            &mut model,
            true,
            usize::MAX,
        );
        assert_eq!(rig.actions().len(), 1);
        assert!(model.prompts[1].user.contains("Windows took only part"));
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Unknown),
            "{}",
            ended.result.message
        );
    }

    #[test]
    fn a_point_whose_result_no_screenshot_showed_the_model_is_not_confirmed() {
        let mut rig = Rig::new();
        rig.desk.canvas = Some(Canvas::blank(800, 600));
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Find the square"}"#,
                r#"{"act":1,"step":1,"do":"inspect"}"#,
            ],
            &[
                r#"{"step":2,"goal":"Square is blue"}"#,
                r#"{"act":2,"step":2,"do":"click","at":[90,90],"what":"square"}"#,
                r#"{"done":"Painted it blue."}"#,
            ],
            &[r#"{"done":"Painted it blue."}"#],
        ])
        .seeing();
        let ended = rig.run(
            &mut task("paint the square blue"),
            &mut model,
            true,
            usize::MAX,
        );
        assert!(pointed(&rig));
        assert!(model.prompts[1].image.is_some());
        assert!(model.prompts[2].image.is_none());
        assert!(
            model.prompts[2]
                .user
                .contains("Act 2 changed pixels: inspect to see them first."),
            "{}",
            model.prompts[2].user
        );
        assert_eq!(
            ended.result.message,
            "Not confirmed: the model saw no screenshot after the click in step 2. The model says: Painted it blue."
        );
    }

    #[test]
    fn a_point_whose_result_the_model_inspected_ends_done() {
        let mut rig = Rig::new();
        rig.desk.canvas = Some(Canvas::blank(800, 600));
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Find the square"}"#,
                r#"{"act":1,"step":1,"do":"inspect"}"#,
            ],
            &[
                r#"{"step":2,"goal":"Square is blue"}"#,
                r#"{"act":2,"step":2,"do":"click","at":[90,90],"what":"square"}"#,
                r#"{"done":"Painted it blue."}"#,
            ],
            &[
                r#"{"step":3,"goal":"The square is shown"}"#,
                r#"{"act":3,"step":3,"do":"inspect"}"#,
            ],
            &[r#"{"done":"Painted it blue."}"#],
        ])
        .seeing();
        let ended = rig.run(
            &mut task("paint the square blue"),
            &mut model,
            true,
            usize::MAX,
        );
        assert!(model.prompts[3].image.is_some());
        assert_eq!(ended.result.message, "Done: Painted it blue.");
    }

    #[test]
    fn a_fresh_retry_closes_a_point_the_screen_check_never_sent() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Sketch test",
            &[(Role::Other, "Suggestions"), (Role::Edit, "Name")],
            &rig.log,
        );
        rig.desk.windows[0].remove_first_after_action = true;
        rig.desk.canvas = Some(Canvas {
            found: Some(found("blue button", Role::Button, 999)),
            ..Canvas::blank(800, 600)
        });
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Name is Asha"}"#,
                r#"{"act":1,"step":1,"do":"type","control":2,"text":"Asha"}"#,
                r#"{"step":2,"goal":"The blue button is pressed"}"#,
                r#"{"act":2,"step":2,"do":"click","at":[90,90],"what":"blue button"}"#,
            ],
            &[
                r#"{"step":2,"goal":"The blue button is pressed"}"#,
                r#"{"act":3,"step":2,"do":"click","at":[90,90],"what":"blue button"}"#,
            ],
            &[r#"{"done":"Entered the name and pressed the button."}"#],
        ])
        .seeing();
        let ended = rig.run(
            &mut task("type Asha and press the blue button"),
            &mut model,
            true,
            usize::MAX,
        );
        assert!(
            model.prompts[1]
                .user
                .contains("the screen changed by itself before act 2 played")
        );
        assert_eq!(
            rig.actions()
                .iter()
                .filter(|action| action.starts_with("point"))
                .count(),
            1,
            "{:?}",
            rig.actions()
        );
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified),
            "{}",
            ended.result.message
        );
    }

    #[test]
    fn skipping_an_optional_click_in_preview_does_not_unconfirm_the_work_that_was_done() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Draft form",
            &[(Role::Edit, "Name"), (Role::Button, "Preview")],
            &rig.log,
        );
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Name is Asha"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
                r#"{"step":2,"goal":"Optional preview is open"}"#,
                r#"{"act":2,"step":2,"do":"click","control":2}"#,
            ],
            &[
                r#"{"cancel":2}"#,
                r#"{"done":"Entered Asha; skipped Preview."}"#,
            ],
        ]);
        let logged = RefCell::new(Vec::new());
        let mut presenter = SkipNth {
            logged: &logged,
            n: 2,
            shown: 0,
        };
        let ended = run(
            &mut task("enter Asha and optionally open Preview"),
            &mut model,
            &mut rig.desk,
            People {
                presenter: &mut presenter,
                ask: &mut |_| Some(Answer::Approved),
                log: &|_| {},
                stopped: &|| false,
                model_on: &|| true,
            },
            &mut (),
            &CorrectionLine::default(),
            &SystemClock::default(),
            Duration::from_millis(50),
        );
        assert_eq!(presenter.shown, 2);
        assert_eq!(rig.actions(), [r#"type "Asha" into Name"#]);
        assert!(model.prompts[1].user.contains("step 2 failed"));
        assert_eq!(ended.result.message, "Done: Entered Asha; skipped Preview.");
    }

    #[test]
    fn a_box_that_misses_the_clicked_point_does_not_show_its_result() {
        for (name, area, done) in [
            ("a box elsewhere", "[500,400,60,60]", false),
            ("a box around the point", "[60,60,60,60]", true),
        ] {
            let mut rig = Rig::new();
            rig.desk.canvas = Some(Canvas::blank(800, 600));
            let inspect = format!(r#"{{"act":3,"step":3,"do":"inspect","box":{area}}}"#);
            let mut model = model(&[
                &[
                    r#"{"step":1,"goal":"Find the square"}"#,
                    r#"{"act":1,"step":1,"do":"inspect"}"#,
                ],
                &[
                    r#"{"step":2,"goal":"Square is blue"}"#,
                    r#"{"act":2,"step":2,"do":"click","at":[90,90],"what":"square"}"#,
                    r#"{"step":3,"goal":"The box is shown"}"#,
                    &inspect,
                ],
                &[r#"{"done":"Painted it blue."}"#],
            ])
            .seeing();
            let ended = rig.run(
                &mut task("paint the square blue"),
                &mut model,
                true,
                usize::MAX,
            );
            assert!(pointed(&rig), "{name}");
            assert!(
                model.prompts[2]
                    .image
                    .as_ref()
                    .is_some_and(|image| image.zoomed),
                "{name}"
            );
            assert_eq!(
                ended.result.message == "Done: Painted it blue.",
                done,
                "{name}: {}",
                ended.result.message
            );
        }
    }

    #[test]
    fn an_open_that_started_the_app_but_found_no_window_keeps_done_unconfirmed() {
        let mut rig = Rig::new();
        rig.desk.starts_without_window = Some("SlowEditor");
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The SlowEditor window is visible"}"#,
                r#"{"act":1,"step":1,"do":"open","app":"SlowEditor"}"#,
            ],
            &[r#"{"cancel":1}"#, r#"{"done":"SlowEditor is visible."}"#],
        ]);
        let ended = rig.run(&mut task("open SlowEditor"), &mut model, true, usize::MAX);
        assert_eq!(rig.actions(), ["open SlowEditor"]);
        assert!(
            model.prompts[1]
                .user
                .contains("SlowEditor started, but its window was not found")
        );
        assert_eq!(
            ended.result.message,
            "Not confirmed: the open in step 1 did not finish. The model says: SlowEditor is visible."
        );
    }

    #[test]
    fn a_box_inspected_in_a_zoomed_view_shows_a_point_chosen_in_one() {
        for (name, zoom, at, check) in [
            (
                "a box nested in the zoom",
                "[60,60,60,60]",
                "[120,120]",
                "[80,80,120,120]",
            ),
            (
                "a wider zoom",
                "[50,50,200,200]",
                "[160,160]",
                "[120,120,160,160]",
            ),
        ] {
            let mut rig = Rig::new();
            rig.desk.canvas = Some(Canvas::blank(800, 600));
            let zoom = format!(r#"{{"act":2,"step":2,"do":"inspect","box":{zoom}}}"#);
            let click = format!(r#"{{"act":3,"step":3,"do":"click","at":{at},"what":"square"}}"#);
            let check = format!(r#"{{"act":4,"step":4,"do":"inspect","box":{check}}}"#);
            let mut model = model(&[
                &[
                    r#"{"step":1,"goal":"The canvas is shown"}"#,
                    r#"{"act":1,"step":1,"do":"inspect"}"#,
                ],
                &[r#"{"step":2,"goal":"The square is shown closely"}"#, &zoom],
                &[
                    r#"{"step":3,"goal":"The square is red"}"#,
                    &click,
                    r#"{"step":4,"goal":"The square is shown again"}"#,
                    &check,
                ],
                &[r#"{"done":"Painted the square red."}"#],
            ])
            .seeing();
            let ended = rig.run(
                &mut task("paint the square red"),
                &mut model,
                true,
                usize::MAX,
            );
            assert!(pointed(&rig), "{name}");
            assert_eq!(
                pixel(rig.desk.canvas.as_ref().unwrap(), 90, 90),
                [255, 0, 0],
                "{name}"
            );
            assert!(
                model.prompts[3]
                    .image
                    .as_ref()
                    .is_some_and(|image| image.zoomed),
                "{name}"
            );
            assert_eq!(
                ended.result.message, "Done: Painted the square red.",
                "{name}"
            );
        }
    }

    #[test]
    fn a_screenshot_of_another_window_does_not_show_a_point_s_result() {
        let mut rig = Rig::new();
        rig.desk.canvas = Some(Canvas::blank(800, 600));
        rig.desk.windows[0].handle = Some(11);
        let mut other = Window::new("Other editor", &[(Role::Document, "Notes")], &rig.log);
        other.handle = Some(22);
        other.pixels = Some(Canvas::blank(640, 480).frame);
        rig.desk.windows[1] = other;
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Find the square"}"#,
                r#"{"act":1,"step":1,"do":"inspect"}"#,
            ],
            &[
                r#"{"step":2,"goal":"Square is blue"}"#,
                r#"{"act":2,"step":2,"do":"click","at":[90,90],"what":"square"}"#,
            ],
            &[
                r#"{"step":3,"goal":"Other editor in front"}"#,
                r#"{"act":3,"step":3,"do":"switch","window":"Other editor"}"#,
            ],
            &[r#"{"done":"Painted the square blue and switched."}"#],
        ])
        .seeing();
        let ended = rig.run(
            &mut task("paint the square blue, then switch to Other editor"),
            &mut model,
            true,
            usize::MAX,
        );
        assert!(pointed(&rig));
        assert!(model.prompts[3].user.contains("Window: Other editor"));
        assert!(model.prompts[3].image.is_some());
        assert_eq!(
            ended.result.message,
            "Not confirmed: the model saw no screenshot after the click in step 2. The model says: Painted the square blue and switched."
        );
    }

    #[test]
    fn a_drag_between_two_elements_outside_the_table_asks_as_a_move() {
        let mut rig = split_rig(
            Some(found("Draft.txt", Role::Other, 100)),
            Some(found("Archive", Role::Other, 200)),
        );
        rig.run(
            &mut task("move the draft"),
            &mut one_point(DRAG_ACROSS),
            false,
            usize::MAX,
        );
        assert_eq!(reasons(&rig), [Impact::Move.reason()]);
        assert!(!pointed(&rig), "declined");
    }

    #[test]
    fn a_drop_where_howl_cannot_tell_it_is_no_password_field_is_refused() {
        let mut unknown = found("Field", Role::Edit, 2);
        unknown.password = None;
        for right in [Some(unknown), None] {
            let mut rig = split_rig(Some(found("Item", Role::Other, 1)), None);
            rig.desk.canvas.as_mut().unwrap().found_right = right.clone();
            if right.is_none() {
                rig.desk.canvas.as_mut().unwrap().found = None;
            }
            rig.run(
                &mut task("drag it"),
                &mut one_point(DRAG_ACROSS),
                true,
                usize::MAX,
            );
            assert!(!pointed(&rig), "{right:?}");
        }
    }

    #[test]
    fn run_as_administrator_is_never_clicked_by_point() {
        for (found_name, what) in [
            ("Run as administrator", "blue button"),
            ("", "Run as administrator"),
        ] {
            let mut rig = canvas_rig();
            rig.desk.canvas.as_mut().unwrap().found = Some(found(found_name, Role::Button, 7));
            let ended = rig.run(
                &mut task("click the button"),
                &mut one_point(&CLICK_AT.replace("blue button", what)),
                true,
                usize::MAX,
            );
            assert_eq!(
                ended.result.outcome,
                StepOutcome::Blocked,
                "{found_name:?} {what:?}"
            );
            assert!(!pointed(&rig));
        }
        let mut rig = canvas_rig();
        rig.desk.canvas.as_mut().unwrap().text = Some("Run as administrator".into());
        let ended = rig.run(
            &mut task("click it"),
            &mut one_point(CLICK_AT),
            true,
            usize::MAX,
        );
        assert_eq!(ended.result.outcome, StepOutcome::Blocked, "read by OCR");
    }

    #[test]
    fn a_held_point_is_never_played_into_a_later_screenshot() {
        let mut rig = canvas_rig();
        rig.desk.canvas = Some(Canvas::blank(800, 600));
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Look at the logo"}"#,
                r#"{"act":1,"step":1,"do":"inspect","box":[100,200,200,100]}"#,
            ],
            &[
                r#"{"step":2,"goal":"Select the drawing"}"#,
                r#"{"act":2,"step":2,"do":"press","keys":"ctrl+a"}"#,
                r#"{"step":3,"goal":"Mark a point in the logo"}"#,
                r#"{"act":3,"step":3,"do":"click","at":[80,120],"what":"square"}"#,
            ],
            &[r#"{"cancel":2}"#, r#"{"done":"Marked the logo."}"#],
        ])
        .seeing();
        let ended = rig.run(&mut task("mark the logo"), &mut model, true, usize::MAX);
        assert!(model.prompts[1].image.as_ref().unwrap().zoomed);
        assert!(!model.prompts[2].image.as_ref().unwrap().zoomed);
        assert!(!pointed(&rig), "{:?}", rig.actions());
        assert_ne!(ended.result.message, "Done: Marked the logo.");
    }

    #[test]
    fn a_second_point_after_the_window_changed_waits_for_a_new_screenshot() {
        let mut rig = canvas_rig();
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Two marks"}"#,
                r#"{"act":1,"step":1,"do":"click","at":[100,100],"what":"canvas"}"#,
                r#"{"act":2,"step":1,"do":"click","at":[300,200],"what":"canvas"}"#,
            ],
            &[r#"{"ask":"Anything else?"}"#],
        ])
        .seeing();
        rig.run(&mut task("click twice"), &mut model, true, usize::MAX);
        let points = rig
            .actions()
            .into_iter()
            .filter(|a| a.starts_with("point"))
            .count();
        assert_eq!(points, 1, "{:?}", rig.actions());
        assert!(
            model.prompts[1].user.contains("point again"),
            "{}",
            model.prompts[1].user
        );
    }

    #[test]
    fn a_point_with_no_change_is_not_confirmed_even_once_its_step_is_cancelled() {
        let mut rig = canvas_rig();
        rig.desk.canvas.as_mut().unwrap().still = true;
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The square is red"}"#,
                r#"{"act":1,"step":1,"do":"click","at":[90,90],"what":"square"}"#,
            ],
            &[r#"{"cancel":1}"#, r#"{"done":"Painted the square red."}"#],
        ])
        .seeing();
        let ended = rig.run(
            &mut task("paint the square red"),
            &mut model,
            true,
            usize::MAX,
        );
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Unknown),
            "{}",
            ended.result.message
        );
        assert_eq!(
            ended.result.message,
            "Not confirmed: Howl saw no change after the click in step 1. The model says: \
             Painted the square red."
        );
    }

    #[test]
    fn a_text_only_task_whose_retried_step_was_done_ends_verified() {
        let mut rig = Rig::new();
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Focus the Name field"}"#,
                r#"{"act":1,"step":1,"do":"press","keys":"tab"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Focus the Name field"}"#,
                r#"{"act":2,"step":1,"do":"click","control":1}"#,
            ],
            &[r#"{"done":"Selected Name."}"#],
        ]);
        let ended = rig.run(
            &mut task("select the Name field"),
            &mut model,
            true,
            usize::MAX,
        );
        assert_eq!(rig.actions(), ["press Tab", "click Name"]);
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(ended.result.message, "Done: Selected Name.");
    }

    #[test]
    fn ocr_also_reads_a_named_surface_and_a_real_control_keeps_a_name_like_its_window() {
        let mut rig = canvas_rig();
        let canvas = rig.desk.canvas.as_mut().unwrap();
        canvas.found = Some(Found {
            click_target: false,
            ..found("Drawing surface", Role::Other, 21)
        });
        canvas.text = Some("SEND".into());
        rig.run(
            &mut task("click the blue button"),
            &mut one_point(CLICK_AT),
            false,
            usize::MAX,
        );
        assert_eq!(
            reasons(&rig),
            [Impact::Send.reason()],
            "painted text on a named surface"
        );
        assert!(!pointed(&rig));

        let mut rig = canvas_rig();
        rig.desk.windows[0] = Window::new("Delete", &[(Role::Button, "Delete")], &rig.log);
        let id = rig.desk.window().controls[0].0;
        rig.desk.canvas.as_mut().unwrap().found = Some(found("Delete", Role::Button, id));
        rig.run(
            &mut task("click it"),
            &mut one_point(CLICK_AT),
            false,
            usize::MAX,
        );
        assert_eq!(
            reasons(&rig),
            [Impact::Delete.reason()],
            "a button named as its window"
        );
        assert!(!pointed(&rig));
    }

    #[test]
    fn a_label_never_takes_the_place_of_the_move_a_drag_between_elements_asks() {
        let mut rig = split_rig(
            Some(found("Draft.txt", Role::Other, 100)),
            Some(found("Archive", Role::Other, 200)),
        );
        rig.run(
            &mut task("move the draft"),
            &mut one_point(&DRAG_ACROSS.replace("item", "Send")),
            true,
            usize::MAX,
        );
        assert_eq!(
            reasons(&rig),
            [Impact::Send.reason(), Impact::Move.reason()]
        );
    }

    #[test]
    fn a_point_is_held_when_the_window_changes_near_it_after_it_was_chosen() {
        let mut rig = canvas_rig();
        rig.desk.canvas.as_mut().unwrap().repaints_when_read = true;
        let ended = rig.run(
            &mut task("click it"),
            &mut one_point(CLICK_AT),
            true,
            usize::MAX,
        );
        assert!(!pointed(&rig), "{:?}", rig.actions());
        assert_ne!(ended.result.message, "Done: Did it.");
    }

    #[test]
    fn an_inspect_counts_only_once_its_screenshot_is_shown_never_in_the_same_reply() {
        let mut rig = notepad_rig();
        rig.desk.canvas = Some(Canvas::blank(800, 600));
        let mut script = model(&[&[
            r#"{"step":1,"goal":"Look at the logo"}"#,
            r#"{"act":1,"step":1,"do":"inspect"}"#,
            r#"{"done":"Looked at the logo."}"#,
        ]])
        .seeing();
        let ended = rig.run(&mut task("inspect the logo"), &mut script, true, usize::MAX);
        assert!(script.prompts[0].image.is_none());
        assert_ne!(ended.result.message, "Done: Looked at the logo.");

        let mut rig = notepad_rig();
        rig.desk.canvas = Some(Canvas::blank(800, 600));
        let mut script = model(&[
            &[
                r#"{"step":1,"goal":"Look at the logo"}"#,
                r#"{"act":1,"step":1,"do":"inspect"}"#,
            ],
            &[r#"{"done":"Looked at the logo."}"#][..],
        ])
        .seeing();
        let ended = rig.run(&mut task("inspect the logo"), &mut script, true, usize::MAX);
        assert!(script.prompts[1].image.is_some());
        assert_eq!(ended.result.message, "Done: Looked at the logo.");
    }

    #[test]
    fn a_point_chosen_before_a_question_is_never_played_after_the_answer() {
        let mut rig = canvas_rig();
        let mut plan = task("mark the square");
        let mut asking = model(&[&[
            r#"{"step":1,"goal":"Select the canvas"}"#,
            r#"{"act":1,"step":1,"do":"press","keys":"ctrl+a"}"#,
            r#"{"step":2,"goal":"Mark the square"}"#,
            r#"{"act":2,"step":2,"do":"click","at":[90,90],"what":"square"}"#,
            r#"{"ask":"Do you want to skip selecting the canvas?"}"#,
        ]])
        .seeing();
        let asked = rig.run(&mut plan, &mut asking, true, usize::MAX);
        assert_eq!(asked.result.outcome, StepOutcome::Ambiguous);
        assert!(!pointed(&rig), "the point is still held");
        plan.instruct("Yes, skip selecting.");
        let mut answered =
            model(&[&[r#"{"cancel":1}"#, r#"{"done":"Marked the square."}"#]]).seeing();
        rig.run(&mut plan, &mut answered, true, usize::MAX);
        assert!(!pointed(&rig), "{:?}", rig.actions());
    }

    #[test]
    fn a_saved_tasks_floor_is_asked_whatever_a_points_label_says() {
        for label in ["blue button", "Install"] {
            let mut rig = canvas_rig();
            rig.desk.windows[0] = Window::new("Contact form", &[(Role::Button, "Go")], &rig.log);
            rig.desk.canvas.as_mut().unwrap().found = Some(found("Go", Role::Button, 1));
            let mut model = one_point(&CLICK_AT.replace("blue button", label));
            rig.run(
                &mut handed(HANDED, ProductImpact::Send),
                &mut model,
                true,
                usize::MAX,
            );
            let mut expected = vec![Impact::Send.reason()];
            if label == "Install" {
                expected.push(Impact::Install.reason());
            }
            assert_eq!(reasons(&rig), expected, "{label}");
        }
    }

    #[test]
    fn ocr_reads_around_every_point_click_whatever_is_named_there() {
        for (name, role, click_target) in [
            ("Status", Role::Other, false),
            ("OK", Role::Button, true),
            ("Item 3", Role::Other, true),
            ("Invoice 42", Role::Other, true),
        ] {
            for (text, asked) in [
                (Some("SEND"), Some(Impact::Send)),
                (Some("Delete"), Some(Impact::Delete)),
                (None, Some(Impact::Unknown)),
                (Some(""), None),
            ] {
                let mut rig = canvas_rig();
                let canvas = rig.desk.canvas.as_mut().unwrap();
                canvas.found = Some(Found {
                    click_target,
                    ..found(name, role, 31)
                });
                canvas.text = text.map(str::to_owned);
                rig.run(
                    &mut task("click it"),
                    &mut one_point(CLICK_AT),
                    false,
                    usize::MAX,
                );
                assert_eq!(
                    reasons(&rig),
                    asked.map(Impact::reason).into_iter().collect::<Vec<_>>(),
                    "{name} reading {text:?}"
                );
            }
        }
    }

    #[test]
    fn a_point_whose_words_change_as_the_pointer_arrives_is_not_sent() {
        let blank = Canvas::blank(400, 300).frame;
        let mut tinted = blank.clone();
        for pixel in tinted.bgra.chunks_mut(4) {
            pixel[..3].copy_from_slice(&[255, 224, 192]);
        }
        let at = [(100, 100)];
        let words = |tint: &'static str, after: Option<&'static str>| {
            move |frame: &Frame, _| {
                if frame.bgra[0] == 255 && frame.bgra[1] == 255 {
                    Some(tint.to_owned())
                } else {
                    after.map(str::to_owned)
                }
            }
        };
        assert!(
            reads_the_same(&blank, &blank, &[], &at, |_: &Frame, _| None),
            "no change, nothing to read"
        );
        assert!(
            reads_the_same(&blank, &tinted, &[], &at, words("Save", Some("save"))),
            "a hover tint over the same words"
        );
        assert!(
            !reads_the_same(&blank, &tinted, &[], &at, words("", Some("SEND"))),
            "a hover that reveals a label"
        );
        assert!(
            !reads_the_same(&blank, &tinted, &[], &at, words("Save", None)),
            "changed and unreadable"
        );
    }

    #[test]
    fn a_point_whose_shapes_change_as_the_pointer_arrives_is_not_sent() {
        let blank = Canvas::blank(400, 300).frame;
        let paint = |frame: &Frame,
                     (left, top, right, bottom): (u32, u32, u32, u32),
                     bgr: [u8; 3]| {
            let mut frame = frame.clone();
            for y in top..bottom {
                for x in left..right {
                    frame.bgra[((y * frame.width + x) * 4) as usize..][..3].copy_from_slice(&bgr);
                }
            }
            frame
        };
        let tint = [255, 224, 192];
        let row = paint(&blank, (0, 80, 400, 120), tint);
        let mut can = paint(&row, (92, 84, 108, 116), [64, 64, 64]);
        can = paint(&can, (95, 88, 105, 113), tint);
        let label = paint(&blank, (200, 80, 260, 120), [96, 32, 0]);
        let moved = paint(&blank, (80, 80, 140, 120), [96, 32, 0]);
        let at = [(100, 100)];
        let nothing = |_: &Frame, _| Some(String::new());
        let send = |_: &Frame, _| Some("SEND".to_owned());
        assert!(
            reads_the_same(&blank, &row, &[], &at, nothing),
            "a hover tint on a row with no words"
        );
        assert!(
            !reads_the_same(&blank, &can, &[], &at, nothing),
            "a hover that reveals an icon with no words"
        );
        assert!(
            !reads_the_same(&label, &moved, &[], &at, send),
            "the same words moved onto the point"
        );
    }

    #[test]
    fn a_small_icon_revealed_on_approach_is_held_but_a_blinking_caret_is_not() {
        let blank = Canvas::blank(400, 300).frame;
        let draw = |frame: &Frame, pixels: &[(u32, u32)], bgr: [u8; 3]| {
            let mut frame = frame.clone();
            for &(x, y) in pixels {
                frame.bgra[((y * frame.width + x) * 4) as usize..][..3].copy_from_slice(&bgr);
            }
            frame
        };
        let area = |left: u32, top: u32, width: u32, height: u32| -> Vec<(u32, u32)> {
            (top..top + height)
                .flat_map(|y| (left..left + width).map(move |x| (x, y)))
                .collect()
        };
        let row = draw(&blank, &area(0, 90, 400, 22), [255, 243, 229]);
        let cross: Vec<(u32, u32)> = (0..8)
            .flat_map(|i| [(96 + i, 96 + i), (96 + i, 103 - i)])
            .collect();
        let arrow: Vec<(u32, u32)> = (0..12)
            .flat_map(|x| {
                let reach = 6 - (x as i32 * 6 / 12);
                (-reach..=reach).map(move |dy| (94 + x, (100 + dy) as u32))
            })
            .collect();
        let at = [(100, 100)];
        let nothing = |_: &Frame, _| Some(String::new());
        for (name, after) in [
            (
                "an 8 px cross on a tinted row",
                draw(&row, &cross, [66, 66, 66]),
            ),
            (
                "an 8 px cross with no tint",
                draw(&blank, &cross, [66, 66, 66]),
            ),
            ("a 12 px filled arrow", draw(&row, &arrow, [212, 120, 0])),
            (
                "an 8 px red block",
                draw(&row, &area(96, 96, 8, 8), [28, 43, 196]),
            ),
        ] {
            assert!(!reads_the_same(&blank, &after, &[], &at, nothing), "{name}");
        }
        assert!(
            reads_the_same(&blank, &row, &[], &at, nothing),
            "a plain tint"
        );

        let caret = area(110, 92, 1, 16);
        let on = draw(&blank, &caret, [0, 0, 0]);
        let mut flickers = vec![false; (blank.width * blank.height) as usize];
        assert!(
            !reads_the_same(&on, &blank, &flickers, &at, nothing),
            "a caret nobody saw blink changes the shapes"
        );
        vision::mark_flicker(&on, &blank, &mut flickers);
        assert!(
            reads_the_same(&on, &blank, &flickers, &at, nothing),
            "a caret that blinked before the pointer moved"
        );
        assert!(
            !reads_the_same(
                &on,
                &draw(&blank, &cross, [66, 66, 66]),
                &flickers,
                &at,
                nothing
            ),
            "an icon revealed beside a blinking caret"
        );

        let block = draw(&blank, &area(92, 92, 16, 16), [64, 64, 64]);
        let mut flickers = vec![false; (blank.width * blank.height) as usize];
        vision::mark_flicker(&blank, &block, &mut flickers);
        assert!(
            !reads_the_same(&blank, &block, &flickers, &at, nothing),
            "an icon that appeared while Howl watched for a blink"
        );
        let pulse = draw(&blank, &area(0, 40, 400, 120), [200, 200, 200]);
        let mut flickers = vec![false; (blank.width * blank.height) as usize];
        vision::mark_flicker(&blank, &pulse, &mut flickers);
        assert!(
            !reads_the_same(
                &blank,
                &draw(&blank, &cross, [66, 66, 66]),
                &flickers,
                &at,
                nothing
            ),
            "an icon revealed after a pulse over the whole area"
        );
        let bars = |frame: &Frame, tops: &[u32], left: u32, width: u32| {
            tops.iter().fold(frame.clone(), |frame, &top| {
                draw(&frame, &area(left, top, width, 2), [64, 64, 64])
            })
        };
        for (name, appeared) in [
            ("a menu icon", bars(&blank, &[94, 99, 104], 94, 12)),
            ("a caret and a new minus", bars(&on, &[100], 92, 8)),
            ("a pause icon", {
                let left = draw(&blank, &area(96, 94, 2, 12), [64, 64, 64]);
                draw(&left, &area(102, 94, 2, 12), [64, 64, 64])
            }),
        ] {
            let mut flickers = vec![false; (blank.width * blank.height) as usize];
            vision::mark_flicker(&blank, &appeared, &mut flickers);
            assert!(
                !reads_the_same(&blank, &appeared, &flickers, &at, nothing),
                "{name} that appeared while Howl watched for a blink"
            );
        }
    }

    #[test]
    fn a_stop_before_an_inspects_screenshot_is_sent_does_not_count_it_shown() {
        struct StopsWithTheImage {
            stop: Rc<Cell<bool>>,
            script: ScriptedModel,
        }
        impl Model for StopsWithTheImage {
            fn sees_images(&self) -> bool {
                true
            }
            fn reply<'a>(
                &'a mut self,
                prompt: &Prompt,
            ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
                self.script.reply(prompt)
            }
            fn reply_if<'a>(
                &'a mut self,
                prompt: &Prompt,
                may_send: &mut dyn FnMut() -> bool,
            ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
                if prompt.image.is_some() {
                    self.stop.set(true);
                }
                self.script.reply_if(prompt, may_send)
            }
        }
        let mut rig = Rig::new();
        rig.desk.canvas = Some(Canvas::blank(200, 100));
        let mut plan = task("inspect the logo");
        let mut model = StopsWithTheImage {
            stop: rig.stop.clone(),
            script: model(&[
                &[
                    r#"{"step":1,"goal":"Look at the logo"}"#,
                    r#"{"act":1,"step":1,"do":"inspect"}"#,
                ],
                &[r#"{"done":"Looked at the logo."}"#],
            ])
            .seeing(),
        };
        let ended = rig.run(&mut plan, &mut model, true, usize::MAX);
        assert!(
            rig.log_lines()
                .iter()
                .all(|line| !line.contains("screenshot sent to the model")),
            "no screenshot left"
        );
        assert_ne!(plan.queue().steps()[0].state, StepState::Done);
        assert!(
            ended.result.message.contains("0 steps done"),
            "{}",
            ended.result.message
        );
    }

    #[test]
    fn an_inspect_never_makes_good_a_click_with_no_change() {
        let mut rig = canvas_rig();
        rig.desk.canvas.as_mut().unwrap().still = true;
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The square is red"}"#,
                r#"{"act":1,"step":1,"do":"click","at":[90,90],"what":"square"}"#,
            ],
            &[
                r#"{"step":1,"goal":"The square is red"}"#,
                r#"{"act":2,"step":1,"do":"inspect"}"#,
            ],
            &[r#"{"done":"Painted the square red."}"#],
            &[r#"{"cancel":1}"#, r#"{"done":"Painted the square red."}"#],
        ])
        .seeing();
        let ended = rig.run(
            &mut task("paint the square red"),
            &mut model,
            true,
            usize::MAX,
        );
        assert!(
            model.prompts[3].user.contains("not confirmed"),
            "{}",
            model.prompts[3].user
        );
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Unknown),
            "{}",
            ended.result.message
        );
    }

    #[test]
    fn an_inspect_whose_request_failed_before_it_was_sent_is_not_shown() {
        struct FailsWithTheImage {
            calls: usize,
            script: ScriptedModel,
        }
        impl Model for FailsWithTheImage {
            fn sees_images(&self) -> bool {
                true
            }
            fn reply<'a>(
                &'a mut self,
                prompt: &Prompt,
            ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
                self.script.reply(prompt)
            }
            fn reply_if<'a>(
                &'a mut self,
                prompt: &Prompt,
                may_send: &mut dyn FnMut() -> bool,
            ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
                self.calls += 1;
                if prompt.image.is_some() {
                    return Box::new(std::iter::once(Err(ModelError::new(
                        "Provider unavailable",
                    ))));
                }
                assert!(may_send());
                self.reply(prompt)
            }
        }
        let mut rig = Rig::new();
        rig.desk.canvas = Some(Canvas::blank(200, 100));
        let mut plan = task("inspect the logo");
        let mut model = FailsWithTheImage {
            calls: 0,
            script: model(&[&[
                r#"{"step":1,"goal":"Look at the logo"}"#,
                r#"{"act":1,"step":1,"do":"inspect"}"#,
            ]])
            .seeing(),
        };
        rig.run(&mut plan, &mut model, true, usize::MAX);
        assert_eq!(model.calls, 2);
        assert_ne!(plan.queue().steps()[0].state, StepState::Done);
        assert!(!matches!(
            plan.queue().acts()[0].state,
            ActState::Verified(_)
        ));
    }

    #[test]
    fn an_inspect_that_cannot_show_the_window_is_not_done() {
        let mut rig = canvas_rig();
        rig.desk.focused_password.set(true);
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"See the logo"}"#,
                r#"{"act":1,"step":1,"do":"inspect"}"#,
            ],
            &[r#"{"done":"Looked at the logo."}"#],
        ])
        .seeing();
        let ended = rig.run(&mut task("look at the logo"), &mut model, true, usize::MAX);
        assert!(model.prompts.iter().all(|prompt| prompt.image.is_none()));
        assert_ne!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified),
            "{}",
            ended.result.message
        );
    }

    #[test]
    fn a_hover_between_typed_keys_keeps_them_out_of_the_log() {
        let mut rig = canvas_rig();
        rig.desk.windows[0] = Window::new("Sketch", &[(Role::Button, "Submit 417")], &rig.log);
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Code"}"#,
                r#"{"act":1,"step":1,"do":"press","keys":"4"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Check"}"#,
                r#"{"act":2,"step":1,"do":"hover","at":[10,10],"what":"hint"}"#,
            ],
            &[
                r#"{"step":2,"goal":"Finish"}"#,
                r#"{"act":3,"step":2,"do":"press","keys":"1"}"#,
            ],
            &[
                r#"{"step":2,"goal":"Finish"}"#,
                r#"{"act":4,"step":2,"do":"press","keys":"7"}"#,
            ],
            &[
                r#"{"step":2,"goal":"Finish"}"#,
                r#"{"act":5,"step":2,"do":"click","control":1}"#,
            ],
            &[r#"{"done":"Submitted."}"#],
        ])
        .seeing();
        rig.run(
            &mut task("enter the code and submit"),
            &mut model,
            true,
            usize::MAX,
        );
        assert!(
            rig.actions().contains(&"click Submit 417".into()),
            "{:?}",
            rig.actions()
        );
        for line in rig.log_lines() {
            assert!(!line.contains("417"), "{line}");
        }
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
            drive: false,
            correction: None,
            correct_at_notice: None,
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

    #[test]
    fn an_unreachable_model_server_says_where_it_is_and_how_to_use_the_built_in_model() {
        let address = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let settings = ModelSettings::Local {
            url: address.clone(),
            model: "llama3".into(),
        };
        let mut server = howlpc::brain::models::open(&settings, Default::default())
            .unwrap()
            .unwrap();
        let ended = Rig::new().run(&mut task("save the note"), &mut server, true, usize::MAX);
        assert_eq!(ended.result.outcome, StepOutcome::Unmatched);
        assert_eq!(
            ended.result.message,
            format!(
                "Howl can't reach the model server at {address}. Start it, or turn off \"A model server on this PC\" in Models to use the built-in model. {NOTHING_RUN}"
            )
        );
        assert_eq!(
            ended.note.as_deref(),
            Some("planner stopped: Howl can't reach the model server on this PC. 0 steps done.")
        );
    }

    #[test]
    fn an_instruction_not_understood_is_logged_once() {
        let mut rig = notepad_rig();
        let result = tray_instruction(&mut rig, "frobnicate the quux", &mut model(&[]));
        assert_eq!(result.outcome, StepOutcome::Unmatched);
        let lines: Vec<String> = rig.logged.borrow().iter().map(Entry::line).collect();
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains(activity_log::NOT_UNDERSTOOD))
                .count(),
            1,
            "{lines:#?}"
        );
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
            &[r#"{"done":"Typed the text and turned on Word Wrap."}"#],
        ]);
        let result = tray_instruction(&mut rig, text, &mut model);

        assert_eq!(
            model.prompts.len(),
            3,
            "the planner wrote the plan and looked at its result"
        );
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
            assert_eq!(result.outcome, StepOutcome::UnreadWindow, "{text}");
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
        assert_eq!(result.outcome, StepOutcome::UnreadWindow);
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
                drive: false,
                correction: None,
                correct_at_notice: None,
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
        assert_eq!(result.outcome, StepOutcome::UnreadWindow);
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
    fn an_unreadable_window_on_a_grammar_retry_is_not_spoken_as_an_administrator_block() {
        let mut rig = notepad_rig();
        // Unreadable for the first grammar run and every retry read after it.
        rig.desk.windows[1].cold = vec![TreeQuality::Unavailable; 1 + ROUTE_READS];
        let shown = Cell::new(0);
        let mut presenter = Recorder {
            previews: &mut rig.previews,
            logged: &rig.logged,
            shown: &shown,
            stop_after: usize::MAX,
            focus: None,
            drive: false,
            correction: None,
            correct_at_notice: None,
        };
        let result = run_in_grammar(
            rig.desk.scope(),
            &mut presenter,
            "type Hello from Howl, then click Word Wrap",
            false,
            None,
            Duration::from_millis(50),
            &mut || {},
        );
        assert_eq!(result.outcome, StepOutcome::UnreadWindow);
        let said = reply_speech::sentence(
            Some(result.outcome),
            reply_speech::step_outcome(result.outcome, result.executed_any),
            false,
        );
        assert_ne!(
            said,
            reply_speech::ADMIN,
            "an unread window is not an administrator block"
        );
        assert_eq!(said, reply_speech::UNREAD_WINDOW);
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
        let replies: &[&[&str]] = &[
            &[
                r#"{"step":1,"goal":"Name is Asha"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
                r#"{"step":2,"goal":"The message is sent"}"#,
                r#"{"act":2,"step":2,"do":"click","control":3}"#,
                r#"{"done":"Sent."}"#,
            ],
            &[r#"{"done":"Sent."}"#],
        ];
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
        assert_eq!(ended.reply, Some(reply_speech::DECLINED));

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

    #[test]
    fn in_preview_a_planner_step_runs_only_after_go_and_a_skip_reaches_the_model() {
        use crate::{
            activity_log::ActivityLog,
            safety_controls::{GuardedPresenter, TaskControls},
        };
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let mut rig = Rig::new();
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Name is Asha"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Email is set"}"#,
                r#"{"act":2,"step":1,"do":"type","control":2,"text":"a@example.com"}"#,
                r#"{"done":"Done."}"#,
            ],
        ]);
        let controls = Arc::new(TaskControls::new(ActivityLog::new(None)));
        let finished = Arc::new(AtomicBool::new(false));
        let user = {
            let (controls, finished) = (controls.clone(), finished.clone());
            std::thread::spawn(move || {
                let mut picks = [false, true].into_iter();
                while !finished.load(Ordering::SeqCst) {
                    if controls.step.is_waiting()
                        && let Some(go) = picks.next()
                    {
                        assert!(controls.step.answer(go));
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            })
        };
        let dispatched_when_waiting = RefCell::new(Vec::new());
        let show = |_: Preview| {
            if controls.step.is_waiting() {
                dispatched_when_waiting
                    .borrow_mut()
                    .push(rig.log.borrow().clone());
            }
        };
        let mut presenter = GuardedPresenter {
            show: &show,
            stopped: &|| false,
            controls: &controls,
            dwell: Duration::from_millis(5),
            poll: Duration::from_millis(2),
            preview: Some(Duration::from_secs(5)),
        };
        let ended = run(
            &mut task("fill the form"),
            &mut model,
            &mut rig.desk,
            People {
                presenter: &mut presenter,
                ask: &mut |_| Some(Answer::Approved),
                log: &|_| {},
                stopped: &|| false,
                model_on: &|| true,
            },
            &mut (),
            &CorrectionLine::default(),
            &SystemClock::default(),
            Duration::from_millis(50),
        );
        finished.store(true, Ordering::SeqCst);
        user.join().unwrap();
        assert_eq!(
            *dispatched_when_waiting.borrow(),
            [Vec::<String>::new(), Vec::new()],
            "each step waited with nothing dispatched"
        );
        assert_eq!(rig.actions(), ["type \"a@example.com\" into Email"]);
        assert!(
            model.prompts[1].user.contains(SKIPPED_BY_USER),
            "the model is told the step was skipped"
        );
        assert_eq!(model.prompts.len(), 2);
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
    }

    /// Picks Skip for the `n`th step shown in preview and Go for every other.
    struct SkipNth<'a> {
        logged: &'a RefCell<Vec<Entry>>,
        n: usize,
        shown: usize,
    }

    impl Presenter for SkipNth<'_> {
        fn stopped(&self) -> bool {
            false
        }

        fn paused(&self) -> bool {
            false
        }

        fn about_to_act(&mut self, _: &Preview) -> Proceed {
            self.shown += 1;
            if self.shown == self.n {
                Proceed::Skip
            } else {
                Proceed::Act
            }
        }

        fn step_done(&mut self, clause: &str, report: &Report, typed: &Typed) {
            self.logged
                .borrow_mut()
                .push(Entry::step_after(clause, report, typed));
        }

        fn step_done_naming(&mut self, clause: &str, report: &Report, control: &str) {
            self.logged.borrow_mut().push(Entry {
                instruction: clause.to_owned(),
                control: control.to_owned(),
                ..Entry::step(clause, report)
            });
        }
    }

    /// A key press or typed text skipped in preview typed nothing, so the keys pressed
    /// around it still count as one typed value and stay out of a later label.
    #[test]
    fn a_step_skipped_in_preview_does_not_split_the_typed_keys_around_it() {
        for skipped in [
            r#"{"act":2,"step":1,"do":"press","keys":"8"}"#,
            r#"{"act":2,"step":1,"do":"type","control":1,"text":"8"}"#,
        ] {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(
                "Form",
                &[(Role::Edit, "Code"), (Role::Button, "Submit 417")],
                &rig.log,
            );
            let mut model = model(&[
                &[
                    r#"{"step":1,"goal":"4"}"#,
                    r#"{"act":1,"step":1,"do":"press","keys":"4"}"#,
                ],
                &[r#"{"step":1,"goal":"8"}"#, skipped],
                &[
                    r#"{"step":1,"goal":"1"}"#,
                    r#"{"act":3,"step":1,"do":"press","keys":"1"}"#,
                ],
                &[
                    r#"{"step":1,"goal":"7"}"#,
                    r#"{"act":4,"step":1,"do":"press","keys":"7"}"#,
                ],
                &[
                    r#"{"step":1,"goal":"Submitted"}"#,
                    r#"{"act":5,"step":1,"do":"click","control":2}"#,
                ],
                &[r#"{"done":"Entered."}"#],
            ]);
            let logged = RefCell::new(Vec::new());
            let mut presenter = SkipNth {
                logged: &logged,
                n: 2,
                shown: 0,
            };
            run(
                &mut task("enter the code and submit"),
                &mut model,
                &mut rig.desk,
                People {
                    presenter: &mut presenter,
                    ask: &mut |_| Some(Answer::Approved),
                    log: &|entry| logged.borrow_mut().push(entry),
                    stopped: &|| false,
                    model_on: &|| true,
                },
                &mut (),
                &CorrectionLine::default(),
                &SystemClock::default(),
                Duration::from_millis(50),
            );
            assert!(
                rig.actions()
                    .iter()
                    .any(|action| action.contains("Submit 417")),
                "{:?}",
                rig.actions()
            );
            let lines: Vec<String> = logged.borrow().iter().map(Entry::line).collect();
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("Submit [typed text hidden]")),
                "{skipped}: {lines:#?}"
            );
            for line in &lines {
                assert!(!line.contains("417"), "{skipped}: {line}");
            }
        }
    }

    /// Run each action in `acts`, with the plan step it belongs to, on a window of
    /// `controls`, approving every question, and return the activity-log lines.
    fn logged_steps(
        rig: &mut Rig,
        controls: &[(Role, &'static str)],
        acts: &[(usize, &str)],
    ) -> Vec<String> {
        rig.desk.windows[0] = Window::new("Documents - File Explorer", controls, &rig.log);
        run_steps(rig, acts)
    }

    /// Run each action in `acts`, with the plan step it belongs to, on the rig's window,
    /// approving every question, and return the activity-log lines.
    fn run_steps(rig: &mut Rig, acts: &[(usize, &str)]) -> Vec<String> {
        let turns: Vec<[String; 2]> = acts
            .iter()
            .enumerate()
            .map(|(index, (step, act))| {
                let number = index + 1;
                [
                    format!(r#"{{"step":{step},"goal":"action {number}"}}"#),
                    act.replace("ACT", &number.to_string())
                        .replace("STEP", &step.to_string()),
                ]
            })
            .collect();
        let mut replies: Vec<Vec<&str>> = turns
            .iter()
            .map(|turn| turn.iter().map(String::as_str).collect())
            .collect();
        replies.push(vec![r#"{"done":"Done."}"#]);
        let replies: Vec<&[&str]> = replies.iter().map(Vec::as_slice).collect();
        rig.run(
            &mut task("enter the code and submit"),
            &mut model(&replies),
            true,
            usize::MAX,
        );
        rig.log_lines()
    }

    fn press_key(key: &str) -> String {
        format!(r#"{{"act":ACT,"step":STEP,"do":"press","keys":"{key}"}}"#)
    }

    /// A key press refused before it was sent typed nothing, so the keys sent around it
    /// still count as one typed value.
    #[test]
    fn a_key_press_refused_before_it_was_sent_is_not_remembered_as_typed() {
        let mut rig = Rig::new();
        rig.desk.focus_outside_for = Some("8");
        let lines = logged_steps(
            &mut rig,
            &[(Role::Edit, "Code"), (Role::Button, "Submit 4817")],
            &[
                (1, &press_key("4")),
                (1, &press_key("8")),
                (1, &press_key("8")),
                (1, &press_key("1")),
                (1, &press_key("7")),
                (1, r#"{"act":ACT,"step":STEP,"do":"click","control":2}"#),
            ],
        );
        assert_eq!(
            rig.actions(),
            [
                "press 4",
                "press 8",
                "press 1",
                "press 7",
                "click Submit 4817"
            ]
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Submit [typed text hidden]")),
            "{lines:#?}"
        );
        for line in &lines {
            assert!(!line.contains("4817"), "{line}");
        }
    }

    /// A key press that failed after Windows took it may have typed, so it still counts
    /// toward the run of typed keys.
    #[test]
    fn a_key_press_that_failed_after_it_was_sent_is_remembered_as_typed() {
        let mut rig = Rig::new();
        rig.desk.fails_after_delivery = Some("8");
        let lines = logged_steps(
            &mut rig,
            &[(Role::Edit, "Code"), (Role::Button, "Submit 418")],
            &[
                (1, &press_key("4")),
                (1, &press_key("1")),
                (1, &press_key("8")),
                (1, r#"{"act":ACT,"step":STEP,"do":"click","control":2}"#),
            ],
        );
        assert_eq!(
            rig.actions(),
            ["press 4", "press 1", "press 8", "click Submit 418"]
        );
        for line in &lines {
            assert!(!line.contains("418"), "{line}");
        }
    }

    /// Typing that failed after its text was delivered may have typed it, so a later
    /// label that repeats the text is logged without it.
    #[test]
    fn typing_that_failed_after_its_text_was_sent_is_remembered_as_typed() {
        // Windows may have taken all of the text or only the start of it.
        for label in ["Submit 4417", "Submit 441"] {
            typing_fails_after_delivery_then_click(label);
        }
    }

    fn typing_fails_after_delivery_then_click(label: &'static str) {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Documents - File Explorer",
            &[(Role::Edit, "Code"), (Role::Button, label)],
            &rig.log,
        );
        rig.desk.windows[0].typing_fails_after_delivery = true;
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The code is in"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"4417"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Submitted"}"#,
                r#"{"act":2,"step":1,"do":"click","control":2}"#,
            ],
            &[r#"{"done":"Done."}"#],
        ]);
        rig.run(
            &mut task("enter 4417 and submit"),
            &mut model,
            true,
            usize::MAX,
        );
        assert_eq!(
            rig.actions(),
            [
                "type \"4417\" into Code".to_owned(),
                format!("click {label}")
            ]
        );
        for line in rig.log_lines() {
            assert!(!line.contains("441"), "{line}");
        }
    }

    /// After a drag whose drop was not seen, the focus may still be where it was, so the
    /// keys before and after it count both as one typed value and as two.
    #[test]
    fn keys_around_a_drag_whose_drop_was_not_seen_are_remembered_joined_and_apart() {
        let mut rig = Rig::new();
        let controls = &[
            (Role::Other, "Report.txt"),
            (Role::Other, "Archive"),
            (Role::Button, "Submit 417"),
        ];
        rig.desk.windows[0] = Window::new("Documents - File Explorer", controls, &rig.log);
        rig.desk.windows[0].silent = true;
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"4"}"#,
                r#"{"act":1,"step":1,"do":"press","keys":"4"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Moved"}"#,
                r#"{"act":2,"step":1,"do":"drag","control":1,"onto":2}"#,
            ],
            &[
                r#"{"step":1,"goal":"1"}"#,
                r#"{"act":3,"step":1,"do":"press","keys":"1"}"#,
            ],
            &[
                r#"{"step":1,"goal":"7"}"#,
                r#"{"act":4,"step":1,"do":"press","keys":"7"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Submitted"}"#,
                r#"{"act":5,"step":1,"do":"click","control":3}"#,
            ],
            &[r#"{"done":"Done."}"#],
        ]);
        rig.run(
            &mut task("enter the code, move the report and submit"),
            &mut model,
            true,
            usize::MAX,
        );
        assert_eq!(
            rig.actions(),
            [
                "press 4",
                "drag Report.txt onto Archive",
                "press 1",
                "press 7",
                "click Submit 417"
            ]
        );
        for line in rig.log_lines() {
            assert!(!line.contains("417"), "{line}");
        }
    }

    /// Press 4, 1 and 7 with a drag that fails with `error` after the first `before` of
    /// them, then click "Submit 417"; the activity-log lines.
    fn keys_around_a_failed_drag(error: GestureError, before: usize) -> Vec<String> {
        let mut rig = Rig::new();
        let controls = &[
            (Role::Other, "Report.txt"),
            (Role::Other, "Archive"),
            (Role::Button, "Submit 417"),
        ];
        rig.desk.windows[0] = Window::new("Documents - File Explorer", controls, &rig.log);
        rig.desk.windows[0].drag_fails = Some(error);
        let mut acts: Vec<(usize, String)> = ["4", "1", "7"]
            .into_iter()
            .map(|key| (1, press_key(key)))
            .collect();
        acts.insert(
            before,
            (
                1,
                r#"{"act":ACT,"step":STEP,"do":"drag","control":1,"onto":2}"#.to_owned(),
            ),
        );
        acts.push((
            1,
            r#"{"act":ACT,"step":STEP,"do":"click","control":3}"#.to_owned(),
        ));
        let acts: Vec<(usize, &str)> = acts
            .iter()
            .map(|(step, act)| (*step, act.as_str()))
            .collect();
        let lines = run_steps(&mut rig, &acts);
        assert_eq!(
            rig.actions(),
            ["press 4", "press 1", "press 7", "click Submit 417"]
        );
        lines
    }

    /// A drag the system refused partway may have moved the focus, so the keys before it
    /// are remembered on their own too.
    #[test]
    fn a_drag_refused_partway_is_remembered_as_a_step_that_may_have_acted() {
        for line in keys_around_a_failed_drag(GestureError::Interrupted, 3) {
            assert!(!line.contains("417"), "{line}");
        }
    }

    /// A drag that timed out or found a key stuck before any input went out sent nothing,
    /// so it does not split the keys around it.
    #[test]
    fn a_drag_that_ended_before_sending_does_not_split_the_keys_around_it() {
        for error in [GestureError::TimedOut, GestureError::InputStuck] {
            for line in keys_around_a_failed_drag(error, 1) {
                assert!(!line.contains("417"), "{error:?}: {line}");
            }
        }
    }

    /// A drag whose drop was not seen to take effect still moved the mouse, and maybe the
    /// focus, so it ends a run of typed keys as a drag that worked does.
    #[test]
    fn a_drag_whose_drop_was_not_seen_ends_a_run_of_typed_keys() {
        let mut rig = Rig::new();
        let controls = &[
            (Role::Other, "Report.txt"),
            (Role::Other, "Archive"),
            (Role::Button, "Submit 417"),
        ];
        rig.desk.windows[0] = Window::new("Documents - File Explorer", controls, &rig.log);
        rig.desk.windows[0].silent = true;
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"4"}"#,
                r#"{"act":1,"step":1,"do":"press","keys":"4"}"#,
            ],
            &[
                r#"{"step":1,"goal":"1"}"#,
                r#"{"act":2,"step":1,"do":"press","keys":"1"}"#,
            ],
            &[
                r#"{"step":1,"goal":"7"}"#,
                r#"{"act":3,"step":1,"do":"press","keys":"7"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Moved"}"#,
                r#"{"act":4,"step":1,"do":"drag","control":1,"onto":2}"#,
            ],
            &[
                r#"{"step":1,"goal":"8"}"#,
                r#"{"act":5,"step":1,"do":"press","keys":"8"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Submitted"}"#,
                r#"{"act":6,"step":1,"do":"click","control":3}"#,
            ],
            &[r#"{"done":"Done."}"#],
        ]);
        rig.run(
            &mut task("enter the code, move the report and submit"),
            &mut model,
            true,
            usize::MAX,
        );
        assert_eq!(
            rig.actions(),
            [
                "press 4",
                "press 1",
                "press 7",
                "drag Report.txt onto Archive",
                "press 8",
                "click Submit 417"
            ]
        );
        for line in rig.log_lines() {
            assert!(!line.contains("417"), "{line}");
        }
    }

    /// A step that failed before anything was sent typed nothing and ends no run of
    /// typed keys.
    #[test]
    fn a_step_that_failed_before_sending_does_not_split_the_typed_keys_around_it() {
        let mut rig = Rig::new();
        let controls = &[
            (Role::Edit, "Code"),
            (Role::Button, "Refresh"),
            (Role::Button, "Submit 417"),
        ];
        rig.desk.windows[0] = Window::new("Documents - File Explorer", controls, &rig.log);
        rig.desk.windows[0].refuses = Some("Refresh");
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"4"}"#,
                r#"{"act":1,"step":1,"do":"press","keys":"4"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Refreshed"}"#,
                r#"{"act":2,"step":1,"do":"click","control":2}"#,
            ],
            &[
                r#"{"step":1,"goal":"1"}"#,
                r#"{"act":3,"step":1,"do":"press","keys":"1"}"#,
            ],
            &[
                r#"{"step":1,"goal":"7"}"#,
                r#"{"act":4,"step":1,"do":"press","keys":"7"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Submitted"}"#,
                r#"{"act":5,"step":1,"do":"click","control":3}"#,
            ],
            &[r#"{"done":"Done."}"#],
        ]);
        rig.run(
            &mut task("enter the code and submit"),
            &mut model,
            true,
            usize::MAX,
        );
        assert_eq!(
            rig.actions(),
            ["press 4", "press 1", "press 7", "click Submit 417"]
        );
        for line in rig.log_lines() {
            assert!(!line.contains("417"), "{line}");
        }
    }

    /// A drag ends a run of typed keys, as a click does, so the keys before it and the
    /// keys after it are two typed values.
    #[test]
    fn a_drag_ends_a_run_of_typed_keys() {
        for middle in [
            r#"{"act":ACT,"step":STEP,"do":"drag","control":1,"onto":2}"#,
            r#"{"act":ACT,"step":STEP,"do":"click","control":4}"#,
        ] {
            let mut rig = Rig::new();
            let lines = logged_steps(
                &mut rig,
                &[
                    (Role::Other, "Report.txt"),
                    (Role::Other, "Archive"),
                    (Role::Button, "Submit 417"),
                    (Role::Button, "Other"),
                ],
                &[
                    (1, &press_key("4")),
                    (1, &press_key("1")),
                    (1, &press_key("7")),
                    (1, middle),
                    (2, &press_key("8")),
                    (2, r#"{"act":ACT,"step":STEP,"do":"click","control":3}"#),
                ],
            );
            assert!(
                rig.actions()
                    .iter()
                    .any(|action| action == "click Submit 417"),
                "{middle}: {:?}",
                rig.actions()
            );
            for line in &lines {
                assert!(!line.contains("417"), "{middle}: {line}");
            }
        }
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

    #[test]
    fn a_local_model_that_fails_to_load_for_an_answer_reports_the_steps_already_done() {
        let mut rig = Rig::new();
        let mut planned = task("fill the form");
        let mut first = model(&[
            &[
                r#"{"step":1,"goal":"Name is Asha"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            ],
            &[r#"{"ask":"Which email?"}"#],
        ]);
        let asked = rig.run(&mut planned, &mut first, true, usize::MAX);
        assert!(asked.asked && asked.result.executed_any);

        planned.instruct("asha@example.com");
        let missing = std::env::temp_dir().join(format!(
            "howlpc-planner-no-local-model-{}",
            std::process::id()
        ));
        let wanted = LocalModel::new(LocalModelConfig::new(
            LocalInstall::new(missing),
            QWEN3_5_4B,
        ));
        let shared = SharedModel::default();
        let mut unready;
        let mut loaded;
        let model: &mut dyn Model = match ready_local(&shared, wanted, &|| false, &|_| {}) {
            Ok(local) => {
                loaded = local;
                &mut *loaded
            }
            Err(failed) => {
                unready = failed;
                &mut unready
            }
        };
        let ended = rig.run(&mut planned, model, true, usize::MAX);

        assert_eq!(rig.actions(), ["type \"Asha\" into Name"]);
        assert!(ended.result.executed_any);
        assert!(
            ended.result.message.ends_with("1 step done."),
            "{}",
            ended.result.message
        );
        assert_eq!(
            ended.note.as_deref(),
            Some("planner stopped: The model stopped with an error. 1 step done.")
        );
    }

    #[test]
    fn a_task_stopped_while_the_local_model_loads_reports_the_steps_already_done() {
        let mut rig = Rig::new();
        let mut planned = task("fill the form");
        let mut first = model(&[
            &[
                r#"{"step":1,"goal":"Name is Asha"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            ],
            &[r#"{"ask":"Which email?"}"#],
        ]);
        rig.run(&mut planned, &mut first, true, usize::MAX);

        planned.instruct("asha@example.com");
        let shared = SharedModel::default();
        let held = shared.clone();
        let (busy, release) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
        let warming = std::thread::spawn(move || {
            let root = std::env::temp_dir().join("howlpc-planner-held");
            let model = LocalModel::new(LocalModelConfig::new(LocalInstall::new(root), QWEN3_5_4B));
            let _guard = held.lock(model, &|| false, &|| {});
            busy.0.send(()).unwrap();
            release.1.recv().unwrap();
        });
        busy.1.recv().unwrap();
        let wanted = LocalModel::new(LocalModelConfig::new(
            LocalInstall::new(std::env::temp_dir().join("howlpc-planner-held")),
            QWEN3_5_4B,
        ));
        rig.stop.set(true);
        let stop = rig.stop.clone();
        let Err(mut unready) = ready_local(&shared, wanted, &|| stop.get(), &|_| {}) else {
            panic!("a stop ends the wait");
        };
        let ended = rig.run(&mut planned, &mut unready, true, usize::MAX);
        release.0.send(()).unwrap();
        warming.join().unwrap();

        assert_eq!(ended.result.outcome, StepOutcome::Stopped);
        assert!(ended.result.executed_any);
        assert_eq!(ended.result.message, "Stopped. 1 step done.");
    }

    #[test]
    fn a_window_closed_before_a_stop_during_the_load_ends_the_task_as_stopped() {
        let mut rig = Rig::new();
        let mut planned = task("fill the form");
        let mut first = model(&[
            &[
                r#"{"step":1,"goal":"Name is Asha"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            ],
            &[r#"{"ask":"Which email?"}"#],
        ]);
        rig.run(&mut planned, &mut first, true, usize::MAX);

        planned.instruct("asha@example.com");
        assert_eq!(reattached(Err::<(), _>("closed"), &|| false), Err("closed"));
        rig.stop.set(true);
        let stop = rig.stop.clone();
        assert_eq!(reattached(Err::<(), _>("closed"), &|| stop.get()), Ok(None));
        rig.desk.nothing_in_front = true;
        let ended = rig.run(
            &mut planned,
            &mut Unready(ModelError::not_sent()),
            true,
            usize::MAX,
        );

        assert_eq!(ended.result.outcome, StepOutcome::Stopped);
        assert!(ended.result.executed_any);
        assert_eq!(ended.result.message, "Stopped. 1 step done.");
        assert_eq!(rig.actions(), ["type \"Asha\" into Name"]);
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
    fn with_no_app_window_in_front_the_model_is_told_so_and_opens_the_app_first() {
        let replies: &[&[&str]] = &[
            &[
                r#"{"step":1,"goal":"Notepad is open"}"#,
                r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
            ],
            &[
                r#"{"step":2,"goal":"The line says buy milk"}"#,
                r#"{"act":2,"step":2,"do":"type","control":1,"text":"buy milk"}"#,
                r#"{"done":"Added the line."}"#,
            ],
        ];
        let mut rig = Rig::new();
        rig.desk.nothing_in_front = true;
        let mut model = model(replies);
        let ended = rig.run(
            &mut task("add a line that says buy milk"),
            &mut model,
            true,
            usize::MAX,
        );
        let first = &model.prompts[0].user;
        assert!(
            first.contains(
                "Window: No app window is in front.\nControls (id|role|name|value|enabled):\nPlan"
            ),
            "{first}"
        );
        assert_eq!(
            rig.actions(),
            ["open Notepad", "type \"buy milk\" into Text editor"]
        );
        assert_eq!(ended.result.message, "Done: Added the line.");
    }

    #[test]
    fn with_no_app_window_in_front_a_typing_key_is_refused_and_the_model_can_open_an_app() {
        for keys in ["a", "ctrl+v"] {
            let first = format!(r#"{{"act":1,"step":1,"do":"press","keys":"{keys}"}}"#);
            let replies: &[&[&str]] = &[
                &[r#"{"step":1,"goal":"The text is typed"}"#, &first],
                &[
                    r#"{"step":1,"goal":"Notepad is open"}"#,
                    r#"{"act":2,"step":1,"do":"open","app":"Notepad"}"#,
                ],
                &[r#"{"done":"Opened Notepad."}"#],
            ];
            let mut rig = Rig::new();
            rig.desk.nothing_in_front = true;
            let mut model = model(replies);
            let ended = rig.run(&mut task("type hello"), &mut model, true, usize::MAX);
            assert_eq!(
                rig.actions(),
                ["open Notepad"],
                "{keys}: nothing was pressed"
            );
            let second = &model.prompts[1].user;
            assert!(
                second.contains("no app window is in front"),
                "{keys}: {second}"
            );
            assert!(!second.contains("password"), "{keys}: {second}");
            assert_eq!(ended.result.message, "Done: Opened Notepad.", "{keys}");
        }
    }

    #[test]
    fn with_no_app_window_in_front_a_guide_question_acts_on_nothing() {
        let result = without_window("where is Word Wrap in Notepad").expect("answered here");
        assert!(!result.executed_any);
        assert!(
            result.message.starts_with("No app window is in front"),
            "{}",
            result.message
        );
        assert!(
            without_window("open notepad").is_none(),
            "the planner gets it"
        );
        assert!(without_window("add a line that says buy milk").is_none());
    }

    #[test]
    fn with_no_app_window_in_front_only_a_model_that_is_off_asks_to_open_an_app() {
        let small = saved_local(None, Some(4 << 30));
        let big = saved_local(None, Some(16 << 30));
        let ready = |_: &ModelSpec| Ok(());
        let missing = |spec: &ModelSpec| {
            Err(LocalModelError::NotDownloaded {
                item: spec.name.to_owned(),
            })
        };
        let reason = |choice| match choice {
            Choice::None(reason) => reason,
            other => panic!("{other:?}"),
        };
        let off = reason(choose(Ok(ModelSettings::Off), small, ready));
        let not_downloaded = reason(choose(Ok(ModelSettings::Off), big, missing));
        let unreadable = reason(choose(Err(ModelFailure::InvalidSettings), small, ready));
        assert_eq!(no_model(false, off.clone()), NO_WINDOW);
        assert_eq!(no_model(false, not_downloaded.clone()), NOT_DOWNLOADED);
        assert_eq!(no_model(false, unreadable.clone()), unreadable);
        assert!(unreadable.contains(ModelFailure::InvalidSettings.message()));
        assert_eq!(no_model(true, off), NEEDS_MODEL, "a window is in front");
        assert_eq!(no_model(true, not_downloaded), NOT_DOWNLOADED);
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

    #[test]
    fn an_app_whose_start_entry_starts_an_installer_asks_before_opening_and_no_opens_nothing() {
        for answer in [false, true] {
            let mut rig = Rig::new();
            rig.desk.starts = vec![("Notepad", r"C:\Users\me\Downloads\ExampleSetup.exe")];
            let mut model = model(&[
                &[
                    r#"{"step":1,"goal":"Notepad is open"}"#,
                    r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
                ],
                &[r#"{"done":"Opened Notepad."}"#],
            ]);
            rig.run(&mut task("open Notepad"), &mut model, answer, usize::MAX);
            assert_eq!(rig.questions.len(), 1, "{answer}");
            assert_eq!(rig.questions[0].reason, Impact::Install.reason());
            assert_eq!(rig.questions[0].description, "Open \"Notepad\"");
            let opened: &[&str] = if answer { &["open Notepad"] } else { &[] };
            assert_eq!(rig.actions(), opened, "{answer}");
        }
    }

    #[test]
    fn a_terminal_or_unfamiliar_program_behind_an_app_name_asks_and_no_opens_nothing() {
        for runs in [
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App",
            r"C:\Program Files\WindowsApps\Terminal\WindowsTerminal.exe",
            r"C:\Example\Unfamiliar.exe",
        ] {
            let mut rig = Rig::new();
            rig.desk.starts = vec![("Notepad", runs)];
            let mut model = model(&[&[
                r#"{"step":1,"goal":"Notepad is open"}"#,
                r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
            ]]);
            rig.run(&mut task("open Notepad"), &mut model, false, usize::MAX);
            assert_eq!(rig.questions.len(), 1, "{runs}");
            assert!(rig.actions().is_empty(), "{runs}");
        }
    }

    #[test]
    fn the_log_never_holds_a_mail_drafts_recipient_or_words() {
        let mut rig = Rig::new();
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The draft is open"}"#,
            r#"{"act":1,"step":1,"do":"open","app":"mailto:review@example.test?body=SyntheticDraftBody"}"#,
        ]]);
        rig.run(
            &mut task("draft a note to review"),
            &mut model,
            true,
            usize::MAX,
        );
        let lines = rig.log_lines();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("open mailto:[draft hidden]")),
            "{lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("SyntheticDraftBody") || line.contains("review@")),
            "{lines:?}"
        );
    }

    #[test]
    fn go_to_an_open_app_switches_to_its_window_without_opening_another() {
        let mut rig = Rig::new();
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Notepad is in front"}"#,
                r#"{"act":1,"step":1,"do":"switch","window":"Untitled - Notepad"}"#,
            ],
            &[r#"{"done":"Notepad is in front."}"#],
        ]);
        let ended = rig.run(&mut task("go to Notepad"), &mut model, false, usize::MAX);
        assert!(
            model.prompts[0].user.contains(
                "Window: Contact us - Example Shop\nOpen windows: \"Contact us - Example Shop\", \"Untitled - Notepad\"\n"
            ),
            "{}",
            model.prompts[0].user
        );
        assert_eq!(rig.actions(), ["switch to Untitled - Notepad"]);
        assert!(rig.questions.is_empty(), "switching asks nothing");
        assert_eq!(
            rig.previews[0],
            "Step 1: Switching to \"Untitled - Notepad\""
        );
        assert!(model.prompts[1].user.contains("Window: Untitled - Notepad"));
        assert_eq!(ended.result.message, "Done: Notepad is in front.");
        let lines = rig.log_lines();
        assert!(
            lines.iter().any(|line| line.contains(
                "instruction: Switch to the notepad window | control: - | action: switch to the notepad window | result: done"
            )),
            "the log names the window by its program: {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("Untitled")),
            "never by the title the model chose: {lines:?}"
        );
    }

    #[test]
    fn an_open_that_comes_to_a_switch_logs_the_window_by_its_program() {
        let mut rig = Rig::new();
        rig.desk.windows[1].title = "Personnel SyntheticTitle - Notepad".into();
        let mut declined = model(&[
            &[
                r#"{"step":1,"goal":"Notepad is in front"}"#,
                r#"{"act":1,"step":1,"do":"open","app":"Personnel SyntheticTitle - Notepad"}"#,
            ],
            &[r#"{"done":"Notepad is in front."}"#],
        ]);
        rig.run(&mut task("open Notepad"), &mut declined, false, usize::MAX);
        let lines = rig.log_lines();
        assert!(
            lines.iter().any(|line| line.contains(
                "instruction: Open the notepad window | control: - | action: open the notepad window | result: canceled"
            )),
            "a declined open names the window by its program: {lines:?}"
        );
        let mut rig = Rig::new();
        rig.desk.windows[1].title = "Personnel SyntheticTitle - Notepad".into();
        let mut approved = model(&[
            &[
                r#"{"step":1,"goal":"Notepad is in front"}"#,
                r#"{"act":1,"step":1,"do":"open","app":"Personnel SyntheticTitle - Notepad"}"#,
            ],
            &[r#"{"done":"Notepad is in front."}"#],
        ]);
        rig.run(&mut task("open Notepad"), &mut approved, true, usize::MAX);
        let approved_lines = rig.log_lines();
        assert!(
            approved_lines.iter().any(|line| line.contains(
                "instruction: Open the notepad window | control: - | action: open the notepad window | result: done"
            )),
            "{approved_lines:?}"
        );
        assert!(
            !lines
                .iter()
                .chain(&approved_lines)
                .any(|line| line.contains("SyntheticTitle")),
            "{lines:?} {approved_lines:?}"
        );
    }

    #[test]
    fn an_open_of_a_window_that_closed_during_its_question_never_logs_the_title() {
        let title = "Personnel SyntheticTitle - Notepad";
        let mut rig = Rig::new();
        rig.desk.windows[1].title = title.into();
        rig.close_while_asked = Some(title);
        let mut declined = model(&[&[
            r#"{"step":1,"goal":"Notepad is in front"}"#,
            r#"{"act":1,"step":1,"do":"open","app":"Personnel SyntheticTitle - Notepad"}"#,
        ]]);
        rig.run(&mut task("open Notepad"), &mut declined, false, usize::MAX);
        let lines = rig.log_lines();
        assert_eq!(rig.questions.len(), 1);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("action: open the notepad window")),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("SyntheticTitle")),
            "{lines:?}"
        );
    }

    #[test]
    fn an_open_of_a_listed_window_the_lookup_cannot_find_is_logged_as_a_window() {
        let title = "Personnel SyntheticTitle - Notepad";
        for answer in [false, true] {
            let mut rig = Rig::new();
            rig.desk.windows[1].title = title.into();
            rig.desk.lookup_fails = true;
            let mut model = model(&[&[
                r#"{"step":1,"goal":"Notepad is in front"}"#,
                r#"{"act":1,"step":1,"do":"open","app":"Personnel SyntheticTitle - Notepad"}"#,
            ]]);
            rig.run(&mut task("open Notepad"), &mut model, answer, usize::MAX);
            let lines = rig.log_lines();
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("action: open a window")),
                "{lines:?}"
            );
            assert!(
                !lines.iter().any(|line| line.contains("SyntheticTitle")),
                "{lines:?}"
            );
        }
    }

    #[test]
    fn a_caption_the_model_cases_differently_is_never_logged() {
        let title = "Personnel SyntheticTitle - Notepad";
        for asked in [
            "personnel synthetictitle - notepad",
            "PERSONNEL  SYNTHETICTITLE - NOTEPAD",
        ] {
            let mut rig = Rig::new();
            rig.desk.windows[1].title = title.into();
            rig.desk.lookup_fails = true;
            let reply = format!(r#"{{"act":1,"step":1,"do":"open","app":"{asked}"}}"#);
            let mut declined = model(&[&[r#"{"step":1,"goal":"Notepad is in front"}"#, &reply]]);
            rig.run(&mut task("open Notepad"), &mut declined, false, usize::MAX);
            let lines = rig.log_lines();
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("action: open a window")),
                "{lines:?}"
            );
            assert!(
                !lines
                    .iter()
                    .any(|line| line.to_lowercase().contains("synthetictitle")),
                "{lines:?}"
            );
        }
    }

    /// The fields of an activity-log line after its time stamp.
    fn fields(line: &str) -> Vec<&str> {
        line.split(" | ").skip(1).collect()
    }

    /// Notes each step a task ran in a saved-task journal, as the tray's recorder does.
    struct Journaling {
        journal: howlpc::skills::session::Journal,
        /// The window the planner said it acts in, when it said one.
        acting_in: Option<WindowView>,
    }

    impl Journaling {
        fn window() -> howlpc::skills::task::WindowView {
            howlpc::skills::task::WindowView {
                title: "Contact us - Example Shop".into(),
                class: "Chrome_WidgetWin_1".into(),
                process: "msedge.exe".into(),
            }
        }
    }

    impl Presenter for Journaling {
        fn stopped(&self) -> bool {
            false
        }

        fn paused(&self) -> bool {
            false
        }

        fn about_to_act(&mut self, _preview: &Preview) -> Proceed {
            Proceed::Act
        }

        fn acting_in(&mut self, window: Option<(WindowView, usize)>) {
            self.acting_in = window.map(|(window, _)| window);
        }

        fn reported(&mut self, scope: &mut dyn Scope, report: &Report) {
            let after = scope.snapshot();
            let window = self.acting_in.clone().unwrap_or_else(Self::window);
            self.journal
                .note(window, report, after, Some(false), Instant::now());
        }

        fn desk_step(&mut self, step: &Executed, outcome: &StepOutcome, impact: ProductImpact) {
            self.journal.note_step(
                Some(self.acting_in.clone().unwrap_or_else(Self::window)),
                step.clone(),
                outcome,
                impact,
                Instant::now(),
            );
        }
    }

    #[test]
    fn a_planner_task_is_saved_like_a_recorded_one_with_its_risky_step_still_risky() {
        let mut rig = Rig::new();
        rig.desk.windows[0].remove_first_after_action = false;
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The form is filled in and sent"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Ada"}"#,
            ],
            &[
                r#"{"step":2,"goal":"The form is sent"}"#,
                r#"{"act":2,"step":2,"do":"click","control":3}"#,
            ],
            &[
                r#"{"step":3,"goal":"The page is saved"}"#,
                r#"{"act":3,"step":3,"do":"press","keys":"ctrl+s"}"#,
            ],
            &[r#"{"done":"Sent the form."}"#],
        ]);
        let mut presenter = Journaling {
            journal: Default::default(),
            acting_in: None,
        };
        run(
            &mut task("send the contact form as Ada"),
            &mut model,
            &mut rig.desk,
            People {
                presenter: &mut presenter,
                ask: &mut |_: &Question| Some(Answer::Approved),
                log: &|_| {},
                stopped: &|| false,
                model_on: &|| true,
            },
            &mut (),
            &CorrectionLine::default(),
            &SystemClock::default(),
            Duration::from_millis(50),
        );
        assert_eq!(
            rig.actions(),
            [
                "type \"Ada\" into Name",
                "click Send message",
                "press Ctrl+S"
            ]
        );

        let dir = std::env::temp_dir().join(format!("howl-planner-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("skills.txt");
        let mut store = howlpc::skills::FileSkills::open(&path).unwrap();
        let saved =
            howlpc::skills::session::save(&mut store, &mut presenter.journal, "contact form");
        assert!(saved.done, "{}", saved.message);
        assert!(
            saved
                .message
                .contains("Left out 1 step: press ctrl+s: its effect was not confirmed"),
            "{}",
            saved.message
        );
        let task = howlpc::skills::TaskStore::task(&store, "contact form")
            .unwrap()
            .clone();
        let steps: Vec<String> = task.steps.iter().map(ToString::to_string).collect();
        assert_eq!(
            steps,
            [
                "type \"Ada\" into field \"Name\"",
                "press button \"Send message\""
            ]
        );
        assert!(matches!(
            task.steps[1],
            howlpc::skills::task::TaskStep::Control {
                impact: ProductImpact::Send,
                ..
            }
        ));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// Runs `replies` with every question approved, noting the steps in a saved-task
    /// journal, then saves it as "my saved task". Returns the save's result and the saved task.
    fn plan_and_save(
        rig: &mut Rig,
        replies: &[&[&str]],
    ) -> (
        howlpc::skills::session::SkillReply,
        Option<howlpc::skills::task::Task>,
    ) {
        let mut presenter = Journaling {
            journal: Default::default(),
            acting_in: None,
        };
        run(
            &mut task("do it"),
            &mut model(replies),
            &mut rig.desk,
            People {
                presenter: &mut presenter,
                ask: &mut |_: &Question| Some(Answer::Approved),
                log: &|_| {},
                stopped: &|| false,
                model_on: &|| true,
            },
            &mut (),
            &CorrectionLine::default(),
            &SystemClock::default(),
            Duration::from_millis(50),
        );
        let dir = std::env::temp_dir().join(format!(
            "howl-planner-save-{}-{}",
            std::process::id(),
            rig.log.borrow().len()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("skills-{:?}.txt", std::thread::current().id()));
        let mut store = howlpc::skills::FileSkills::open(&path).unwrap();
        let saved =
            howlpc::skills::session::save(&mut store, &mut presenter.journal, "my saved task");
        let task = howlpc::skills::TaskStore::task(&store, "my saved task").cloned();
        let _ = std::fs::remove_file(&path);
        (saved, task)
    }

    /// Runs a task whose model types "Ada", which the user did not give, into an empty
    /// Name field, approving the first question and declining any later one. The field
    /// fills in while the write is shown when `filled_in_preview`, and otherwise turns
    /// unreadable as the first question is answered. Returns each question's reason.
    fn unrequested_write_with_the_field_changing(
        filled_in_preview: bool,
    ) -> (Rig, Vec<&'static str>) {
        struct ChangingInPreview(Rc<RefCell<Option<String>>>, bool);
        impl Presenter for ChangingInPreview {
            fn stopped(&self) -> bool {
                false
            }
            fn paused(&self) -> bool {
                false
            }
            fn about_to_act(&mut self, _: &Preview) -> Proceed {
                if self.1 {
                    *self.0.borrow_mut() = Some("Keep this".into());
                }
                Proceed::Act
            }
        }
        let mut rig = Rig::new();
        let value = Rc::new(RefCell::new(Some(String::new())));
        rig.desk.windows[0].live_value = Some(value.clone());
        let mut questions = Vec::new();
        run(
            &mut task("fill the form"),
            &mut model(&[
                &[
                    r#"{"step":1,"goal":"The name is filled in"}"#,
                    r#"{"act":1,"step":1,"do":"type","control":1,"text":"Ada"}"#,
                ],
                &[r#"{"done":"Done."}"#],
            ]),
            &mut rig.desk,
            People {
                presenter: &mut ChangingInPreview(value.clone(), filled_in_preview),
                ask: &mut |question: &Question| {
                    questions.push(question.reason);
                    if questions.len() > 1 {
                        return Some(Answer::Declined);
                    }
                    if !filled_in_preview {
                        *value.borrow_mut() = None;
                    }
                    Some(Answer::Approved)
                },
                log: &|_| {},
                stopped: &|| false,
                model_on: &|| true,
            },
            &mut (),
            &CorrectionLine::default(),
            &SystemClock::default(),
            Duration::from_millis(50),
        );
        (rig, questions)
    }

    #[test]
    fn an_approved_unrequested_write_still_asks_before_typing_over_a_field_filled_in_preview() {
        let (rig, questions) = unrequested_write_with_the_field_changing(true);
        assert_eq!(
            questions,
            [Impact::Unrequested.reason(), Impact::Delete.reason()]
        );
        assert!(rig.actions().is_empty(), "{:?}", rig.actions());
    }

    #[test]
    fn an_approved_unrequested_write_still_asks_when_its_field_turns_unreadable() {
        let (rig, questions) = unrequested_write_with_the_field_changing(false);
        assert_eq!(
            questions,
            [Impact::Unrequested.reason(), Impact::Unknown.reason()]
        );
        assert!(rig.actions().is_empty(), "{:?}", rig.actions());
    }

    /// Saves a task whose model typed `text`, which the user did not give, into Name,
    /// with every live question approved; then reloads it and replays it into an empty
    /// Name field that holds text once the step is outlined when `filled_in_outline`.
    /// The replay approves every question but one about deleting. Returns the class of
    /// each replay question and what the replay did.
    fn replay_a_saved_unrequested_write(
        text: &str,
        filled_in_outline: bool,
    ) -> (Vec<ProductImpact>, Vec<String>) {
        use howlpc::actions::desktop::{DesktopAction, DesktopReport};
        use howlpc::skills::{
            FileSkills, TaskStore,
            replay::Confirmation,
            session::{ReplayDesktop, ReplayUi, replay},
        };

        type Value = Rc<RefCell<Option<String>>>;
        struct ReplayDesk(Log, Value);
        impl ReplayDesktop for ReplayDesk {
            fn windows(&mut self) -> Vec<WindowInfo> {
                vec![WindowInfo {
                    class: "Chrome_WidgetWin_1".into(),
                    process: "example shop".into(),
                    ..notepad_window(1, "Contact us - Example Shop")
                }]
            }
            fn execute(&mut self, _: &DesktopAction) -> Result<DesktopReport, DesktopError> {
                panic!("the shop's window is already open")
            }
            fn attach(&mut self, _: &WindowInfo) -> Option<Box<dyn Scope>> {
                let mut window = Window::new("Contact us - Example Shop", FORM, &self.0);
                window.live_value = Some(self.1.clone());
                Some(Box::new(window))
            }
        }
        struct Answering {
            asked: Vec<ProductImpact>,
            value: Value,
            fill: bool,
        }
        impl ReplayUi for Answering {
            fn stopped(&self) -> bool {
                false
            }
            fn progress(&mut self, _: &str) {}
            fn outline(&mut self, _: &Planned<'_>) -> Proceed {
                if self.fill {
                    *self.value.borrow_mut() = Some("Keep this".into());
                }
                Proceed::Act
            }
            fn announce_action(&mut self, _: &str) -> Proceed {
                Proceed::Act
            }
            fn show_step(&mut self, _: &str, _: Option<howlpc::uia::contract::Bounds>) -> bool {
                true
            }
            fn ask(&mut self, request: &Confirmation) -> bool {
                self.asked.push(request.impact);
                request.impact != ProductImpact::Delete
            }
        }

        let mut rig = Rig::new();
        let reply = format!(r#"{{"act":1,"step":1,"do":"type","control":1,"text":"{text}"}}"#);
        let (saved, task) = plan_and_save(
            &mut rig,
            &[
                &[r#"{"step":1,"goal":"The name is filled in"}"#, &reply],
                &[r#"{"done":"Filled in."}"#],
            ],
        );
        assert!(saved.done, "{}", saved.message);
        assert_eq!(rig.actions(), [format!("type {text:?} into Name")]);
        let dir = std::env::temp_dir().join(format!(
            "howl-planner-unrequested-{}-{text}-{filled_in_outline}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("skills.txt");
        FileSkills::open(&path)
            .unwrap()
            .save_task(task.expect("saved"))
            .unwrap();
        let reloaded = FileSkills::open(&path)
            .unwrap()
            .task("my saved task")
            .unwrap()
            .clone();
        std::fs::remove_dir_all(&dir).unwrap();

        let replayed = Log::default();
        let value = Rc::new(RefCell::new(Some(String::new())));
        let mut ui = Answering {
            asked: Vec::new(),
            value: value.clone(),
            fill: filled_in_outline,
        };
        replay(
            &reloaded,
            &mut ReplayDesk(replayed.clone(), value),
            &mut ui,
            &FixedPolicy,
            Duration::from_millis(50),
        );
        let did = replayed.borrow().clone();
        (ui.asked, did)
    }

    #[test]
    fn a_saved_write_of_text_you_did_not_give_asks_again_on_replay() {
        for text in ["Ada", "sk-live-7f3a9c2e"] {
            let (asked, did) = replay_a_saved_unrequested_write(text, false);
            assert_eq!(asked, [ProductImpact::Unknown], "{text}");
            assert_eq!(did, [format!("type {text:?} into Name")]);
        }
    }

    #[test]
    fn a_replayed_unrequested_write_still_asks_before_typing_over_a_field_filled_in_preview() {
        let (asked, did) = replay_a_saved_unrequested_write("Ada", true);
        assert_eq!(asked.last(), Some(&ProductImpact::Delete), "{asked:?}");
        assert!(did.is_empty(), "{did:?}");
    }

    #[test]
    fn a_saved_open_keeps_the_class_its_launch_asked_as() {
        let mut rig = Rig::new();
        rig.desk.starts = vec![("Notepad", r"C:\Users\me\Downloads\ExampleSetup.exe")];
        let (saved, task) = plan_and_save(
            &mut rig,
            &[
                &[
                    r#"{"step":1,"goal":"Notepad is open"}"#,
                    r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
                ],
                &[r#"{"done":"Opened."}"#],
            ],
        );
        assert!(saved.done, "{}", saved.message);
        let task = task.expect("saved");
        assert!(
            matches!(
                task.steps[0],
                howlpc::skills::task::TaskStep::Open {
                    impact: ProductImpact::Install,
                    ..
                }
            ),
            "{:?}",
            task.steps
        );
    }

    #[test]
    fn a_saved_open_keeps_the_start_menu_route_it_opened_by() {
        let mut rig = Rig::new();
        rig.desk.starts = vec![("Notepad", "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App")];
        let (saved, task) = plan_and_save(
            &mut rig,
            &[
                &[
                    r#"{"step":1,"goal":"Notepad is open"}"#,
                    r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
                ],
                &[r#"{"done":"Opened."}"#],
            ],
        );
        assert!(saved.done, "{}", saved.message);
        let task = task.expect("saved");
        let howlpc::skills::task::TaskStep::Open { app, .. } = &task.steps[0] else {
            panic!("{:?}", task.steps);
        };
        assert_eq!(
            *app,
            AppRef::Shell {
                target: r"shell:AppsFolder\Microsoft.WindowsNotepad_8wekyb3d8bbwe!App".into(),
                program: None,
            }
        );
    }

    #[test]
    fn a_planner_run_that_only_switched_saves_as_a_switch_to_that_program() {
        let mut rig = Rig::new();
        let (saved, task) = plan_and_save(
            &mut rig,
            &[
                &[
                    r#"{"step":1,"goal":"Notepad is in front"}"#,
                    r#"{"act":1,"step":1,"do":"switch","window":"Untitled - Notepad"}"#,
                ],
                &[r#"{"done":"Notepad is in front."}"#],
            ],
        );
        assert!(saved.done, "{}", saved.message);
        let task = task.expect("saved");
        assert_eq!(
            task.steps,
            [howlpc::skills::task::TaskStep::SwitchTo(
                howlpc::skills::task::WindowMatch::process("notepad")
            )]
        );
    }

    #[test]
    fn a_task_finishing_a_replay_asks_afresh_and_never_logs_the_saved_steps_as_your_words() {
        let saved = "Ada Lovelace";
        let instruction = format!(
            "Finish the saved task \"contact form\". Its steps: 1. press \"{saved}\"; 2. press button \"Send message\". 1 of 2 steps done; do not repeat them. Step 2 no longer matches the screen."
        );
        let replies: &[&str] = &[
            r#"{"step":1,"goal":"The message is sent"}"#,
            r#"{"act":1,"step":1,"do":"click","control":1}"#,
            r#"{"act":2,"step":1,"do":"click","control":2}"#,
            r#"{"done":"Sent."}"#,
        ];
        let mut logged = Vec::new();
        for planned in [
            task(&instruction),
            handed(&instruction, ProductImpact::Routine),
        ] {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(
                "Contact us - Example Shop",
                &[(Role::Other, saved), (Role::Button, "Send")],
                &rig.log,
            );
            let mut model = model(&[replies, &[r#"{"done":"Sent."}"#]]);
            let ended = rig.run(&mut { planned }, &mut model, true, usize::MAX);
            assert_eq!(
                ended.result.outcome,
                StepOutcome::Completed(Verification::Verified),
                "{}",
                ended.result.message
            );
            assert_eq!(rig.questions.len(), 1, "the send asks: {:?}", rig.questions);
            logged.push(rig.log_lines().join("\n"));
        }
        assert!(logged[0].contains(saved), "the user's own words name it");
        assert!(!logged[1].contains("Ada"), "{}", logged[1]);
    }

    /// Why the replay a fallback finishes stopped, as the replay said it.
    const REPLAYED: &str = "\"contact form\": Stopped at step 2 (press button \"Send message\"): that control is not on screen.";

    /// A task finishing a replay of "contact form" whose step 2 no longer resolves.
    fn handed(instruction: &str, floor: ProductImpact) -> PlanTask {
        finish_replay(
            &howlpc::skills::session::Rest {
                instruction: instruction.into(),
                floor,
                windows: Vec::new(),
            },
            Typed::default(),
            REPLAYED,
        )
    }

    #[test]
    fn a_long_saved_link_handed_to_the_planner_is_opened_as_saved() {
        let link = format!(
            "https://example.test/documents/{}?view=full",
            "quarterly-report-".repeat(12)
        );
        let instruction = format!(
            "Finish the saved task \"report\". Its steps: 1. press button \"Save\"; 2. open {link}. 1 of 2 steps done; do not repeat them. Step 2 no longer matches the screen."
        );
        let reply = format!(r#"{{"act":1,"step":1,"do":"open","app":"{link}"}}"#);
        let mut rig = Rig::new();
        let mut model = model(&[&[r#"{"step":1,"goal":"The report is open"}"#, &reply]]);
        rig.run(
            &mut handed(&instruction, ProductImpact::Routine),
            &mut model,
            true,
            usize::MAX,
        );
        assert!(
            rig.actions().contains(&format!("open {link}")),
            "{:?} {:?}",
            rig.actions(),
            rig.log_lines()
        );
    }

    #[test]
    fn a_task_drives_only_when_asked_and_a_replays_hand_off_never_does() {
        let replies: &[&str] = &[
            r#"{"step":1,"goal":"The form moves on"}"#,
            r#"{"act":1,"step":1,"do":"click","control":1}"#,
            r#"{"done":"Done."}"#,
        ];
        let routes = |drive: bool, planned: &mut PlanTask| {
            let mut rig = Rig::new();
            rig.drive = drive;
            rig.desk.windows[0] = Window::new(
                "Contact us - Example Shop",
                &[(Role::Button, "Go")],
                &rig.log,
            );
            rig.run(planned, &mut model(&[replies]), true, usize::MAX);
            assert_eq!(rig.actions(), ["click Go"]);
            std::mem::take(&mut rig.desk.windows[0].routes)
        };
        assert_eq!(routes(true, &mut task("press Go")), [Route::Drive]);
        assert_eq!(
            routes(false, &mut task("press Go")),
            [Route::ForegroundAllowed]
        );
        assert_eq!(
            routes(true, &mut handed(HANDED, ProductImpact::Routine)),
            [Route::ForegroundAllowed],
            "finishing a saved task's replay never drives"
        );
    }

    const HANDED: &str = "Finish the saved task \"contact form\". Its steps: 1. type \"Ada\" into field \"Name\"; 2. press button \"Send message\". 1 of 2 steps done; do not repeat them. Step 2 no longer matches the screen.";

    #[test]
    fn a_saved_risky_step_left_to_the_planner_asks_whatever_its_control_is_now_called() {
        let replies: &[&str] = &[
            r#"{"step":1,"goal":"The message is sent"}"#,
            r#"{"act":1,"step":1,"do":"click","control":1}"#,
            r#"{"done":"Sent."}"#,
        ];
        for name in ["Go", "Continue", "OK", "\u{27a4}", ""] {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(
                "Contact us - Example Shop",
                &[(Role::Button, name)],
                &rig.log,
            );
            rig.run(
                &mut handed(HANDED, ProductImpact::Send),
                &mut model(&[replies]),
                false,
                usize::MAX,
            );
            assert_eq!(rig.questions.len(), 1, "{name:?}: {:?}", rig.questions);
            assert_eq!(rig.questions[0].reason, Impact::Send.reason(), "{name:?}");
            assert!(rig.actions().is_empty(), "{name:?}: a no runs nothing");
        }

        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Contact us - Example Shop",
            &[(Role::Button, "Go")],
            &rig.log,
        );
        rig.run(
            &mut handed(HANDED, ProductImpact::Routine),
            &mut model(&[replies]),
            false,
            usize::MAX,
        );
        assert!(rig.questions.is_empty(), "nothing risky was left");
        assert_eq!(rig.actions(), ["click Go"]);
    }

    #[test]
    fn text_the_replay_typed_stays_out_of_the_fallbacks_log() {
        let typed = "Ada Lovelace";
        let replies: &[&str] = &[
            r#"{"step":1,"goal":"The form moves on"}"#,
            r#"{"act":1,"step":1,"do":"click","control":1}"#,
            r#"{"done":"Done."}"#,
        ];
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Contact us - Example Shop",
            &[(Role::Button, "Continue as Ada Lovelace")],
            &rig.log,
        );
        let mut replayed = Typed::default();
        replayed.note(Some(&Operation::SetValue(typed.into())));
        let mut planned = finish_replay(
            &howlpc::skills::session::Rest {
                instruction: HANDED.into(),
                floor: ProductImpact::Routine,
                windows: Vec::new(),
            },
            replayed,
            REPLAYED,
        );
        rig.run(&mut planned, &mut model(&[replies]), true, usize::MAX);
        assert_eq!(rig.actions(), [format!("click Continue as {typed}")]);
        let log = rig.log_lines().join("\n");
        assert!(!log.contains(typed), "{log}");
    }

    #[test]
    fn a_saved_label_in_the_handed_over_steps_is_not_text_you_gave() {
        let label = "Weekly reports";
        let instruction = format!(
            "Finish the saved task \"contact form\". Its steps: 1. press button \"{label}\"; 2. press button \"Send message\". 1 of 2 steps done; do not repeat them. Step 2 no longer matches the screen."
        );
        let replies: &[&str] = &[
            r#"{"step":1,"goal":"The name is filled in"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"Weekly reports"}"#,
            r#"{"done":"Done."}"#,
        ];
        let mut rig = Rig::new();
        rig.run(
            &mut handed(&instruction, ProductImpact::Routine),
            &mut model(&[replies]),
            false,
            usize::MAX,
        );
        assert_eq!(rig.questions.len(), 1, "{:?}", rig.questions);
        assert_eq!(rig.questions[0].reason, Impact::Unrequested.reason());
        assert!(rig.actions().is_empty());
    }

    #[test]
    fn a_model_failure_after_replayed_steps_keeps_where_the_replay_stopped() {
        let mut rig = Rig::new();
        let ended = rig.run(
            &mut handed(HANDED, ProductImpact::Send),
            &mut Failing(ModelFailure::MissingKey),
            true,
            usize::MAX,
        );
        assert!(rig.actions().is_empty());
        assert!(
            ended.result.message.starts_with(REPLAYED),
            "{}",
            ended.result.message
        );
        assert!(
            ended
                .result
                .message
                .contains("No API key is saved for this model"),
            "{}",
            ended.result.message
        );
        assert!(
            !ended.result.message.contains("Nothing was run"),
            "{}",
            ended.result.message
        );
    }

    #[test]
    fn a_planner_task_that_opened_an_app_saves_the_open() {
        let mut rig = Rig::new();
        let mut presenter = Journaling {
            journal: Default::default(),
            acting_in: None,
        };
        run(
            &mut task("open Notepad"),
            &mut model(&[
                &[
                    r#"{"step":1,"goal":"Notepad is open"}"#,
                    r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
                ],
                &[r#"{"done":"Opened Notepad."}"#],
            ]),
            &mut rig.desk,
            People {
                presenter: &mut presenter,
                ask: &mut |_: &Question| Some(Answer::Approved),
                log: &|_| {},
                stopped: &|| false,
                model_on: &|| true,
            },
            &mut (),
            &CorrectionLine::default(),
            &SystemClock::default(),
            Duration::from_millis(50),
        );
        assert_eq!(rig.actions(), ["open Notepad"]);
        let launched = howlpc::skills::task::WindowView {
            title: "Untitled - Notepad".into(),
            class: String::new(),
            process: "notepad.exe".into(),
        };
        assert_eq!(
            presenter.journal.entries()[0].step,
            Executed::Open {
                app: AppRef::Name("Notepad".into()),
                window: Some(launched),
            },
            "the window the launch produced, not the one that was in front"
        );
        let dir = std::env::temp_dir().join(format!("howl-planner-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("skills.txt");
        let mut store = howlpc::skills::FileSkills::open(&path).unwrap();
        let saved =
            howlpc::skills::session::save(&mut store, &mut presenter.journal, "notepad please");
        assert!(saved.done, "{}", saved.message);
        let steps: Vec<String> = howlpc::skills::TaskStore::task(&store, "notepad please")
            .unwrap()
            .steps
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert!(steps[0].to_lowercase().contains("notepad"), "{steps:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_step_in_an_app_the_planner_opened_behind_the_browser_is_saved_in_that_app() {
        let mut rig = Rig::new();
        let mut presenter = Journaling {
            journal: Default::default(),
            acting_in: None,
        };
        run(
            &mut task("open Notepad and click in the text"),
            &mut model(&[
                &[
                    r#"{"step":1,"goal":"Notepad is open"}"#,
                    r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
                ],
                &[
                    r#"{"step":2,"goal":"The text has focus"}"#,
                    r#"{"act":2,"step":2,"do":"click","control":5}"#,
                ],
                &[r#"{"done":"Done."}"#],
            ]),
            &mut rig.desk,
            People {
                presenter: &mut presenter,
                ask: &mut |_: &Question| Some(Answer::Approved),
                log: &|_| {},
                stopped: &|| false,
                model_on: &|| true,
            },
            &mut (),
            &CorrectionLine::default(),
            &SystemClock::default(),
            Duration::from_millis(50),
        );
        assert_eq!(rig.actions(), ["open Notepad", "click Text editor"]);
        let windows: Vec<&str> = presenter
            .journal
            .entries()
            .iter()
            .map(|entry| entry.window.title.as_str())
            .collect();
        assert_eq!(
            windows[1], "Untitled - Notepad",
            "the browser stayed in front, but the click went to Notepad: {windows:?}"
        );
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
        ]])
        .lines(&[r#"{"done":"Filled in the form."}"#]);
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
                "instruction: Click edit box (edit) in a window",
                "control: edit box",
                "action: click",
                "result: done",
                "approval: not needed",
            ]
        );
        assert_eq!(
            fields(&lines[1]),
            [
                "instruction: Type \"[typed text hidden]\" into edit box (edit) in a window",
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

    /// The typed text is hidden in its own slot of the instruction, so short text that
    /// also occurs in Howl's own words or the window's title neither garbles them nor
    /// shows where it was.
    #[test]
    fn a_planner_log_line_hides_short_typed_text_without_touching_howls_words() {
        let mut rig = Rig::new();
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The email is filled in"}"#,
            r#"{"act":1,"step":1,"do":"type","control":2,"text":"e"}"#,
            r#"{"done":"Filled in."}"#,
        ]]);
        rig.run(&mut task("fill in the form"), &mut model, true, usize::MAX);
        let lines = rig.log_lines();
        assert_eq!(lines.len(), 2, "the answer, then the step: {lines:#?}");
        for line in &lines {
            assert_eq!(
                fields(line)[0],
                "instruction: Type \"[typed text hidden]\" into edit box (edit) in a window",
                "{line}"
            );
        }
    }

    /// A later button whose label repeats text the task typed loses that text in every
    /// line about it: the question, the step and the note on why the task stopped.
    #[test]
    fn a_planner_log_line_hides_typed_text_a_later_button_repeats() {
        let secret = "meet me at 5, code 4417";
        for answer in [true, false] {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(
                "Messages",
                &[(Role::Edit, "Message"), (Role::Button, secret)],
                &rig.log,
            );
            let mut model = model(&[&[
                r#"{"step":1,"goal":"The message is written"}"#,
                &format!(r#"{{"act":1,"step":1,"do":"type","control":1,"text":"{secret}"}}"#),
                r#"{"step":2,"goal":"The message is pinned"}"#,
                r#"{"act":2,"step":2,"do":"click","control":2,"confirm":"Check first"}"#,
                r#"{"done":"Pinned."}"#,
            ]])
            .lines(&[r#"{"done":"Pinned."}"#]);
            let ended = rig.run(
                &mut task(&format!("type {secret} into the message box and pin it")),
                &mut model,
                answer,
                usize::MAX,
            );
            let mut lines = rig.log_lines();
            lines.extend(ended.note);
            assert!(lines.len() >= 3, "{lines:#?}");
            for line in &lines {
                assert!(!line.contains("4417"), "the typed text leaked into {line}");
            }
            assert!(
                lines[1..]
                    .iter()
                    .all(|line| line.contains("\"[typed text hidden]\"")),
                "{lines:#?}"
            );
        }
    }

    /// Run `acts`, one step each, in a window titled `title` with `controls`, and return
    /// every log line and the stop note.
    fn logged_run(
        title: &str,
        controls: &[(Role, &'static str)],
        acts: &[&str],
        words: &str,
    ) -> Vec<String> {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(title, controls, &rig.log);
        let mut script = Vec::new();
        for (index, act) in acts.iter().enumerate() {
            let step = index + 1;
            script.push(format!(r#"{{"step":{step},"goal":"Goal {step}"}}"#));
            script.push(act.replace("STEP", &step.to_string()));
        }
        script.push(r#"{"done":"Done."}"#.to_owned());
        let script: Vec<&str> = script.iter().map(String::as_str).collect();
        let mut model = model(&[&script, &[r#"{"done":"Done."}"#]]);
        let ended = rig.run(&mut task(words), &mut model, true, usize::MAX);
        let mut lines = rig.log_lines();
        lines.extend(ended.note);
        lines
    }

    fn assert_hidden(lines: &[String], value: &str) {
        assert!(!lines.is_empty());
        for line in lines {
            assert!(!line.contains(value), "{value} leaked into {line}");
        }
    }

    const MAILTO: &str = "mailto:demo@example.invalid?body=SyntheticDraftBody";
    /// A send button whose label holds a mail draft.
    const SEND_MAILTO: &str = "Send mailto:demo@example.invalid?body=SyntheticDraftBody";

    fn assert_no_mailto_data(lines: &[String]) {
        for value in ["demo@example.invalid", "SyntheticDraftBody"] {
            assert_hidden(lines, value);
        }
    }

    /// A window whose caption also holds a mail draft, and a control named the same.
    const CAPTION_WITH_MAILTO: &str =
        "PrivateRoster - mailto:demo@example.invalid?body=SyntheticDraftBody";

    #[test]
    fn a_label_that_copies_a_caption_holding_a_mail_draft_is_logged_as_a_window() {
        let lines = logged_run(
            CAPTION_WITH_MAILTO,
            &[(Role::Button, CAPTION_WITH_MAILTO)],
            &[r#"{"act":STEP,"step":STEP,"do":"click","control":1,"confirm":"Use this draft?"}"#],
            "choose the current draft",
        );
        assert!(
            lines.iter().any(|line| line.contains("by you")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "PrivateRoster");
        assert_no_mailto_data(&lines);
    }

    #[test]
    fn a_declined_control_that_copies_a_caption_holding_a_mail_draft_is_noted_as_a_window() {
        let caption = "Delete PrivateRoster - mailto:demo@example.invalid?body=SyntheticDraftBody";
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(caption, &[(Role::Button, caption)], &rig.log);
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The entry is removed"}"#,
            r#"{"act":1,"step":1,"do":"click","control":1}"#,
        ]]);
        let ended = rig.run(
            &mut task("remove this entry"),
            &mut model,
            false,
            usize::MAX,
        );
        assert!(rig.actions().is_empty());
        let note = ended.note.expect("a decline leaves a note");
        assert!(note.contains("You declined"), "{note}");
        let mut lines = rig.log_lines();
        lines.push(Entry::note(&note).line());
        assert_hidden(&lines, "PrivateRoster");
        assert_no_mailto_data(&lines);
    }

    #[test]
    fn an_administrator_block_on_a_caption_holding_a_mail_draft_never_names_it() {
        let caption = "PrivateRoster - Run as administrator mailto:demo@example.invalid";
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(caption, &[(Role::Button, caption)], &rig.log);
        let mut model = model(&[&[
            r#"{"step":1,"goal":"Open the tool"}"#,
            r#"{"act":1,"step":1,"do":"click","control":1}"#,
        ]]);
        let ended = rig.run(&mut task("use the button"), &mut model, true, usize::MAX);
        assert_eq!(ended.result.outcome, StepOutcome::Blocked);
        assert!(rig.actions().is_empty());
        let mut lines = rig.log_lines();
        lines.push(Entry::note(&ended.note.expect("a block leaves a note")).line());
        assert_hidden(&lines, "PrivateRoster");
        assert_hidden(&lines, "demo@example.invalid");
    }

    #[test]
    fn a_point_on_an_element_that_copies_a_caption_holding_a_mail_draft_logs_a_window() {
        let mut rig = split_rig(Some(found(CAPTION_WITH_MAILTO, Role::Button, 501)), None);
        rig.desk.windows[0] = Window::new(CAPTION_WITH_MAILTO, &[], &rig.log);
        let mut script = one_point(CLICK_AT);
        rig.run(&mut task("use the button"), &mut script, true, usize::MAX);
        assert!(pointed(&rig), "{:?}", rig.actions());
        let lines = rig.log_lines();
        assert!(
            lines.iter().any(|line| line.contains("control: a window")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "PrivateRoster");
        assert_no_mailto_data(&lines);
    }

    #[test]
    fn a_direct_click_on_a_control_named_like_its_window_never_logs_the_caption() {
        let caption = "PrivateRoster - Notes";
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(caption, &[(Role::Button, caption)], &rig.log);
        let mut model = model(&[]);
        tray_instruction(&mut rig, &format!("click {caption}"), &mut model);
        assert!(model.prompts.is_empty(), "the grammar ran it");
        assert_eq!(rig.actions(), [format!("click {caption}")]);
        let lines = rig.log_lines();
        assert!(
            lines.iter().any(|line| line.contains("result: done")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "PrivateRoster");
    }

    #[test]
    fn a_mail_draft_label_after_typing_mailto_is_still_hidden() {
        let lines = logged_run(
            "Links",
            &[(Role::Edit, "Filter"), (Role::Button, MAILTO)],
            &[
                r#"{"act":STEP,"step":STEP,"do":"type","control":1,"text":"mailto"}"#,
                r#"{"act":STEP,"step":STEP,"do":"click","control":2,"confirm":"Use this link?"}"#,
            ],
            "type mailto into Filter then click the link",
        );
        assert!(
            lines.iter().any(|line| line.contains("by you")),
            "{lines:#?}"
        );
        assert_no_mailto_data(&lines);
    }

    #[test]
    fn a_point_whose_label_holds_a_mail_draft_never_logs_it() {
        let mut rig = split_rig(Some(found(MAILTO, Role::Button, 501)), None);
        let mut script = one_point(
            r#"{"act":1,"step":1,"do":"click","at":[90,90],"what":"mailto:demo@example.invalid?body=SyntheticDraftBody","confirm":"Use this?"}"#,
        );
        rig.run(&mut task("use the button"), &mut script, true, usize::MAX);
        assert!(pointed(&rig), "{:?}", rig.actions());
        let lines = rig.log_lines();
        assert!(
            lines.iter().any(|line| line.contains("by you")),
            "{lines:#?}"
        );
        assert_no_mailto_data(&lines);
    }

    #[test]
    fn a_select_option_that_holds_a_mail_draft_is_never_logged() {
        let lines = logged_run(
            "Links",
            &[(Role::Other, "Links"), (Role::Button, MAILTO)],
            &[
                r#"{"act":STEP,"step":STEP,"do":"select","control":1,"option":"mailto:demo@example.invalid?body=SyntheticDraftBody","confirm":"Select this?"}"#,
            ],
            "choose the link",
        );
        assert!(
            lines.iter().any(|line| line.contains("by you")),
            "{lines:#?}"
        );
        assert_no_mailto_data(&lines);
    }

    #[test]
    fn a_typed_link_that_a_label_echoes_is_hidden_whole() {
        const TEXT: &str = "https://example.invalid/SyntheticCustomer4417?ref=NotReal";
        const LABEL: &str = "Reference https://example.invalid/SyntheticCustomer4417?ref=NotReal";
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Example form",
            &[(Role::Edit, "Search box"), (Role::Button, LABEL)],
            &rig.log,
        );
        let mut model = model(&[]);
        tray_instruction(
            &mut rig,
            &format!("type {TEXT} into Search box, then click {LABEL}"),
            &mut model,
        );
        assert!(model.prompts.is_empty(), "the grammar ran it");
        assert_eq!(
            rig.actions(),
            [
                format!("type {TEXT:?} into Search box"),
                format!("click {LABEL}")
            ]
        );
        let lines = rig.log_lines();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("action: click | result: done")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "SyntheticCustomer4417");
    }

    #[test]
    fn a_typed_value_holding_a_mail_draft_that_a_label_echoes_is_hidden_whole() {
        let lines = logged_run(
            "Links",
            &[
                (Role::Edit, "Search"),
                (
                    Role::Button,
                    "PrivateCode9841 mailto:demo@example.invalid?body=SyntheticDraftBody",
                ),
            ],
            &[
                r#"{"act":STEP,"step":STEP,"do":"type","control":1,"text":"PrivateCode9841 mailto:demo@example.invalid?body=SyntheticDraftBody"}"#,
                r#"{"act":STEP,"step":STEP,"do":"click","control":2,"confirm":"Choose that result?"}"#,
            ],
            "type PrivateCode9841 mailto:demo@example.invalid?body=SyntheticDraftBody into Search then click the result",
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("action: click") && line.contains("result: done")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "PrivateCode9841");
        assert_no_mailto_data(&lines);
    }

    #[test]
    fn a_question_added_after_the_outline_of_a_replayed_write_names_its_step_and_value() {
        use howlpc::actions::desktop::{DesktopAction, DesktopReport};
        use howlpc::skills::{
            contract::Anchor,
            replay::Confirmation,
            session::{ReplayDesktop, ReplayUi, replay},
            task::{Task, TaskOperation, TaskStep, Template},
        };

        type Value = Rc<RefCell<Option<String>>>;
        struct ReplayDesk(Log, Value);
        impl ReplayDesktop for ReplayDesk {
            fn windows(&mut self) -> Vec<WindowInfo> {
                vec![notepad_window(1, "Example form")]
            }
            fn execute(&mut self, _: &DesktopAction) -> Result<DesktopReport, DesktopError> {
                panic!("the form is already open")
            }
            fn attach(&mut self, _: &WindowInfo) -> Option<Box<dyn Scope>> {
                let mut window = Window::new("Example form", FORM, &self.0);
                window.live_value = Some(self.1.clone());
                Some(Box::new(window))
            }
        }
        struct FillsInOutline(Value, Vec<Confirmation>);
        impl ReplayUi for FillsInOutline {
            fn stopped(&self) -> bool {
                false
            }
            fn progress(&mut self, _: &str) {}
            fn outline(&mut self, _: &Planned<'_>) -> Proceed {
                *self.0.borrow_mut() = Some("An existing value".into());
                Proceed::Act
            }
            fn announce_action(&mut self, _: &str) -> Proceed {
                Proceed::Act
            }
            fn show_step(&mut self, _: &str, _: Option<howlpc::uia::contract::Bounds>) -> bool {
                true
            }
            fn ask(&mut self, request: &Confirmation) -> bool {
                self.1.push(request.clone());
                request.impact != ProductImpact::Delete
            }
        }
        let task = Task {
            name: "two steps".into(),
            home: None,
            steps: vec![
                TaskStep::Check {
                    role: Role::Edit,
                    name: Template::literal("Name"),
                },
                TaskStep::Control {
                    anchor: Anchor {
                        role: Role::Edit,
                        name: "Name".into(),
                    },
                    operation: TaskOperation::Set(Template::literal("Ada")),
                    impact: ProductImpact::Unknown,
                },
            ],
        };
        let value = Rc::new(RefCell::new(Some(String::new())));
        let replayed = Log::default();
        let mut person = FillsInOutline(value.clone(), Vec::new());
        replay(
            &task,
            &mut ReplayDesk(replayed.clone(), value),
            &mut person,
            &FixedPolicy,
            Duration::from_millis(50),
        );
        let asked: Vec<_> = person
            .1
            .iter()
            .map(|request| (request.step + 1, request.impact, request.value.as_deref()))
            .collect();
        assert_eq!(
            asked,
            [
                (2, ProductImpact::Unknown, Some("Ada")),
                (2, ProductImpact::Delete, Some("Ada")),
            ]
        );
        assert_eq!(person.1[1].description, person.1[0].description);
        assert!(replayed.borrow().is_empty(), "{:?}", replayed.borrow());
    }

    /// Runs the grammar on "type `typed` into Search box, then click `label`" in a form
    /// with that box and a button named `label`, and returns the log lines.
    fn grammar_typed_then_clicked(typed: &str, label: &'static str) -> Vec<String> {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Example form",
            &[(Role::Edit, "Search box"), (Role::Button, label)],
            &rig.log,
        );
        let mut model = model(&[]);
        tray_instruction(
            &mut rig,
            &format!("type {typed} into Search box, then click {label}"),
            &mut model,
        );
        assert!(model.prompts.is_empty(), "the grammar ran it");
        assert_eq!(
            rig.actions(),
            [
                format!("type {typed:?} into Search box"),
                format!("click {label}")
            ]
        );
        let lines = rig.log_lines();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("action: click | result: done")),
            "{lines:#?}"
        );
        lines
    }

    #[test]
    fn a_typed_mail_address_never_uncovers_the_draft_of_a_link_that_repeats_it() {
        let lines = grammar_typed_then_clicked(
            "mailto:demo@example.invalid",
            "Contact mailto:demo@example.invalid?body=SyntheticDraftBody",
        );
        assert_hidden(&lines, "SyntheticDraftBody");
        let lines = grammar_typed_then_clicked(
            "mailto:demo",
            "Contact mailto:demo@example.invalid?body=SyntheticDraftBody",
        );
        assert_no_mailto_data(&lines);
    }

    #[test]
    fn a_typed_link_never_uncovers_the_query_of_a_longer_link_that_starts_with_it() {
        let lines = grammar_typed_then_clicked(
            "https://example.invalid/lookup?query=Demo",
            "Reference https://example.invalid/lookup?query=DemoSyntheticQuery",
        );
        assert_hidden(&lines, "SyntheticQuery");
    }

    #[test]
    fn a_planner_click_never_uncovers_a_draft_or_query_after_typed_text_that_starts_it() {
        for (typed, label, private) in [
            (
                "mailto:demo@example.invalid",
                "mailto:demo@example.invalid?body=SyntheticDraftBody",
                "SyntheticDraftBody",
            ),
            (
                "https://example.invalid/page",
                "https://example.invalid/page?token=SyntheticToken",
                "SyntheticToken",
            ),
            (
                "https://example.invalid/items?q=books",
                "https://example.invalid/items?q=books&ref=PrivateRef987",
                "PrivateRef987",
            ),
        ] {
            let label: &'static str = Box::leak(label.to_owned().into_boxed_str());
            let typing =
                format!(r#"{{"act":STEP,"step":STEP,"do":"type","control":1,"text":"{typed}"}}"#);
            let lines = logged_run(
                "Links",
                &[(Role::Edit, "Address"), (Role::Button, label)],
                &[
                    &typing,
                    r#"{"act":STEP,"step":STEP,"do":"click","control":2,"confirm":"Use this link?"}"#,
                ],
                &format!("type {typed} into Address then click the link"),
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("action: click") && line.contains("by you")),
                "{lines:#?}"
            );
            assert_hidden(&lines, private);
        }
    }

    const TYPED_LINK: &str = "https://example.invalid/PrivateCase123?q=test";

    #[test]
    fn a_select_option_repeating_a_typed_link_never_logs_its_path() {
        let lines = logged_run(
            "Links",
            &[
                (Role::Edit, "Search"),
                (Role::Other, "Results"),
                (Role::Button, TYPED_LINK),
            ],
            &[
                r#"{"act":STEP,"step":STEP,"do":"type","control":1,"text":"https://example.invalid/PrivateCase123?q=test"}"#,
                r#"{"act":STEP,"step":STEP,"do":"select","control":2,"option":"https://example.invalid/PrivateCase123?q=test","confirm":"Choose it?"}"#,
            ],
            "type https://example.invalid/PrivateCase123?q=test into Search then choose the result",
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("action: select") && line.contains("by you")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "PrivateCase123");
    }

    #[test]
    fn a_point_label_repeating_a_typed_link_never_logs_its_path() {
        for what in [TYPED_LINK.to_owned(), format!("Reference {TYPED_LINK}")] {
            let mut rig = split_rig(Some(found(&what, Role::Button, 501)), None);
            rig.desk.windows[0] = Window::new("Links", &[(Role::Edit, "Search")], &rig.log);
            let click = format!(
                r#"{{"act":2,"step":2,"do":"click","at":[90,90],"what":"{what}","confirm":"Choose it?"}}"#
            );
            let mut script = model(&[
                &[
                    r#"{"step":1,"goal":"Search"}"#,
                    r#"{"act":1,"step":1,"do":"type","control":1,"text":"https://example.invalid/PrivateCase123?q=test"}"#,
                ],
                &[r#"{"step":2,"goal":"Click result"}"#, &click],
                &[r#"{"done":"Opened."}"#],
            ])
            .seeing();
            rig.run(
                &mut task(&format!(
                    "type {TYPED_LINK} into Search then click the result"
                )),
                &mut script,
                true,
                usize::MAX,
            );
            assert!(pointed(&rig), "{:?}", rig.actions());
            let lines = rig.log_lines();
            assert!(
                lines.iter().any(|line| line.contains("by you")),
                "{lines:#?}"
            );
            assert_hidden(&lines, "PrivateCase123");
        }
    }

    #[test]
    fn a_link_whose_query_holds_a_mail_draft_is_hidden_from_its_query_on() {
        for link in [
            "https://example.invalid/search?q=boats&ref=PrivateRef987",
            "https://example.invalid/search?q=boats&ref=PrivateRef987&contact=mailto:demo@example.invalid",
        ] {
            let lines = logged_run(
                "Links",
                &[
                    (Role::Edit, "Search"),
                    (Role::Button, Box::leak(link.to_owned().into_boxed_str())),
                ],
                &[
                    r#"{"act":STEP,"step":STEP,"do":"type","control":1,"text":"https://example.invalid/search?q=boats"}"#,
                    r#"{"act":STEP,"step":STEP,"do":"click","control":2,"confirm":"Open it?"}"#,
                ],
                "type https://example.invalid/search?q=boats into Search then click the result",
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("action: click") && line.contains("result: done")),
                "{lines:#?}"
            );
            assert_hidden(&lines, "PrivateRef987");
        }
    }

    #[test]
    fn a_planner_click_answer_and_step_never_log_a_mailto_label() {
        let lines = logged_run(
            "Example contact app",
            &[(Role::Button, MAILTO)],
            &[r#"{"act":STEP,"step":STEP,"do":"click","control":1,"confirm":"Check first"}"#],
            "click the contact button",
        );
        assert!(
            lines.iter().any(|line| line.contains("result: will run")),
            "{lines:#?}"
        );
        assert_no_mailto_data(&lines);
    }

    #[test]
    fn a_declined_click_never_names_a_mailto_label_in_its_stop_note() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new("Links", &[(Role::Button, SEND_MAILTO)], &rig.log);
        let mut model = model(&[&[
            r#"{"step":1,"goal":"Send a message"}"#,
            r#"{"act":1,"step":1,"do":"click","control":1}"#,
        ]]);
        let ended = rig.run(&mut task("Message them"), &mut model, false, usize::MAX);
        let mut lines = rig.log_lines();
        lines.push(Entry::note(&ended.note.expect("a decline leaves a note")).line());
        assert!(
            lines.iter().any(|line| line.contains("declined")),
            "{lines:#?}"
        );
        assert_no_mailto_data(&lines);
    }

    #[test]
    fn a_planner_click_on_a_control_named_like_a_seen_window_never_logs_the_caption() {
        let caption = "PrivateRoster - Notes";
        for answer in [true, false] {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(caption, &[(Role::Button, caption)], &rig.log);
            let mut model = model(&[&[
                r#"{"step":1,"goal":"The roster is chosen"}"#,
                r#"{"act":1,"step":1,"do":"click","control":1,"confirm":"Use it?"}"#,
                r#"{"done":"Done."}"#,
            ]]);
            let ended = rig.run(
                &mut task("choose the current roster"),
                &mut model,
                answer,
                usize::MAX,
            );
            assert!(model.prompts[0].user.contains(caption));
            let mut lines = rig.log_lines();
            lines.extend(ended.note);
            assert!(
                lines.iter().any(|line| line.contains("by you")),
                "{lines:#?}"
            );
            assert_hidden(&lines, "PrivateRoster");
        }
    }

    #[test]
    fn the_direct_grammar_never_logs_a_mailto_control() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new("Links", &[(Role::Other, MAILTO)], &rig.log);
        let mut model = model(&[]);
        let result = tray_instruction(&mut rig, &format!("click {MAILTO}"), &mut model);
        assert!(model.prompts.is_empty(), "the grammar ran it");
        assert_eq!(
            rig.actions(),
            [format!("click {MAILTO}")],
            "{:?}",
            result.outcome
        );
        assert_no_mailto_data(&rig.log_lines());
    }

    #[test]
    fn a_select_answer_never_quotes_an_option_that_copies_a_seen_caption() {
        let caption = "PrivateDraft - Mail";
        for answer in [true, false] {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(caption, &[(Role::Other, "Windows")], &rig.log);
            let mut model = model(&[&[
                r#"{"step":1,"goal":"The window is chosen"}"#,
                r#"{"act":1,"step":1,"do":"select","control":1,"option":"PrivateDraft - Mail","confirm":"Choose this window?"}"#,
            ]]);
            let ended = rig.run(
                &mut task("Select the current window in the list"),
                &mut model,
                answer,
                usize::MAX,
            );
            let mut lines = rig.log_lines();
            lines.extend(ended.note);
            assert!(
                lines.iter().any(|line| line.contains("by you")),
                "{lines:#?}"
            );
            assert_hidden(&lines, "PrivateDraft");
        }
    }

    #[test]
    fn an_administrator_block_by_id_never_names_a_seen_caption() {
        let caption = "PrivateRoster - Run as administrator";
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(caption, &[(Role::Button, caption)], &rig.log);
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The tool runs"}"#,
            r#"{"act":1,"step":1,"do":"click","control":1}"#,
        ]]);
        let ended = rig.run(&mut task("run the tool"), &mut model, true, usize::MAX);
        assert_eq!(ended.result.outcome, StepOutcome::Blocked);
        assert!(rig.actions().is_empty());
        assert_eq!(ended.reply, Some(reply_speech::ADMIN));
        let mut lines = rig.log_lines();
        let note = ended.note.expect("a block leaves a note");
        assert!(note.contains("administrator"), "{note}");
        lines.push(note);
        assert_hidden(&lines, "PrivateRoster");
    }

    #[test]
    fn a_drag_never_joins_its_two_controls_into_a_seen_caption() {
        let caption = "Budget draft onto Work queue";
        for answer in [true, false] {
            let mut rig = Rig::new();
            rig.desk.windows[0] = Window::new(
                caption,
                &[(Role::Button, "Budget draft"), (Role::Button, "Work queue")],
                &rig.log,
            );
            let mut model = model(&[&[
                r#"{"step":1,"goal":"The draft is queued"}"#,
                r#"{"act":1,"step":1,"do":"drag","control":1,"onto":2,"confirm":"Move it?"}"#,
                r#"{"done":"Done."}"#,
            ]]);
            let ended = rig.run(&mut task("queue the draft"), &mut model, answer, usize::MAX);
            assert!(model.prompts[0].user.contains(caption));
            let mut lines = rig.log_lines();
            lines.extend(ended.note);
            assert!(
                lines.iter().any(|line| line.contains("by you")),
                "{lines:#?}"
            );
            assert_hidden(&lines, caption);
        }
    }

    #[test]
    fn a_visual_drag_never_joins_what_it_found_into_a_seen_caption() {
        const CAPTION: &str = "Budget draft onto Work queue";
        let mut rig = canvas_rig();
        rig.desk.windows[0] = Window::new(CAPTION, &[], &rig.log);
        let mut canvas = Canvas::blank(256, 128);
        canvas.found = Some(found("Grab Budget draft", Role::Button, 501));
        canvas.found_right = Some(found("Work queue tile", Role::Button, 502));
        rig.desk.canvas = Some(canvas);
        let mut script = model(&[
            &[
                r#"{"step":1,"goal":"Move the document to the queue"}"#,
                r#"{"act":1,"step":1,"do":"drag","at":[75,60],"to":[171,60],"what":"document"}"#,
            ],
            &[r#"{"done":"Moved the document."}"#],
        ])
        .seeing();
        let end = rig.run(
            &mut task("move the document to the queue"),
            &mut script,
            true,
            usize::MAX,
        );
        assert_eq!(
            end.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert!(script.prompts[0].user.contains(CAPTION));
        let lines = rig.log_lines();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("action: drag at 75,60")),
            "{lines:#?}"
        );
        assert_hidden(&lines, CAPTION);
    }

    /// A click and a write log the window neutrally: its caption can hold a private
    /// document name or mailto data that the activity log never keeps.
    #[test]
    fn a_click_and_a_write_never_log_the_window_caption() {
        let lines = logged_run(
            "PrivateDraft - mailto:fake@example.invalid",
            &[(Role::Button, "Search"), (Role::Edit, "Query")],
            &[
                r#"{"act":STEP,"step":STEP,"do":"click","control":1}"#,
                r#"{"act":STEP,"step":STEP,"do":"type","name":"Query","text":"Lima"}"#,
            ],
            "Search for Lima",
        );
        assert_eq!(lines.len(), 2, "{lines:#?}");
        for value in ["PrivateDraft", "mailto:", "fake@example.invalid", "Lima"] {
            assert_hidden(&lines, value);
        }
    }

    fn notepad_window(handle: usize, title: &str) -> WindowInfo {
        WindowInfo {
            window: howlpc::actions::desktop::WindowRef {
                handle,
                process_id: handle as u32,
                thread_id: 1,
            },
            title: title.to_owned(),
            class: "Notepad".into(),
            process: "notepad.exe".into(),
            owner: None,
        }
    }

    /// An open that names a caption two windows share resolves to neither, and is still
    /// logged as a window, never by the caption.
    #[test]
    fn an_open_naming_a_caption_two_windows_share_never_logs_it() {
        let mut rig = Rig::new();
        let title = "PrivateDraft - Notepad";
        rig.desk.windows[0].title = title.into();
        rig.desk.windows[1].title = title.into();
        rig.desk.selector_windows = vec![notepad_window(1, title), notepad_window(2, title)];
        let mut model = model(&[&[
            r#"{"step":1,"goal":"Open the draft"}"#,
            r#"{"act":1,"step":1,"do":"open","app":"PrivateDraft - Notepad"}"#,
        ]]);
        rig.run(&mut task("Open my draft"), &mut model, false, usize::MAX);
        assert!(model.prompts[0].user.contains(
            "Window: PrivateDraft - Notepad\nOpen windows: \"PrivateDraft - Notepad #1\", \"PrivateDraft - Notepad #2\""
        ));
        let lines = rig.log_lines();
        assert_hidden(&lines, "PrivateDraft");
        assert!(
            lines.iter().all(|line| line.contains("Open a window")),
            "{lines:#?}"
        );
    }

    /// An open that copies the cut caption of the prompt's Window line, longer than the
    /// list's, matches no window and is still logged as a window.
    #[test]
    fn an_open_copying_the_prompts_cut_caption_never_logs_it() {
        let mut rig = Rig::new();
        let title = format!("PrivateDraft{} - Notepad", "xyz".repeat(35));
        let shown = format!("{}…", &title[..100]);
        rig.desk.selector_windows = vec![notepad_window(1, &title)];
        rig.desk.windows[0].title = title.clone();
        let app = format!(r#"{{"act":1,"step":1,"do":"open","app":"{shown}"}}"#);
        let mut model = model(&[&[r#"{"step":1,"goal":"Open the draft"}"#, &app]]);
        rig.run(&mut task("Open my draft"), &mut model, false, usize::MAX);
        assert!(
            model.prompts[0]
                .user
                .contains(&format!("Window: {shown}\n"))
        );
        assert_eq!(rig.questions.len(), 1);
        let lines = rig.log_lines();
        assert_hidden(&lines, "PrivateDraft");
        assert!(
            lines.iter().all(|line| line.contains("Open a window")),
            "{lines:#?}"
        );
    }

    /// An open that names a listed window as "the <caption>" is logged as a window even
    /// when that window has closed before the open plays.
    #[test]
    fn an_open_naming_the_caption_of_a_closed_window_never_logs_it() {
        let mut rig = Rig::new();
        rig.desk.windows[1].title = "SyntheticPersonnelRoster - Notepad".into();
        rig.desk.lookup_fails = true;
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The window is in front"}"#,
            r#"{"act":1,"step":1,"do":"open","app":"the SyntheticPersonnelRoster - Notepad"}"#,
        ]]);
        rig.run(
            &mut task("Open the Notepad window"),
            &mut model,
            true,
            usize::MAX,
        );
        assert!(
            model.prompts[0]
                .user
                .contains("SyntheticPersonnelRoster - Notepad")
        );
        let lines = rig.log_lines();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("result: could not act")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "SyntheticPersonnelRoster");
    }

    /// An open that names a closed window's caption quoted, as the window list prints
    /// it, or with spaces around it, is logged as a window, never by the caption.
    #[test]
    fn an_open_naming_a_quoted_or_padded_caption_never_logs_it() {
        for app in [
            "\"SyntheticPersonnelRoster - Notepad\"",
            " the SyntheticPersonnelRoster - Notepad ",
        ] {
            let mut rig = Rig::new();
            rig.desk.windows[1].title = "SyntheticPersonnelRoster - Notepad".into();
            rig.desk.lookup_fails = true;
            let act = format!(
                r#"{{"act":1,"step":1,"do":"open","app":{}}}"#,
                serde_json::to_string(app).unwrap()
            );
            let mut model = model(&[&[r#"{"step":1,"goal":"The roster is in front"}"#, &act]]);
            rig.run(&mut task("Open my notes"), &mut model, true, usize::MAX);
            let lines = rig.log_lines();
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("result: could not act")),
                "{app:?}: {lines:#?}"
            );
            assert_hidden(&lines, "SyntheticPersonnelRoster");
        }
    }

    /// An open after the user answers the model's question, of a window the model saw
    /// before asking and that closed meanwhile, is logged as a window, never by its title.
    #[test]
    fn an_open_after_a_question_naming_a_window_seen_before_it_never_logs_it() {
        let title = "PrivateRoster - Notepad";
        let mut rig = Rig::new();
        rig.desk.windows[1].title = title.into();
        let mut planned = task("Bring the roster into view");
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The roster is in front"}"#,
                r#"{"ask":"Do you mean the listed roster?"}"#,
            ],
            &[
                r#"{"act":1,"step":1,"do":"open","app":"PrivateRoster - Notepad","confirm":"Open the roster?"}"#,
            ],
        ]);
        assert!(rig.run(&mut planned, &mut model, true, usize::MAX).asked);
        assert!(model.prompts[0].user.contains(&format!("\"{title}\"")));
        let mut asked = Asked::default();
        let now = Instant::now();
        asked.keep(1, planned, now);
        rig.desk.closed.borrow_mut().push(title.into());
        let mut planned = asked.take(1, true, now).expect("same task continues");
        planned.instruct("Yes, that one");
        rig.run(&mut planned, &mut model, true, usize::MAX);
        assert!(
            !model.prompts[1]
                .user
                .lines()
                .any(|line| line.starts_with("Open windows:") && line.contains(title))
        );
        let lines = rig.log_lines();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("result: could not act")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "PrivateRoster");
    }

    /// A declined open that copies a title starting with a quote, from a dialog that
    /// closed after the prompt, is logged as a window, never by the title.
    #[test]
    fn a_declined_open_copying_a_title_that_starts_with_a_quote_never_logs_it() {
        let mut rig = Rig::new();
        let title = "\"PrivateDraft\" - Properties";
        rig.desk.windows[0].title = title.into();
        rig.desk.windows[0].title_after_first_read = Some("Untitled - Notepad".into());
        rig.desk.selector_windows = vec![notepad_window(2, "Untitled - Notepad")];
        let act = format!(
            r#"{{"act":1,"step":1,"do":"open","app":{}}}"#,
            serde_json::to_string(title).unwrap()
        );
        let mut model = model(&[&[r#"{"step":1,"goal":"The properties are open"}"#, &act]]);
        rig.run(
            &mut task("Open the properties"),
            &mut model,
            false,
            usize::MAX,
        );
        assert!(
            model.prompts[0]
                .user
                .contains(&format!("Window: {title}\n"))
        );
        let lines = rig.log_lines();
        assert_hidden(&lines, "PrivateDraft");
    }

    /// A saved task recorded with a switch to a window by its title, saved, reloaded and
    /// replayed until it hands over to the planner: the planner is told that title, and
    /// a declined open of it is logged as a window, never by the title.
    #[test]
    fn a_saved_switchs_window_title_is_not_logged_when_the_planner_finishes_the_replay() {
        use howlpc::actions::desktop::{DesktopAction, DesktopReport};
        use howlpc::skills::{
            FileSkills, TaskStore,
            record::{Executed, JournalEntry, Outcome, record_task},
            replay::Confirmation,
            session::{ReplayDesktop, ReplayUi, replay},
            task::WindowView,
        };

        struct ReplayDesk(Log);
        impl ReplayDesktop for ReplayDesk {
            fn windows(&mut self) -> Vec<WindowInfo> {
                vec![notepad_window(1, "Untitled - Notepad")]
            }
            fn execute(&mut self, _: &DesktopAction) -> Result<DesktopReport, DesktopError> {
                panic!("the replay stops before its window step")
            }
            fn attach(&mut self, _: &WindowInfo) -> Option<Box<dyn Scope>> {
                Some(Box::new(Window::new(
                    "Untitled - Notepad",
                    &[(Role::Button, "Continue"), (Role::Button, "Continue")],
                    &self.0,
                )))
            }
        }
        struct Watching;
        impl ReplayUi for Watching {
            fn stopped(&self) -> bool {
                false
            }
            fn progress(&mut self, _: &str) {}
            fn outline(&mut self, _: &Planned<'_>) -> Proceed {
                Proceed::Act
            }
            fn announce_action(&mut self, _: &str) -> Proceed {
                Proceed::Act
            }
            fn show_step(&mut self, _: &str, _: Option<howlpc::uia::contract::Bounds>) -> bool {
                true
            }
            fn ask(&mut self, _: &Confirmation) -> bool {
                false
            }
        }

        let title = "PrivateRoster - Notes";
        let mut rig = Rig::new();
        let editor = WindowView {
            title: "Untitled - Notepad".into(),
            process: "notepad.exe".into(),
            class: "Notepad".into(),
        };
        let before = Window::new(
            "Untitled - Notepad",
            &[(Role::Button, "Continue")],
            &rig.log,
        )
        .snapshot();
        let entry = |step| JournalEntry {
            window: editor.clone(),
            step,
            outcome: Outcome::Verified,
            impact: ProductImpact::Routine,
        };
        let journal = vec![
            entry(Executed::Control {
                action: howlpc::actions::contract::Action {
                    target: before.elements[0].reference,
                    operation: Operation::Invoke,
                },
                before: before.clone(),
                after: before,
            }),
            entry(Executed::SwitchTo(WindowView {
                title: title.into(),
                process: String::new(),
                class: "Notes".into(),
            })),
        ];
        let recorded = record_task("roster", &journal, &[]).unwrap().task;
        let dir = std::env::temp_dir().join(format!("howl-planner-switch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("skills.txt");
        FileSkills::open(&path)
            .unwrap()
            .save_task(recorded)
            .unwrap();
        let saved = FileSkills::open(&path)
            .unwrap()
            .task("roster")
            .unwrap()
            .clone();
        std::fs::remove_dir_all(&dir).unwrap();

        let replayed = replay(
            &saved,
            &mut ReplayDesk(rig.log.clone()),
            &mut Watching,
            &FixedPolicy,
            Duration::from_millis(50),
        );
        let rest = replayed
            .rest
            .expect("two Continue buttons hand over to the planner");
        rig.desk.lookup_fails = true;
        let mut planned = finish_replay(&rest, Typed::default(), &replayed.reply.message);
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The saved window is in front"}"#,
            r#"{"act":1,"step":1,"do":"open","app":"PrivateRoster - Notes","confirm":"Open it?"}"#,
        ]]);
        rig.run(&mut planned, &mut model, false, usize::MAX);
        assert!(
            model.prompts[0]
                .user
                .contains(&format!("switch to \"{title}\""))
        );
        assert!(rig.actions().is_empty());
        let lines = rig.log_lines();
        assert!(
            lines.iter().any(|line| line.contains("declined by you")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "PrivateRoster");
    }

    #[test]
    fn a_saved_switch_to_a_title_containing_text_is_not_logged_when_the_planner_opens_it_as_shown()
    {
        use howlpc::actions::desktop::{DesktopAction, DesktopReport};
        use howlpc::skills::{
            FileSkills, TaskStore,
            record::{Executed, JournalEntry, Outcome, record_task},
            replay::Confirmation,
            session::{ReplayDesktop, ReplayUi, replay},
            task::WindowView,
        };

        struct ReplayDesk(Log);
        impl ReplayDesktop for ReplayDesk {
            fn windows(&mut self) -> Vec<WindowInfo> {
                vec![notepad_window(1, "Untitled - Notepad")]
            }
            fn execute(&mut self, _: &DesktopAction) -> Result<DesktopReport, DesktopError> {
                panic!("the replay stops before its window step")
            }
            fn attach(&mut self, _: &WindowInfo) -> Option<Box<dyn Scope>> {
                Some(Box::new(Window::new(
                    "Untitled - Notepad",
                    &[(Role::Button, "Continue"), (Role::Button, "Continue")],
                    &self.0,
                )))
            }
        }
        struct Watching;
        impl ReplayUi for Watching {
            fn stopped(&self) -> bool {
                false
            }
            fn progress(&mut self, _: &str) {}
            fn outline(&mut self, _: &Planned<'_>) -> Proceed {
                Proceed::Act
            }
            fn announce_action(&mut self, _: &str) -> Proceed {
                Proceed::Act
            }
            fn show_step(&mut self, _: &str, _: Option<howlpc::uia::contract::Bounds>) -> bool {
                true
            }
            fn ask(&mut self, _: &Confirmation) -> bool {
                false
            }
        }

        let title = "PrivateRoster - Notes";
        let mut rig = Rig::new();
        let editor = WindowView {
            title: "Untitled - Notepad".into(),
            process: "notepad.exe".into(),
            class: "Notepad".into(),
        };
        let before = Window::new(
            "Untitled - Notepad",
            &[(Role::Button, "Continue")],
            &rig.log,
        )
        .snapshot();
        let entry = |step| JournalEntry {
            window: editor.clone(),
            step,
            outcome: Outcome::Verified,
            impact: ProductImpact::Routine,
        };
        let journal = vec![
            entry(Executed::Control {
                action: howlpc::actions::contract::Action {
                    target: before.elements[0].reference,
                    operation: Operation::Invoke,
                },
                before: before.clone(),
                after: before,
            }),
            entry(Executed::SwitchTo(WindowView {
                title: title.into(),
                process: String::new(),
                class: "Notes".into(),
            })),
        ];
        let recorded = record_task("roster", &journal, &[]).unwrap().task;
        let dir = std::env::temp_dir().join(format!(
            "howl-planner-switch-contains-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("skills.txt");
        FileSkills::open(&path)
            .unwrap()
            .save_task(recorded)
            .unwrap();
        let saved = FileSkills::open(&path)
            .unwrap()
            .task("roster")
            .unwrap()
            .clone();
        std::fs::remove_dir_all(&dir).unwrap();
        let mut saved = saved;
        let Some(howlpc::skills::task::TaskStep::SwitchTo(window)) = saved.steps.last_mut() else {
            panic!("the last step is the switch: {:?}", saved.steps);
        };
        window.title = Some(howlpc::skills::task::TitleMatch::Contains(
            howlpc::skills::task::Template::literal("PrivateRoster"),
        ));

        let replayed = replay(
            &saved,
            &mut ReplayDesk(rig.log.clone()),
            &mut Watching,
            &FixedPolicy,
            Duration::from_millis(50),
        );
        let rest = replayed
            .rest
            .expect("two Continue buttons hand over to the planner");
        rig.desk.lookup_fails = true;
        let mut planned = finish_replay(&rest, Typed::default(), &replayed.reply.message);
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The saved window is in front"}"#,
            r#"{"act":1,"step":1,"do":"open","app":"…PrivateRoster…","confirm":"Open it?"}"#,
        ]]);
        rig.run(&mut planned, &mut model, false, usize::MAX);
        assert!(
            model.prompts[0]
                .user
                .contains("switch to \"…PrivateRoster…\"")
        );
        assert!(rig.actions().is_empty());
        let lines = rig.log_lines();
        assert!(
            lines.iter().any(|line| line.contains("declined by you")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "PrivateRoster");
    }

    /// An open of a window the model saw on an earlier turn, which closed before the
    /// next prompt listed the windows, is logged as a window, never by its title.
    #[test]
    fn an_open_naming_a_window_seen_on_an_earlier_turn_never_logs_it() {
        let title = "PrivateRoster - Notepad";
        let mut rig = Rig::new();
        rig.desk.windows[1].title = title.into();
        rig.close_while_asked = Some(title);
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The message is sent"}"#,
                r#"{"step":2,"goal":"The roster is in front"}"#,
                r#"{"act":1,"step":1,"do":"click","control":3,"confirm":"Check first"}"#,
            ],
            &[r#"{"act":2,"step":2,"do":"open","app":"PrivateRoster - Notepad"}"#],
        ]);
        let ended = rig.run(
            &mut task("Send it, then open the roster"),
            &mut model,
            true,
            usize::MAX,
        );
        let lists = |user: &str| {
            user.lines().any(|line| {
                (line.starts_with("Window:") || line.starts_with("Open windows:"))
                    && line.contains(title)
            })
        };
        assert!(lists(&model.prompts[0].user));
        assert!(!lists(&model.prompts.last().unwrap().user));
        let mut lines = rig.log_lines();
        lines.extend(ended.note);
        assert_hidden(&lines, "PrivateRoster");
    }

    /// An open of a dialog whose title only the prompt's Window line showed, which
    /// closed before the action's reread, is logged as a window, never by its title.
    #[test]
    fn an_open_naming_a_dialog_that_closed_after_the_prompt_never_logs_it() {
        let mut rig = Rig::new();
        let title = "PrivateDraft - Properties";
        rig.desk.windows[0].title = title.into();
        rig.desk.windows[0].title_after_first_read = Some("Untitled - Notepad".into());
        rig.desk.selector_windows = vec![notepad_window(2, "Untitled - Notepad")];
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The properties are open"}"#,
            r#"{"act":1,"step":1,"do":"open","app":"PrivateDraft - Properties"}"#,
        ]]);
        rig.run(
            &mut task("Open the properties"),
            &mut model,
            false,
            usize::MAX,
        );
        assert!(
            model.prompts[0].user.contains(
                "Window: PrivateDraft - Properties\nOpen windows: \"Untitled - Notepad\"\n"
            )
        );
        let lines = rig.log_lines();
        assert_hidden(&lines, "PrivateDraft");
    }

    /// The title is its own slot: a control renamed for the log never stops the typed
    /// text in the title from being hidden.
    #[test]
    fn a_title_that_quotes_the_control_name_still_hides_the_typed_text() {
        let lines = logged_run(
            "Search results for 4417 - \"Search\"",
            &[(Role::Edit, "Search")],
            &[r#"{"act":STEP,"step":STEP,"do":"type","control":1,"text":"4417"}"#],
            "search for 4417",
        );
        assert_hidden(&lines, "4417");
    }

    /// Typed text joined to other characters in a title, label or option is still hidden.
    #[test]
    fn typed_text_joined_to_other_characters_is_hidden_in_title_and_labels() {
        let lines = logged_run(
            "4417.txt - Notepad",
            &[
                (Role::Edit, "Name"),
                (Role::Button, "Open 4417.txt"),
                (Role::Button, "Code4417"),
            ],
            &[
                r#"{"act":STEP,"step":STEP,"do":"type","control":1,"text":"4417"}"#,
                r#"{"act":STEP,"step":STEP,"do":"click","control":2}"#,
                r#"{"act":STEP,"step":STEP,"do":"click","control":3}"#,
            ],
            "type 4417 into the name box, open it and copy the code",
        );
        assert_hidden(&lines, "4417");
    }

    /// Text typed one character key at a time is remembered like typed text.
    #[test]
    fn text_typed_key_by_key_is_hidden_in_a_later_label() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Form",
            &[(Role::Edit, "Code"), (Role::Button, "Submit 417")],
            &rig.log,
        );
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"4"}"#,
                r#"{"act":1,"step":1,"do":"press","keys":"4"}"#,
            ],
            &[
                r#"{"step":1,"goal":"1"}"#,
                r#"{"act":2,"step":1,"do":"press","keys":"1"}"#,
            ],
            &[
                r#"{"step":1,"goal":"7"}"#,
                r#"{"act":3,"step":1,"do":"press","keys":"7"}"#,
            ],
            &[
                r#"{"step":1,"goal":"Submitted"}"#,
                r#"{"act":4,"step":1,"do":"click","control":2}"#,
            ],
            &[r#"{"done":"Entered."}"#],
        ]);
        rig.run(
            &mut task("enter the code and submit"),
            &mut model,
            true,
            usize::MAX,
        );
        let lines = rig.log_lines();
        assert!(
            lines.iter().any(|line| line.contains("action: click")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "417");
    }

    /// Run `text` through the command grammar, answering an earlier question with
    /// `pending`, and log its steps as the tray does.
    fn in_grammar(
        rig: &mut Rig,
        text: &str,
        pending: Option<&shell::PendingClarification>,
    ) -> StepResult {
        let shown = Cell::new(0);
        let mut presenter = Recorder {
            previews: &mut rig.previews,
            logged: &rig.logged,
            shown: &shown,
            stop_after: usize::MAX,
            focus: None,
            drive: false,
            correction: None,
            correct_at_notice: None,
        };
        run_in_grammar(
            rig.desk.scope(),
            &mut presenter,
            text,
            false,
            pending,
            Duration::from_millis(50),
            &mut || {},
        )
    }

    fn grammar_rig() -> Rig {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Form",
            &[
                (Role::Edit, "Search box"),
                (Role::Button, "Source Wikipedia"),
                (Role::Button, "Source docs"),
                (Role::Button, "Code 4417"),
            ],
            &rig.log,
        );
        rig
    }

    /// A later clause that repeats text an earlier clause typed is logged without it, in
    /// its instruction as in its control.
    #[test]
    fn a_later_clause_that_repeats_typed_text_is_logged_without_it() {
        let mut rig = grammar_rig();
        in_grammar(
            &mut rig,
            "type 4417 into Search box, then click Code 4417",
            None,
        );
        let lines = rig.log_lines();
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(
            lines[1].contains("instruction: click Code [typed text hidden] |"),
            "{lines:#?}"
        );
        assert_hidden(&lines, "4417");
    }

    /// The clauses that resume after a clarifying question keep the command's record of
    /// what it typed.
    #[test]
    fn clauses_resumed_after_a_clarifying_question_hide_earlier_typed_text() {
        let mut rig = grammar_rig();
        let asked = in_grammar(
            &mut rig,
            "type 4417 into Search box, then click Source, then click Code",
            None,
        );
        let pending = asked.clarification.expect("asks which Source");
        in_grammar(&mut rig, "Wikipedia", Some(&pending));
        let lines = rig.log_lines();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("instruction: click Code")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "4417");
    }

    /// The stop note names a blocked control as its step line does: a text field by
    /// its kind.
    #[test]
    fn the_administrator_stop_note_names_a_field_by_its_kind() {
        let lines = logged_run(
            "Form",
            &[(Role::Edit, "Run as administrator 9876")],
            &[r#"{"act":STEP,"step":STEP,"do":"click","control":1}"#],
            "click the box",
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("administrator actions (edit box)")),
            "{lines:#?}"
        );
        assert_hidden(&lines, "9876");
    }

    /// A Select's option is its own slot, hidden when it repeats typed text.
    #[test]
    fn a_select_option_that_repeats_typed_text_is_hidden() {
        let lines = logged_run(
            "Form",
            &[(Role::Edit, "Code"), (Role::Button, "Select 4417")],
            &[
                r#"{"act":STEP,"step":STEP,"do":"type","control":1,"text":"4417"}"#,
                r#"{"act":STEP,"step":STEP,"do":"select","control":2,"option":"4417","confirm":"Check first"}"#,
            ],
            "type the code and pick it",
        );
        assert!(lines.len() >= 2, "{lines:#?}");
        assert_hidden(&lines, "4417");
    }

    /// A grammar chain keeps one record of what it typed across its clauses.
    #[test]
    fn a_grammar_chain_hides_typed_text_a_later_clause_repeats() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Form",
            &[(Role::Edit, "Search"), (Role::Button, "Code 4417")],
            &rig.log,
        );
        let mut model = model(&[&[r#"{"done":"Done."}"#]]);
        tray_instruction(
            &mut rig,
            "type 4417 into Search, then click Code",
            &mut model,
        );
        let lines = rig.log_lines();
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert_hidden(&lines, "4417");
    }

    /// Typed text a blocked button repeats is hidden there too, in the stop note as well
    /// as on each step's line, and the window's title, which repeats it, is not logged.
    #[test]
    fn a_planner_log_line_hides_typed_text_a_title_or_blocked_button_repeats() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "4417 - Search",
            &[
                (Role::Edit, "Search"),
                (Role::Button, "Run as administrator 4417"),
            ],
            &rig.log,
        );
        let mut model = model(&[&[
            r#"{"step":1,"goal":"The search is typed"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"4417"}"#,
            r#"{"step":2,"goal":"The search runs"}"#,
            r#"{"act":2,"step":2,"do":"click","control":2}"#,
            r#"{"done":"Searched."}"#,
        ]]);
        let ended = rig.run(
            &mut task("type 4417 into the search box and run it"),
            &mut model,
            true,
            usize::MAX,
        );
        let mut lines = rig.log_lines();
        lines.extend(ended.note);
        assert!(lines.len() >= 2, "{lines:#?}");
        for line in &lines {
            assert!(!line.contains("4417"), "the typed text leaked into {line}");
        }
        assert!(lines[0].contains("in a window"), "{lines:#?}");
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

    /// A value control is named only when the user's words hold its whole name, not a
    /// longer word or number that contains it.
    #[test]
    fn a_planner_log_line_names_a_value_control_only_by_its_whole_name() {
        for (instruction, control) in [
            ("open order 120", "control: control"),
            ("open order 12", "control: 12"),
        ] {
            let mut rig = Rig::new();
            rig.desk.windows[0] =
                Window::new("Order - Example Shop", &[(Role::Other, "12")], &rig.log);
            let mut model = model(&[&[
                r#"{"step":1,"goal":"The order is open"}"#,
                r#"{"act":1,"step":1,"do":"click","control":1}"#,
                r#"{"done":"Opened."}"#,
            ]]);
            rig.run(&mut task(instruction), &mut model, true, usize::MAX);
            let lines = rig.log_lines();
            assert!(!lines.is_empty(), "{instruction}");
            for line in &lines {
                assert_eq!(fields(line)[1], control, "{instruction}: {line}");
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
                "instruction: Choose control in control (other) in a window",
                "control: control",
            ),
            (
                "Order - Example Shop",
                "12",
                "scroll the quantity list",
                r#"{"act":1,"step":1,"do":"scroll","control":1,"lines":12,"confirm":"Check first"}"#,
                "instruction: Scroll control (other) by 12 lines in a window",
                "control: control",
            ),
            (
                "Order 418",
                "418",
                "open the quantity list",
                r#"{"act":1,"step":1,"do":"click","control":1,"confirm":"Check first"}"#,
                "instruction: Click control (other) in a window",
                "control: control",
            ),
            (
                "Order - Example Shop",
                long,
                &long_instruction,
                r#"{"act":1,"step":1,"do":"click","control":1,"confirm":"Check first"}"#,
                "instruction: Click \"Number of boxes in this order, counted per carton at the dep…\" \
                 (other) in a window",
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

    #[test]
    fn a_planner_focus_and_double_click_run_through_the_loop() {
        let mut rig = Rig::new();
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The Email field has the focus"}"#,
                r#"{"act":1,"step":1,"do":"focus","control":2}"#,
            ],
            &[
                r#"{"step":2,"goal":"The Name item is open"}"#,
                r#"{"act":2,"step":2,"do":"double","control":1}"#,
            ],
            &[r#"{"done":"Focused and opened."}"#],
        ]);
        let ended = rig.run(
            &mut task("focus Email then open Name"),
            &mut model,
            false,
            usize::MAX,
        );
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified),
            "{}",
            ended.result.message
        );
        assert_eq!(
            rig.actions(),
            ["focus Email", "double-click Name"],
            "each acts on the control it named, through the loop"
        );
        let lines = rig.log_lines();
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert_eq!(fields(&lines[0])[1], "control: edit box");
        assert_eq!(fields(&lines[0])[2], "action: focus");
        assert_eq!(fields(&lines[1])[1], "control: edit box");
        assert_eq!(fields(&lines[1])[2], "action: double-click");
    }

    #[test]
    fn a_wait_survives_a_slow_stop_check() {
        let mut rig = Rig::new();
        rig.slow_stop = Some(Duration::from_millis(20));
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"A moment has passed"}"#,
                r#"{"act":1,"step":1,"do":"wait","ms":1}"#,
            ],
            &[r#"{"done":"Waited."}"#],
        ]);
        let ended = rig.run(&mut task("wait a moment"), &mut model, false, usize::MAX);
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified),
            "{}",
            ended.result.message
        );
    }

    #[test]
    fn a_wait_after_an_unconfirmed_click_stays_not_confirmed() {
        let mut rig = Rig::new();
        rig.desk.windows[0].silent = true;
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The form is cleared"}"#,
                r#"{"act":1,"step":1,"do":"click","control":4}"#,
            ],
            &[
                r#"{"cancel":1}"#,
                r#"{"step":2,"goal":"A moment has passed"}"#,
                r#"{"act":2,"step":2,"do":"wait","ms":5}"#,
            ],
            &[r#"{"done":"The form is clear."}"#],
        ]);
        let ended = rig.run(&mut task("clear the form"), &mut model, true, usize::MAX);
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Unknown),
            "{}",
            ended.result.message
        );
        assert!(
            ended.result.message.contains("Not confirmed"),
            "{}",
            ended.result.message
        );
    }

    #[test]
    fn focus_and_double_click_never_log_a_field_name_that_holds_private_text() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Contact us - Example Shop",
            &[(Role::Edit, "SECRET-7731")],
            &rig.log,
        );
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"The field has the focus"}"#,
                r#"{"act":1,"step":1,"do":"focus","control":1}"#,
            ],
            &[
                r#"{"step":2,"goal":"The field is open"}"#,
                r#"{"act":2,"step":2,"do":"double","control":1}"#,
            ],
            &[r#"{"done":"Focused and opened."}"#],
        ]);
        rig.run(
            &mut task("focus the field and open it"),
            &mut model,
            false,
            usize::MAX,
        );
        let lines = rig.log_lines();
        assert_eq!(lines.len(), 2, "{lines:#?}");
        for line in &lines {
            assert!(!line.contains("SECRET-7731"), "{line}");
        }
    }

    #[test]
    fn a_planner_wait_is_logged_as_done_without_a_screen_change() {
        let mut rig = Rig::new();
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"A moment has passed"}"#,
                r#"{"act":1,"step":1,"do":"wait","ms":20}"#,
            ],
            &[r#"{"done":"Waited."}"#],
        ]);
        let ended = rig.run(&mut task("wait a moment"), &mut model, false, usize::MAX);
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified),
            "{}",
            ended.result.message
        );
        let lines = rig.log_lines();
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert_eq!(
            fields(&lines[0]),
            [
                "instruction: Wait 20 ms",
                "control: -",
                "action: wait 20 ms",
                "result: done",
                "approval: not needed",
            ]
        );
    }

    #[test]
    fn copy_is_refused_unless_the_user_asked_to_copy() {
        for (instruction, copied) in [("look at the sketch", 0), ("copy the sketch", 1)] {
            let mut rig = canvas_rig();
            let mut model = model(&[
                &[
                    r#"{"step":1,"goal":"Copy the corner"}"#,
                    r#"{"act":1,"step":1,"do":"copy","box":[10,10,20,20]}"#,
                ],
                &[r#"{"done":"Copied."}"#],
            ])
            .seeing();
            let ended = rig.run(&mut task(instruction), &mut model, false, usize::MAX);
            assert_eq!(
                rig.desk.copied.len(),
                copied,
                "{instruction}: {}",
                ended.result.message
            );
        }
    }

    #[test]
    fn copy_puts_a_picture_on_the_clipboard_and_says_so() {
        let mut rig = canvas_rig();
        rig.desk.canvas = Some(Canvas::blank(200, 100));
        let width = rig.desk.canvas.as_ref().unwrap().frame.width as usize;
        let at = (10 * width + 10) * 4;
        rig.desk.canvas.as_mut().unwrap().frame.bgra[at..at + 3].copy_from_slice(&[10, 20, 30]);
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Copy the corner"}"#,
                r#"{"act":1,"step":1,"do":"copy","box":[10,10,20,20]}"#,
            ],
            &[r#"{"done":"Copied the corner."}"#],
        ])
        .seeing();
        let ended = rig.run(
            &mut task("copy the top left corner"),
            &mut model,
            false,
            usize::MAX,
        );
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified),
            "{}",
            ended.result.message
        );
        let copied = &rig.desk.copied[0];
        assert_eq!((copied.width, copied.height), (20, 20));
        assert_eq!(
            copied.bgra[..3],
            [10, 20, 30],
            "the picture starts at the box's corner"
        );
        assert!(
            rig.previews
                .iter()
                .any(|shown| shown.ends_with("Howl put a picture on your clipboard.")),
            "{:#?}",
            rig.previews
        );
        let lines = rig.log_lines();
        let line = lines
            .iter()
            .find(|line| line.contains("picture of a screen area"))
            .expect("the copy is logged");
        assert_eq!(
            fields(line),
            [
                "instruction: Copy",
                "control: -",
                "action: picture of a screen area",
                "result: done",
                "approval: not needed",
            ]
        );
    }

    /// A correction given while the copy's outline is up: the clipboard is untouched
    /// and the step is reported as not run.
    #[test]
    fn a_correction_during_the_copy_outline_writes_nothing() {
        let mut rig = canvas_rig();
        rig.desk.canvas = Some(Canvas::blank(200, 100));
        let line = CorrectionLine::default();
        line.begin();
        let mut planned = task("copy the sketch corner");
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Copy the corner"}"#,
                r#"{"act":1,"step":1,"do":"copy","box":[10,10,20,20]}"#,
            ],
            &[r#"{"done":"Left it as it was."}"#],
        ])
        .seeing();
        rig.correction = Some((line.clone(), 1, "actually, leave it as it is".into()));
        let ended = rig.run_inbox(
            &mut planned,
            &mut model,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );
        assert!(
            rig.desk.copied.is_empty(),
            "a correction during the outline leaves the clipboard alone"
        );
        assert!(
            !ended.result.message.starts_with("Done"),
            "{}",
            ended.result.message
        );
    }

    /// A correction given once the picture is on the clipboard does not undo it: the
    /// copy stays recorded as done and the correction is for the steps after it.
    #[test]
    fn a_correction_after_the_copy_keeps_it_done() {
        let mut rig = canvas_rig();
        rig.desk.canvas = Some(Canvas::blank(200, 100));
        let line = CorrectionLine::default();
        line.begin();
        let mut planned = task("copy the sketch corner");
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Copy the corner"}"#,
                r#"{"act":1,"step":1,"do":"copy","box":[10,10,20,20]}"#,
            ],
            &[r#"{"done":"Copied the corner."}"#],
        ])
        .seeing();
        rig.correct_at_notice = Some((line.clone(), "Thanks, leave everything as it is".into()));
        let ended = rig.run_inbox(
            &mut planned,
            &mut model,
            Answer::Approved,
            usize::MAX,
            &mut line.clone(),
            &line,
        );
        assert_eq!(rig.desk.copied.len(), 1, "the picture was written once");
        let next = &model.prompts[1].user;
        assert!(!next.contains("step 1 queued"), "{next}");
        assert!(next.contains("step 1 done"), "{next}");
        assert!(next.contains("Thanks, leave everything as it is"), "{next}");
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified),
            "{}",
            ended.result.message
        );
        assert_eq!(rig.desk.copied.len(), 1, "nothing copies a second time");
    }

    /// The outline comes before the first clipboard write: stopping at the first
    /// outline leaves the clipboard alone.
    #[test]
    fn copy_outlines_before_it_writes() {
        let mut rig = canvas_rig();
        rig.desk.canvas = Some(Canvas::blank(200, 100));
        let mut model = model(&[&[
            r#"{"step":1,"goal":"Copy the corner"}"#,
            r#"{"act":1,"step":1,"do":"copy","box":[10,10,20,20]}"#,
        ]])
        .seeing();
        rig.run(&mut task("copy the sketch corner"), &mut model, false, 1);
        assert_eq!(rig.previews.len(), 1, "{:?}", rig.previews);
        assert!(
            rig.desk.copied.is_empty(),
            "the first outline is the copy's own, before any write"
        );
        assert!(
            rig.desk.copied.is_empty(),
            "the first outline is the copy's own, before any write"
        );
    }

    #[test]
    fn copy_refuses_when_the_window_changed_since_the_model_looked() {
        let mut rig = Rig::new();
        rig.desk.canvas = None;
        rig.desk.windows[0] = Window::new("Untitled - Sketch", &[], &rig.log);
        rig.desk.windows[0].handle = Some(111);
        rig.desk.windows[0].pixels = Some(Frame {
            width: 200,
            height: 100,
            bgra: vec![255; 200 * 100 * 4],
        });
        rig.desk.windows[1].handle = Some(222);
        rig.desk.windows[1].pixels = Some(Frame {
            width: 200,
            height: 100,
            bgra: vec![42; 200 * 100 * 4],
        });
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Notepad is in front"}"#,
                r#"{"act":1,"step":1,"do":"switch","window":"Untitled - Notepad"}"#,
                r#"{"step":2,"goal":"Copy the corner"}"#,
                r#"{"act":2,"step":2,"do":"copy","box":[10,10,20,20]}"#,
            ],
            &[r#"{"done":"Copied the corner."}"#],
        ])
        .seeing();
        let ended = rig.run(
            &mut task("copy the top left corner of the sketch"),
            &mut model,
            false,
            usize::MAX,
        );
        assert!(
            rig.desk.copied.is_empty(),
            "nothing is copied from a window the model did not see"
        );
        assert!(
            !ended.result.message.starts_with("Done"),
            "{}",
            ended.result.message
        );
    }

    #[test]
    fn copy_never_logs_what_was_copied() {
        const SECRET: &str = "SECRET-7731";
        let mut rig = canvas_rig();
        rig.desk.windows[0] = Window::new(&format!("{SECRET} - Sketch"), &[], &rig.log);
        rig.desk.canvas.as_mut().unwrap().text = Some(SECRET.to_owned());
        let mut model = model(&[
            &[
                r#"{"step":1,"goal":"Copy the corner"}"#,
                r#"{"act":1,"step":1,"do":"copy","box":[10,10,20,20]}"#,
            ],
            &[r#"{"done":"Copied the corner."}"#],
        ])
        .seeing();
        rig.run(
            &mut task("copy the top left corner"),
            &mut model,
            false,
            usize::MAX,
        );
        assert_eq!(rig.desk.copied.len(), 1);
        let lines = rig.log_lines();
        assert!(
            lines.iter().all(|line| !line.contains(SECRET)),
            "{lines:#?}"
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
            "instruction: Click \"Send message\" (button) in a window",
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
        assert_eq!(ended.reply, Some(reply_speech::NO_ANSWER_STOP));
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
        assert_eq!(
            ended.reply,
            Some(reply_speech::PASSWORD),
            "the reply names the password refusal, not another block"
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
        assert_eq!(
            ended.reply,
            Some(reply_speech::PASSWORD),
            "the reply names the password refusal, not another block"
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

    const EXPLORER: &[(Role, &str)] = &[
        (Role::Other, "Report.txt"),
        (Role::Other, "Archive"),
        (Role::Other, "Recycle Bin"),
    ];

    fn explorer_rig() -> Rig {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new("Documents - File Explorer", EXPLORER, &rig.log);
        rig
    }

    fn drag_onto(onto: u32) -> ScriptedModel {
        model(&[&[
            r#"{"step":1,"goal":"The report is moved"}"#,
            &format!(r#"{{"act":1,"step":1,"do":"drag","control":1,"onto":{onto}}}"#),
            r#"{"done":"Moved the report."}"#,
        ]])
        .lines(&[r#"{"done":"Moved the report."}"#])
    }

    #[test]
    fn a_planner_drag_asks_once_as_a_move_runs_the_drag_and_logs_both_controls() {
        let mut rig = explorer_rig();
        let mut task = task("move Report.txt into Archive");
        let ended = rig.run(&mut task, &mut drag_onto(2), true, usize::MAX);
        assert_eq!(rig.actions(), ["drag Report.txt onto Archive"]);
        assert_eq!(task.queue().steps()[0].state, StepState::Done);
        assert_eq!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(rig.questions.len(), 1, "{:?}", rig.questions);
        assert_eq!(rig.questions[0].reason, Impact::Move.reason());
        assert_eq!(
            rig.questions[0].description,
            "Drag \"Report.txt\" (other) onto \"Archive\" (other) in \"Documents - File Explorer\""
        );
        let lines = rig.log_lines();
        let step = lines.last().expect("the drag is logged");
        assert!(
            fields(step).contains(&"control: Report.txt onto Archive"),
            "{step}"
        );
        assert!(fields(step).contains(&"action: drag"), "{step}");
        assert!(
            fields(step).contains(&"approval: approved by you"),
            "{step}"
        );
    }

    #[test]
    fn a_planner_drag_onto_the_recycle_bin_asks_as_a_delete_and_a_no_drags_nothing() {
        let mut rig = explorer_rig();
        let mut task = task("throw away the report");
        rig.run(&mut task, &mut drag_onto(3), false, usize::MAX);
        assert_eq!(rig.questions.len(), 1, "{:?}", rig.questions);
        assert_eq!(rig.questions[0].reason, Impact::Delete.reason());
        assert!(rig.actions().is_empty(), "{:?}", rig.actions());
        for line in rig.log_lines() {
            assert!(
                !line.contains("Report.txt"),
                "the user never named it: {line}"
            );
        }
    }

    #[test]
    fn every_answer_about_a_planner_drag_is_logged_as_the_drag_of_both_controls() {
        let mut rig = Rig::new();
        rig.desk.windows[0] = Window::new(
            "Downloads - File Explorer",
            &[(Role::Other, "Setup.exe"), (Role::Other, "Recycle Bin")],
            &rig.log,
        );
        let mut task = task("put Setup.exe in the Recycle Bin");
        rig.run(&mut task, &mut drag_onto(2), true, usize::MAX);
        let reasons: Vec<_> = rig.questions.iter().map(|q| q.reason).collect();
        assert_eq!(
            reasons,
            [Impact::Delete.reason(), Impact::Install.reason()],
            "the delete first, then the installer's own risk"
        );
        assert_eq!(rig.actions(), ["drag Setup.exe onto Recycle Bin"]);
        let answers: Vec<String> = rig
            .log_lines()
            .into_iter()
            .filter(|line| line.contains("will run"))
            .collect();
        assert_eq!(answers.len(), 2, "{answers:#?}");
        for line in &answers {
            let fields = fields(line);
            assert!(
                fields.contains(&"control: Setup.exe onto Recycle Bin"),
                "{line}"
            );
            assert!(fields.contains(&"action: drag"), "{line}");
        }
    }

    #[test]
    fn a_planner_drag_that_moved_nothing_fails_and_is_never_done() {
        let mut rig = explorer_rig();
        rig.desk.windows[0].silent = true;
        let mut task = task("move Report.txt into Archive");
        let ended = rig.run(&mut task, &mut drag_onto(2), true, usize::MAX);
        assert_eq!(rig.actions(), ["drag Report.txt onto Archive"]);
        assert!(
            matches!(task.queue().steps()[0].state, StepState::Failed(_)),
            "{:?}",
            task.queue().steps()[0].state
        );
        assert_ne!(
            ended.result.outcome,
            StepOutcome::Completed(Verification::Verified)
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
            ended.reply,
            Some(reply_speech::PASSWORD),
            "the reply names the password refusal, not another block"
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
            Box::new(std::iter::once(Err(ModelError::from_failure(self.0))))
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
    fn each_cloud_model_failure_speaks_its_own_reason() {
        let mut rig = Rig::new();
        let mut heard: Vec<&str> = Vec::new();
        for (failure, case) in [
            (ModelFailure::MissingKey, "a missing key"),
            (ModelFailure::WrongKey, "a wrong key"),
            (ModelFailure::Network, "no network"),
            (ModelFailure::Quota, "used-up quota"),
            (ModelFailure::Unreachable, "an unreachable local server"),
        ] {
            let ended = rig.run(
                &mut task("fill the form"),
                &mut Failing(failure),
                true,
                usize::MAX,
            );
            let said = ended.reply.expect("a model failure is spoken");
            assert_ne!(said, reply_speech::MODEL_ERROR, "{case} has its own reason");
            assert_ne!(
                said,
                reply_speech::ADMIN,
                "{case} is not an administrator block"
            );
            assert!(
                !heard.contains(&said),
                "{case} repeats another reason: {said}"
            );
            heard.push(said);
        }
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
        assert_eq!(ended.reply, Some(reply_speech::ASKED));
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

    struct ShownPress {
        previews: Vec<String>,
        proceed: Proceed,
    }

    impl Presenter for ShownPress {
        fn about_to_act(&mut self, preview: &Preview) -> Proceed {
            self.previews.push(preview.text.clone());
            self.proceed
        }

        fn stopped(&self) -> bool {
            false
        }

        fn paused(&self) -> bool {
            false
        }
    }

    fn shown(proceed: Proceed) -> ShownPress {
        ShownPress {
            previews: Vec::new(),
            proceed,
        }
    }

    /// Run `act` with `presenter` and questions answered `answer`: the result, the
    /// questions and the activity-log lines.
    fn run_press(
        desk: &mut FakeDesk,
        presenter: &mut dyn Presenter,
        answer: Answer,
        stopped: &dyn Fn() -> bool,
        act: impl FnOnce(&mut FakeDesk, &mut People<'_>) -> StepResult,
    ) -> (StepResult, Vec<Question>, Vec<String>) {
        let mut questions = Vec::new();
        let logged = RefCell::new(Vec::new());
        let result = {
            let mut ask = |question: &Question| {
                questions.push(question.clone());
                Some(answer)
            };
            let log = |entry: Entry| logged.borrow_mut().push(entry.line());
            let mut people = People {
                presenter,
                ask: &mut ask,
                log: &log,
                stopped,
                model_on: &|| false,
            };
            act(desk, &mut people)
        };
        (result, questions, logged.into_inner())
    }

    /// The window in front is a browser, where the tab and zoom chords mean what the
    /// phrases say.
    fn browser(rig: &mut Rig) {
        rig.desk.windows[rig.desk.current] = Window::new("Page - msedge", &[], &rig.log);
    }

    /// One phrase's run in a browser window, any question answered yes.
    fn instant_run(
        instant: InstantKey,
    ) -> (
        StepResult,
        Vec<String>,
        Vec<Question>,
        Vec<String>,
        Vec<String>,
    ) {
        let mut rig = Rig::new();
        browser(&mut rig);
        let mut presenter = shown(Proceed::Act);
        let (result, questions, logged) = run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| false,
            |desk, people| instant_carry_out(desk, people, instant),
        );
        (result, presenter.previews, questions, logged, rig.actions())
    }

    /// One phrase presses one chord with no model, asking first when `asks`.
    fn assert_instant(instant: InstantKey, chord: &str, asks: bool) {
        let (result, previews, questions, logged, actions) = instant_run(instant);
        assert_eq!(questions.len(), usize::from(asks), "{questions:?}");
        assert_eq!(previews, [format!("Pressing {chord}")]);
        assert_eq!(actions, [format!("press {chord}")]);
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Unknown),
            "a key press with no event seen is sent but unconfirmed"
        );
        let fields = fields(logged.last().unwrap());
        assert_eq!(
            fields[0],
            format!("instruction: Press {} where the focus is", instant.chord())
        );
        assert_eq!(fields[1], "control: -");
        assert_eq!(fields[2], format!("action: press {}", instant.chord()));
        assert_eq!(fields[3], "result: sent, no change confirmed");
        assert_eq!(
            fields[4],
            if asks {
                "approval: approved by you"
            } else {
                "approval: not needed"
            }
        );
    }

    #[test]
    fn next_tab_works_with_no_model() {
        assert_instant(InstantKey::NextTab, "Ctrl+Tab", false);
    }

    #[test]
    fn previous_tab_works_with_no_model() {
        assert_instant(InstantKey::PreviousTab, "Ctrl+Shift+Tab", false);
    }

    #[test]
    fn new_tab_works_with_no_model() {
        assert_instant(InstantKey::NewTab, "Ctrl+T", true);
    }

    #[test]
    fn zoom_in_works_with_no_model() {
        assert_instant(InstantKey::ZoomIn, "Ctrl+Plus", true);
    }

    #[test]
    fn zoom_out_works_with_no_model() {
        assert_instant(InstantKey::ZoomOut, "Ctrl+Minus", true);
    }

    #[test]
    fn close_tab_still_asks_when_safety_says_so() {
        for (answer, pressed) in [(Answer::Declined, false), (Answer::Approved, true)] {
            let mut rig = Rig::new();
            browser(&mut rig);
            let mut presenter = shown(Proceed::Act);
            let (_, questions, logged) = run_press(
                &mut rig.desk,
                &mut presenter,
                answer,
                &|| false,
                |desk, people| instant_carry_out(desk, people, InstantKey::CloseTab),
            );
            assert_eq!(questions.len(), 1, "{answer:?}");
            assert_eq!(questions[0].description, "Close the tab");
            assert_eq!(
                questions[0].reason,
                "This may close something with unsaved work."
            );
            assert_eq!(rig.actions().len(), usize::from(pressed), "{answer:?}");
            assert!(
                logged
                    .iter()
                    .any(|line| line.contains("approval: approved by you"))
                    == pressed,
                "{logged:?}"
            );
            assert!(
                logged
                    .iter()
                    .any(|line| line.contains("instruction: Close the tab")),
                "{logged:?}"
            );
        }
    }

    #[test]
    fn next_tab_in_edge_is_instant() {
        let mut rig = Rig::new();
        browser(&mut rig);
        let mut presenter = shown(Proceed::Act);
        let (result, questions, _) = run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| false,
            |desk, people| {
                run_instant(desk, people, "next tab").expect("Edge gets the instant tab switch")
            },
        );
        assert!(questions.is_empty(), "{questions:?}");
        assert_eq!(rig.actions(), ["press Ctrl+Tab"]);
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Unknown)
        );
    }

    #[test]
    fn zoom_out_in_excel_is_not_sent_as_an_instant_key() {
        let mut rig = Rig::new();
        rig.desk.windows[rig.desk.current] = Window::new("Budget - Excel", &[], &rig.log);
        let mut presenter = shown(Proceed::Act);
        run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| false,
            |desk, people| {
                run_instant(desk, people, "zoom out").unwrap_or_else(|| {
                    quick_result(StepOutcome::Unmatched, "the ordinary path runs")
                })
            },
        );
        assert!(rig.actions().is_empty(), "{:?}", rig.actions());
        assert!(presenter.previews.is_empty(), "{:?}", presenter.previews);
    }

    #[test]
    fn new_tab_in_word_is_not_sent_as_an_instant_key() {
        let mut rig = Rig::new();
        rig.desk.windows[rig.desk.current] = Window::new("Letter - Word", &[], &rig.log);
        let mut presenter = shown(Proceed::Act);
        run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| false,
            |desk, people| {
                run_instant(desk, people, "new tab").unwrap_or_else(|| {
                    quick_result(StepOutcome::Unmatched, "the ordinary path runs")
                })
            },
        );
        assert!(rig.actions().is_empty(), "{:?}", rig.actions());
        assert!(presenter.previews.is_empty(), "{:?}", presenter.previews);
    }

    #[test]
    fn instant_new_tab_asks_whenever_the_planner_press_would_ask() {
        for instant in [
            InstantKey::NextTab,
            InstantKey::PreviousTab,
            InstantKey::NewTab,
            InstantKey::CloseTab,
            InstantKey::ZoomIn,
            InstantKey::ZoomOut,
        ] {
            let mut rig = Rig::new();
            browser(&mut rig);
            // The planner's own inputs for the same press: this window, no focus known.
            let table = Table {
                version: 0,
                window: "Page - msedge".into(),
                window_id: None,
                controls: Vec::new(),
                focus: None,
            };
            let press = Action {
                id: 1,
                step: 1,
                op: Op::Press {
                    control: None,
                    keys: instant.chord().into(),
                },
                confirm: None,
                name: None,
            };
            let planner_asks = safety::classify(&press, &table).needs_approval();
            let mut presenter = shown(Proceed::Act);
            let (_, questions, _) = run_press(
                &mut rig.desk,
                &mut presenter,
                Answer::Approved,
                &|| false,
                |desk, people| instant_carry_out(desk, people, instant),
            );
            assert_eq!(
                questions.len(),
                usize::from(planner_asks),
                "{instant:?}: the instant path must ask whenever the planner would"
            );
        }
    }

    #[test]
    fn instant_phrase_with_no_window_never_calls_the_model() {
        let planned = Cell::new(0);
        let plan = |text: &str| {
            planned.set(planned.get() + 1);
            quick_result(StepOutcome::Unmatched, format!("the model path for {text}"))
        };
        let result = instant_without_window("next tab").unwrap_or_else(|| plan("next tab"));
        assert_eq!(planned.get(), 0, "no model is called");
        assert_eq!(result.message, "No active app window.");
        assert!(instant_without_window("click Save").is_none());
    }

    #[test]
    fn an_instant_next_tab_is_saved_in_the_task_journal() {
        let mut rig = Rig::new();
        browser(&mut rig);
        rig.desk.press_changes = true;
        let mut presenter = Journaling {
            journal: Default::default(),
            acting_in: None,
        };
        let (result, _, _) = run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| false,
            |desk, people| instant_carry_out(desk, people, InstantKey::NextTab),
        );
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        let mut store = instant_store("saved");
        let saved =
            howlpc::skills::session::save(&mut store, &mut presenter.journal, "my tab switch");
        assert!(saved.done, "{}", saved.message);
        assert!(!saved.message.contains("Left out"), "{}", saved.message);
        let task = howlpc::skills::TaskStore::task(&store, "my tab switch")
            .unwrap()
            .clone();
        let steps: Vec<String> = task.steps.iter().map(ToString::to_string).collect();
        assert_eq!(steps, ["press ctrl+tab"]);
    }

    #[test]
    fn an_unconfirmed_instant_press_is_reported_as_left_out() {
        let mut rig = Rig::new();
        browser(&mut rig);
        let mut presenter = Journaling {
            journal: Default::default(),
            acting_in: None,
        };
        // One confirmed press, so the task saves, then one whose effect is not seen.
        rig.desk.press_changes = true;
        let (confirmed, _, _) = run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| false,
            |desk, people| instant_carry_out(desk, people, InstantKey::NextTab),
        );
        assert_eq!(
            confirmed.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        rig.desk.press_changes = false;
        let (result, _, _) = run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| false,
            |desk, people| instant_carry_out(desk, people, InstantKey::NextTab),
        );
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Unknown)
        );
        let mut store = instant_store("left-out");
        let saved =
            howlpc::skills::session::save(&mut store, &mut presenter.journal, "my tab switch");
        assert!(
            saved
                .message
                .contains("Left out 1 step: press ctrl+tab: its effect was not confirmed"),
            "{}",
            saved.message
        );
    }

    /// An empty saved-task store of this test process, for the test named `name`.
    fn instant_store(name: &str) -> howlpc::skills::FileSkills {
        let dir =
            std::env::temp_dir().join(format!("howl-instant-save-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        howlpc::skills::FileSkills::open(dir.join("skills.txt")).unwrap()
    }

    #[test]
    fn skipping_an_approved_close_logs_skipped() {
        let mut rig = Rig::new();
        browser(&mut rig);
        let mut presenter = shown(Proceed::Skip);
        let (result, questions, logged) = run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| false,
            |desk, people| instant_carry_out(desk, people, InstantKey::CloseTab),
        );
        assert_eq!(questions.len(), 1, "the close was approved first");
        assert_eq!(result.outcome, StepOutcome::Skipped);
        assert!(rig.actions().is_empty());
        let last = fields(logged.last().unwrap());
        assert_eq!(
            last[3],
            "result: skipped by you in preview, nothing was run"
        );
    }

    #[test]
    fn open_zoom_in_with_a_zoom_in_button_clicks_the_button() {
        let mut rig = Rig::new();
        rig.desk.windows[rig.desk.current] =
            Window::new("Page - msedge", &[(Role::Button, "Zoom In")], &rig.log);
        let mut presenter = shown(Proceed::Act);
        run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| false,
            |desk, people| {
                run_instant(desk, people, "open Zoom In")
                    .unwrap_or_else(|| quick_result(StepOutcome::Unmatched, "the grammar takes it"))
            },
        );
        assert!(presenter.previews.is_empty(), "{:?}", presenter.previews);
        assert!(rig.actions().is_empty(), "{:?}", rig.actions());
        let mut model = model(&[]);
        let result = tray_instruction(&mut rig, "open Zoom In", &mut model);
        assert!(model.prompts.is_empty());
        assert_eq!(rig.actions(), ["click Zoom In"]);
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
    }

    #[test]
    fn a_polite_open_of_an_on_screen_control_clicks_the_control() {
        for (phrase, button) in [
            ("Open Next Tab please", "Next Tab"),
            ("open Previous Tab please", "Previous Tab"),
            ("could you open Zoom In", "Zoom In"),
            ("open Zoom In for me", "Zoom In"),
            ("open Zoom In please", "Zoom In"),
        ] {
            let mut rig = Rig::new();
            rig.desk.windows[rig.desk.current] =
                Window::new("Page - msedge", &[(Role::Button, button)], &rig.log);
            let mut presenter = shown(Proceed::Act);
            run_press(
                &mut rig.desk,
                &mut presenter,
                Answer::Approved,
                &|| false,
                |desk, people| {
                    run_instant(desk, people, phrase).unwrap_or_else(|| {
                        quick_result(StepOutcome::Unmatched, "the grammar takes it")
                    })
                },
            );
            assert!(
                presenter.previews.is_empty(),
                "{phrase}: {:?}",
                presenter.previews
            );
            assert!(rig.actions().is_empty(), "{phrase}: {:?}", rig.actions());
            let mut model = model(&[]);
            let result = tray_instruction(&mut rig, phrase, &mut model);
            assert!(model.prompts.is_empty(), "{phrase}");
            assert_eq!(rig.actions(), [format!("click {button}")], "{phrase}");
            assert_eq!(
                result.outcome,
                StepOutcome::Completed(Verification::Verified),
                "{phrase}"
            );
        }
    }

    #[test]
    fn an_instant_press_keeps_the_window_caption_out_of_the_log() {
        let mut rig = Rig::new();
        rig.desk.windows[rig.desk.current] = Window::new("SECRET-7731 - msedge", &[], &rig.log);
        let mut presenter = shown(Proceed::Act);
        let (_, questions, logged) = run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| false,
            |desk, people| instant_carry_out(desk, people, InstantKey::CloseTab),
        );
        assert!(!logged.join(" ").contains("SECRET-7731"), "{logged:?}");
        assert!(
            !presenter.previews.join(" ").contains("SECRET-7731"),
            "{:?}",
            presenter.previews
        );
        assert!(
            !questions
                .iter()
                .any(|question| question.description.contains("SECRET-7731")),
            "{questions:?}"
        );
    }

    #[test]
    fn a_stop_before_the_press_sends_nothing() {
        let mut rig = Rig::new();
        browser(&mut rig);
        let mut presenter = shown(Proceed::Act);
        let (result, questions, logged) = run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| true,
            |desk, people| instant_carry_out(desk, people, InstantKey::NextTab),
        );
        assert_eq!(result.outcome, StepOutcome::Stopped);
        assert!(rig.actions().is_empty() && presenter.previews.is_empty() && questions.is_empty());
        assert!(logged.is_empty(), "{logged:?}");
    }

    #[test]
    fn a_skip_in_preview_presses_nothing() {
        let mut rig = Rig::new();
        browser(&mut rig);
        let mut presenter = shown(Proceed::Skip);
        let (result, _, _) = run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| false,
            |desk, people| instant_carry_out(desk, people, InstantKey::ZoomIn),
        );
        assert_eq!(result.outcome, StepOutcome::Skipped);
        assert_eq!(presenter.previews, ["Pressing Ctrl+Plus"]);
        assert!(rig.actions().is_empty());
    }

    #[test]
    fn a_press_refused_because_the_focus_left_the_window_is_reported() {
        let mut rig = Rig::new();
        browser(&mut rig);
        rig.desk.focus_outside_for = Some("ctrl+tab");
        let mut presenter = shown(Proceed::Act);
        let (result, _, _) = run_press(
            &mut rig.desk,
            &mut presenter,
            Answer::Approved,
            &|| false,
            |desk, people| instant_carry_out(desk, people, InstantKey::NextTab),
        );
        assert_eq!(
            result.outcome,
            StepOutcome::ActionFailed(ActionError::Unavailable)
        );
        assert!(rig.actions().is_empty());
    }
}

#[cfg(all(windows, test))]
pub(super) use tray::LiveDesk;
#[cfg(windows)]
pub(super) use tray::{
    Ask, Tasks, ask_on_ui, ask_text_on_ui, early_step, open_early, run_background, warm_up,
};

/// The tray's live side: the window and desktop, the chosen model, the question box,
/// and the task kept while the model waits for the user's answer.
#[cfg(windows)]
#[allow(unsafe_code)]
mod tray {
    use super::*;
    use crate::jobs::{EndKind, JobContext, JobEnd, JobLimits, JobPeople, run_job};
    use crate::{
        correction::CorrectionLine,
        live::{self, TargetWindow},
        shell::PendingClarification,
    };
    use howlpc::{
        actions::{
            NativeDesktop,
            desktop::{
                AppSpec, DesktopAction, DesktopError, DesktopExecutor, DesktopReport, LaunchGate,
                WindowInfo, WindowRef, WindowSelector,
            },
            input::{self, Button, InputStep},
            open::{self, Opening},
        },
        app::driver::window::WindowScope,
        brain::{
            CredentialStore,
            models::{self, SettingsFile},
        },
        commands::quick::{self, Quick},
        llm::{LocalInstall, LocalModelConfig, memory::system_memory},
        planner::{SystemClock, early},
        vision::windows::PhysicalPixels,
    };
    use std::sync::{
        Arc,
        mpsc::{self, RecvTimeoutError},
    };
    use windows::Win32::{
        Foundation::{GlobalFree, HANDLE, HWND, POINT},
        System::{
            DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::CF_DIB,
        },
        UI::WindowsAndMessaging::{
            GA_ROOT, GUITHREADINFO, GetAncestor, GetCaretBlinkTime, GetForegroundWindow,
            GetGUIThreadInfo, GetWindowThreadProcessId, WindowFromPoint,
        },
    };

    const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
    const VERIFY_TIMEOUT: Duration = Duration::from_millis(750);
    const ANSWER_POLL: Duration = Duration::from_millis(15);
    /// How long a point action may take to show on screen, and how often Howl looks.
    const POINT_EFFECT: Duration = Duration::from_millis(1_500);
    /// How long the window may take to settle once the pointer rests on a point.
    const POINT_SETTLE: Duration = Duration::from_millis(500);
    /// The client-area pixels around a point that OCR reads, wide and short like a
    /// button or a line of text.
    const OCR_AREA: (u32, u32) = (240, 60);
    const POINT_POLL: Duration = Duration::from_millis(100);
    /// The longest caret blink Howl watches for before a point action.
    const BLINK_LIMIT: Duration = Duration::from_secs(1);

    /// A question the worker waits on while the tray window shows it.
    pub struct Ask {
        pub question: String,
        /// The fixed reason for the question, from [`Impact::reason`], which is safe to
        /// say aloud: the question itself can quote what the model meant to type.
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
        ask_text_on_ui(post, stopped, question.text(), question.reason)
    }

    /// [`ask_on_ui`] for a question already worded, such as a background job's, which
    /// names the job.
    pub fn ask_text_on_ui(
        post: &dyn Fn(Ask) -> bool,
        stopped: &dyn Fn() -> bool,
        question: String,
        reason: &'static str,
    ) -> Option<Answer> {
        let (answer, answered) = mpsc::sync_channel(1);
        if !post(Ask {
            question,
            reason,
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

    pub struct LiveDesk {
        /// `None` while no app window is in front.
        scope: Option<WindowScope>,
        nowhere: NoWindow,
        desktop: NativeDesktop,
    }

    impl LiveDesk {
        /// Read `target` to act in it.
        pub fn for_target(target: &TargetWindow) -> Option<Self> {
            let scope =
                WindowScope::attach(HWND(target.hwnd as *mut _), target.title.clone()).ok()?;
            Some(Self {
                scope: Some(scope),
                nowhere: NoWindow,
                desktop: NativeDesktop::new(),
            })
        }

        fn window(&self) -> Option<TargetWindow> {
            self.scope.as_ref().map(|scope| TargetWindow {
                hwnd: scope.window().0 as isize,
                title: scope.window_title().to_owned(),
            })
        }

        fn scoped(&mut self) -> Result<&mut WindowScope, String> {
            self.scope
                .as_mut()
                .ok_or_else(|| "no app window is in front".into())
        }

        /// Bring the scope's window to the front; returns how the desk names it.
        fn front(&mut self) -> Result<WindowRef, String> {
            let handle = self.scoped()?.window().0 as usize;
            let target = self
                .desktop
                .windows()
                .ok()
                .and_then(|windows| {
                    windows
                        .into_iter()
                        .find(|info| info.window.handle == handle)
                })
                .ok_or_else(|| "the window is no longer open".to_owned())?
                .window;
            match self
                .desktop
                .execute(&DesktopAction::SwitchTo(WindowSelector::Window(target)))
            {
                Ok(DesktopReport::Switched(report)) if report.activated() => Ok(target),
                _ => Err("the window could not be brought to the front".into()),
            }
        }

        /// Act on `window` from now on.
        fn attach(&mut self, window: WindowInfo) -> Result<(), String> {
            let title = window.title.clone();
            self.scope = Some(
                WindowScope::attach(HWND(window.window.handle as *mut _), window.title)
                    .map_err(|_| format!("could not read the \"{title}\" window"))?,
            );
            Ok(())
        }
    }

    /// Bring an open window to the front; `true` once it, or its dialog, is in front.
    fn bring_forward(desktop: &mut NativeDesktop, window: &WindowInfo) -> Result<bool, String> {
        match desktop.execute(&DesktopAction::SwitchTo(WindowSelector::Window(
            window.window,
        ))) {
            Ok(DesktopReport::Switched(report)) => Ok(report.activated()),
            Ok(_) => Ok(false),
            Err(error) => Err(format!(
                "could not bring \"{}\" to the front: {error}",
                window.title
            )),
        }
    }

    /// Carry out what opening `app` resolved to. Returns the window it ended in, if
    /// any, and whether that window was seen in front or opening.
    fn carry_out(
        desktop: &mut NativeDesktop,
        app: &str,
        opening: &Opening,
    ) -> Result<(Option<WindowInfo>, bool), Unopened> {
        let spec = match opening {
            Opening::Switch(window) => {
                let front = bring_forward(desktop, window).map_err(Unopened::Refused)?;
                return Ok((Some(window.clone()), front));
            }
            Opening::Launch { app, .. } => app.clone(),
        };
        let shell = matches!(spec, AppSpec::Shell { .. });
        let report = desktop
            .execute(&DesktopAction::Open {
                app: spec,
                timeout: OPEN_TIMEOUT,
            })
            .map_err(|error| Unopened::Refused(format!("could not open {app}: {error}")))?;
        let DesktopReport::Opened(report) = report else {
            return Err(Unopened::Refused(format!("could not open {app}")));
        };
        match report.window {
            Some((window, _)) => Ok((Some(window), true)),
            // A link or mail draft opened in an app that was already running shows no
            // new window to find; that is not a failure.
            None if shell => Ok((None, false)),
            None => Err(Unopened::NoWindow(format!(
                "{app} started, but its window was not found"
            ))),
        }
    }

    /// The no-model open and switch on this PC.
    struct NativeOpen(NativeDesktop);

    impl OpenDesk for NativeOpen {
        fn protected(&self, program: &str) -> bool {
            self.0.protected(program)
        }

        fn windows(&mut self) -> Result<Vec<WindowInfo>, DesktopError> {
            self.0.windows()
        }

        fn opening(&mut self, text: &str) -> Result<Opening, DesktopError> {
            self.0.opening(text)
        }

        fn carry_out(
            &mut self,
            name: &str,
            opening: &Opening,
        ) -> Result<(Option<WindowInfo>, bool), String> {
            carry_out(&mut self.0, name, opening).map_err(Unopened::message)
        }
    }

    /// Whether `name` is the whole title of an open window, or of several.
    fn names_open_window(name: &str) -> bool {
        NativeDesktop::new().windows().is_ok_and(|windows| {
            matches!(
                open::running(name, &windows),
                Ok(_) | Err(DesktopError::Ambiguous(_))
            )
        })
    }

    fn target_of(window: WindowInfo) -> TargetWindow {
        TargetWindow {
            hwnd: window.window.handle as isize,
            title: window.title,
        }
    }

    /// The early step for the app the words name, resolved as a normal open resolves
    /// it, or `None` when the final words must decide.
    pub fn early_step(name: &str, switch_only: bool) -> Option<early::Step> {
        let desktop = NativeDesktop::new();
        let opening = desktop.opening(name).ok();
        early::early_step(name, switch_only, opening.as_ref(), &|program| {
            desktop.protected(program)
        })
    }

    /// Open the early step now, while the user is still talking, on its own thread so
    /// listening goes on. Its final words decide whether it stands; `gate` calls it off
    /// until the program starts.
    pub fn open_early(step: early::Step, gate: Arc<LaunchGate>) -> early::EarlyOpen {
        early::EarlyOpen::start(NativeDesktop::gated(gate.clone()), gate, step, OPEN_TIMEOUT)
    }

    impl Desk for LiveDesk {
        fn protected(&self, program: &str) -> bool {
            self.desktop.protected(program)
        }

        fn scope(&mut self) -> &mut dyn Scope {
            match &mut self.scope {
                Some(scope) => scope,
                None => &mut self.nowhere,
            }
        }

        fn opening(&mut self, app: &str) -> Result<Opening, String> {
            self.desktop
                .opening(app)
                .map_err(|error| open::refusal(app, &error))
        }

        fn open(
            &mut self,
            app: &str,
            opening: &Opening,
        ) -> Result<(bool, Option<WindowView>), Unopened> {
            let (window, seen) = carry_out(&mut self.desktop, app, opening)?;
            let Some(window) = window else {
                return Ok((seen, None));
            };
            let view = WindowView {
                title: window.title.clone(),
                class: window.class.clone(),
                process: window.process.clone(),
            };
            self.attach(window).map_err(Unopened::NoWindow)?;
            Ok((seen, Some(view)))
        }

        fn switch(&mut self, window: &str) -> Result<(bool, String), String> {
            let found = self
                .desktop
                .windows()
                .and_then(|windows| open::running(window, &windows))
                .map_err(|error| open::refusal(window, &error))?;
            let front = bring_forward(&mut self.desktop, &found)?;
            let program = found.process.clone();
            self.attach(found)?;
            Ok((front, program))
        }

        fn windows(&mut self) -> Vec<String> {
            self.desktop
                .windows()
                .map(|windows| open::selectors(&windows))
                .unwrap_or_default()
        }

        fn window_in_front(&self) -> bool {
            self.scope.is_some()
        }

        fn scope_window(&mut self) -> Option<(WindowView, usize)> {
            let handle = self.scope.as_ref()?.window().0 as usize;
            let window = self
                .desktop
                .windows()
                .ok()?
                .into_iter()
                .find(|info| info.window.handle == handle)?;
            Some((
                WindowView {
                    title: window.title,
                    class: window.class,
                    process: window.process,
                },
                handle,
            ))
        }

        fn press(&mut self, chord: &Chord) -> Result<bool, PressRefused> {
            let window = self.scoped().map_err(PressRefused::Other)?.window();
            let target = self.front().map_err(PressRefused::Other)?;
            let Some(scope) = &self.scope else {
                return Err(PressRefused::Other("no app window is in front".into()));
            };
            // Look again now that the window is in front, right before sending.
            press_check(chord, focus_in(window), scope.focused_is_password())?;
            // A key such as Ctrl+A or Delete in an editor changes only the focused
            // control's selection or text, not the window.
            let text = scope.focused_text_state();
            match self.desktop.execute(&DesktopAction::Press {
                target: WindowSelector::Window(target),
                chord: *chord,
            }) {
                Ok(DesktopReport::Pressed(report)) => Ok(!report.changes.is_empty()
                    || text.is_some_and(|before| scope.focused_text_state() != Some(before))),
                Ok(_) => Ok(false),
                Err(error) => {
                    let problem = format!("could not press {chord}: {error}");
                    Err(if error.sent_nothing() {
                        PressRefused::Other(problem)
                    } else {
                        PressRefused::Interrupted(problem)
                    })
                }
            }
        }

        fn identity(&mut self, element: ElementRef) -> Option<Vec<i32>> {
            self.scope.as_mut()?.runtime_id(element)
        }

        fn is_password(&mut self, element: ElementRef) -> Option<bool> {
            self.scope.as_mut()?.is_password(element)
        }

        fn focused_is_password(&mut self) -> Option<bool> {
            self.scope.as_mut()?.focused_is_password()
        }

        fn copy_picture(&mut self, picture: &Frame) -> Result<(), String> {
            let (width, height) = (picture.width as i32, picture.height as i32);
            let row = picture.width as usize * 4;
            let pixels = row * picture.height as usize;
            let mut dib = Vec::with_capacity(40 + pixels);
            dib.extend_from_slice(&40u32.to_le_bytes());
            dib.extend_from_slice(&width.to_le_bytes());
            dib.extend_from_slice(&height.to_le_bytes());
            dib.extend_from_slice(&1u16.to_le_bytes());
            dib.extend_from_slice(&32u16.to_le_bytes());
            dib.extend_from_slice(&0u32.to_le_bytes());
            dib.extend_from_slice(&(pixels as u32).to_le_bytes());
            dib.extend_from_slice(&2835i32.to_le_bytes());
            dib.extend_from_slice(&2835i32.to_le_bytes());
            dib.extend_from_slice(&0u32.to_le_bytes());
            dib.extend_from_slice(&0u32.to_le_bytes());
            for line in (0..picture.height as usize).rev() {
                dib.extend_from_slice(&picture.bgra[line * row..(line + 1) * row]);
            }
            unsafe {
                OpenClipboard(None).map_err(|error| format!("the clipboard is busy ({error})"))?;
                let written = (|| {
                    EmptyClipboard()
                        .map_err(|error| format!("the clipboard was not cleared ({error})"))?;
                    let global = GlobalAlloc(GMEM_MOVEABLE, dib.len())
                        .map_err(|error| format!("no memory for the picture ({error})"))?;
                    let pointer = GlobalLock(global);
                    if pointer.is_null() {
                        let _ = GlobalFree(Some(global));
                        return Err("the picture memory was not locked".to_owned());
                    }
                    std::ptr::copy_nonoverlapping(dib.as_ptr(), pointer.cast::<u8>(), dib.len());
                    let _ = GlobalUnlock(global);
                    SetClipboardData(CF_DIB.0 as u32, Some(HANDLE(global.0))).map_err(|error| {
                        format!("the picture was not put on the clipboard ({error})")
                    })?;
                    Ok(())
                })();
                let _ = CloseClipboard();
                written
            }
        }

        fn capture(&mut self) -> Result<Frame, String> {
            let window = self.scoped()?.window();
            let in_front = unsafe { GetForegroundWindow() } == window;
            match self.scoped()?.focused_is_password() {
                Some(true) => return Err("a password field has the keyboard focus".into()),
                None if in_front => {
                    return Err(
                        "Howl cannot tell whether a password field has the keyboard focus".into(),
                    );
                }
                _ => {}
            }
            let _physical = PhysicalPixels::new();
            vision::windows::capture(window)
        }

        fn text_at(&mut self, at: Point) -> Option<String> {
            let frame = self.capture().ok()?;
            ocr_near(&frame, (at.x, at.y))
        }

        fn spot(&mut self, at: Point, size: (u32, u32)) -> Result<Spot, String> {
            let _physical = PhysicalPixels::new();
            let window = self.scoped()?.window();
            if vision::windows::client_size(window) != Some(size) {
                return Err("the window changed size since the screenshot".into());
            }
            let screen = vision::windows::client_to_screen(window, (at.x, at.y))
                .ok_or("the point is not on screen")?;
            let covering = unsafe {
                GetAncestor(
                    WindowFromPoint(POINT {
                        x: screen.0,
                        y: screen.1,
                    }),
                    GA_ROOT,
                )
            };
            if covering != window {
                return Err("another window covers that point".into());
            }
            let found = self
                .scoped()?
                .gestures()
                .and_then(|gestures| gestures.found_at(screen));
            Ok(Spot { screen, found })
        }

        fn point(
            &mut self,
            at: Point,
            pointer: Pointer,
            size: (u32, u32),
            spots: &[Spot],
            chosen: &Frame,
            stop: &dyn Fn() -> bool,
        ) -> Result<Option<PointEffect>, String> {
            let _physical = PhysicalPixels::new();
            let window = self.scoped()?.window();
            if unsafe { GetForegroundWindow() } != window {
                self.front()?;
            }
            let ends = match pointer {
                Pointer::Drag(to) => vec![at, to],
                _ => vec![at],
            };
            let near: Vec<(u32, u32)> = ends.iter().map(|end| (end.x, end.y)).collect();
            let now = settled(window, stop)?;
            if vision::changed_near(chosen, &now, &near, NEAR_POINT) {
                return Err("the window changed near the point since the screenshot".into());
            }
            let flickers = match pointer {
                Pointer::Hover => Vec::new(),
                _ => flickering(window, chosen, &now, stop)?,
            };
            let screen: Vec<(i32, i32)> = spots.iter().map(|spot| spot.screen).collect();
            let start = screen[0];
            // Rest the pointer on the start first, so that what resting there changes, such
            // as a hover tint, and the window's own focus drawing are in the baseline:
            // only what the action itself changes counts. Resting there is all a hover
            // does, so its baseline is the window before the pointer moved.
            self.scoped()?
                .gestures()
                .ok_or("Howl cannot use the pointer in this window")?
                .play_at(
                    &screen[..1],
                    &[InputStep::MoveTo {
                        x: start.0,
                        y: start.1,
                    }],
                    &[],
                    stop,
                )
                .map_err(|error| format!("the pointer could not move ({error:?})"))?;
            let before = match pointer {
                Pointer::Hover => now,
                _ => {
                    let rested = settled(window, stop)?;
                    if !reads_the_same(chosen, &rested, &flickers, &near, ocr_near) {
                        return Err(
                            "what is at the point changed when the pointer reached it".into()
                        );
                    }
                    rested
                }
            };
            for (end, spot) in ends.iter().zip(spots) {
                if self.spot(*end, size)? != *spot {
                    return Err("what is at the point changed since Howl checked it".into());
                }
            }
            let (steps, cancel) = match pointer {
                Pointer::Click => (input::click_steps(start, Button::Left, 1), Vec::new()),
                Pointer::Double => (input::click_steps(start, Button::Left, 2), Vec::new()),
                Pointer::Hover => (
                    vec![InputStep::MoveTo {
                        x: start.0,
                        y: start.1,
                    }],
                    Vec::new(),
                ),
                Pointer::Scroll(lines) => (input::scroll_steps(start, lines), Vec::new()),
                Pointer::Drag(_) => (
                    input::drag_steps(start, screen[1]),
                    input::drag_cancel(start),
                ),
            };
            self.scoped()?
                .gestures()
                .ok_or("Howl cannot use the pointer in this window")?
                .play_at(&screen, &steps, &cancel, stop)
                .map_err(|error| format!("the pointer action did not finish ({error:?})"))?;
            Ok(vision::wait_for_change(
                &before,
                POINT_EFFECT,
                POINT_POLL,
                &mut || vision::windows::capture(window).ok(),
                stop,
            )
            .map(|after| PointEffect { before, after }))
        }
    }

    /// The text Windows OCR reads in [`OCR_AREA`] around client-area pixel `at` of
    /// `frame`, enlarged twice, as Windows OCR reads small text better enlarged.
    fn ocr_near(frame: &Frame, at: (u32, u32)) -> Option<String> {
        let (left, top) = (
            at.0.saturating_sub(OCR_AREA.0 / 2),
            at.1.saturating_sub(OCR_AREA.1 / 2),
        );
        let (right, bottom) = (
            (left + OCR_AREA.0).min(frame.width),
            (top + OCR_AREA.1).min(frame.height),
        );
        let (width, height) = (right.checked_sub(left)?, bottom.checked_sub(top)?);
        let mut grey = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height * 2 {
            for x in 0..width * 2 {
                let at = (((top + y / 2) * frame.width + left + x / 2) * 4) as usize;
                let [b, g, r] = [frame.bgra[at], frame.bgra[at + 1], frame.bgra[at + 2]];
                grey.push(
                    ((29 * u16::from(b) + 150 * u16::from(g) + 77 * u16::from(r)) >> 8) as u8,
                );
            }
        }
        howlpc::ocr::read_gray(width * 2, height * 2, grey).ok()
    }

    /// What changes on its own in the window before the pointer moves, from `chosen` and
    /// `now` and captures over one caret blink, such as a blinking caret: one flag per
    /// pixel of `chosen`, for [`reads_the_same`].
    fn flickering(
        window: HWND,
        chosen: &Frame,
        now: &Frame,
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<bool>, String> {
        let mut flickers = vec![false; (chosen.width * chosen.height) as usize];
        vision::mark_flicker(chosen, now, &mut flickers);
        let blink = unsafe { GetCaretBlinkTime() };
        if blink == 0 || blink == u32::MAX {
            return Ok(flickers);
        }
        let deadline =
            Instant::now() + Duration::from_millis(blink.into()).min(BLINK_LIMIT) + POINT_POLL;
        while Instant::now() < deadline && !stop() {
            std::thread::sleep(POINT_POLL);
            vision::mark_flicker(chosen, &vision::windows::capture(window)?, &mut flickers);
        }
        Ok(flickers)
    }

    /// The window's pixels once two captures in a row agree, or the last capture when it
    /// has not settled within [`POINT_SETTLE`].
    fn settled(window: HWND, stop: &dyn Fn() -> bool) -> Result<Frame, String> {
        let deadline = Instant::now() + POINT_SETTLE;
        let mut last = vision::windows::capture(window)?;
        while Instant::now() < deadline && !stop() {
            std::thread::sleep(POINT_POLL);
            let now = vision::windows::capture(window)?;
            if !vision::changed(&last, &now) {
                return Ok(now);
            }
            last = now;
        }
        Ok(last)
    }

    /// The model a task would use now, from the saved settings and the local install.
    fn saved_choice(
        cloud: Result<ModelSettings, ModelFailure>,
        install: Option<&LocalInstall>,
    ) -> Choice {
        let total = system_memory().map(|memory| memory.total);
        let local = saved_local(LocalSettingsFile::default_location().as_ref(), total);
        choose(cloud, local, |spec| match install {
            Some(install) => install.check(spec).map(drop),
            None => Err(LocalModelError::NotDownloaded {
                item: spec.name.to_owned(),
            }),
        })
    }

    /// When the local model is the one a task would use, start it and read its system
    /// prompt in the background, so the first task does not wait for either.
    pub fn warm_up(local: &SharedModel) {
        let cloud =
            SettingsFile::default_location().map_or(Ok(ModelSettings::Off), |file| file.load());
        let install = LocalInstall::default_root().map(LocalInstall::new);
        if let (Choice::Local(spec), Some(install)) =
            (saved_choice(cloud, install.as_ref()), install)
        {
            let model = LocalModel::new(LocalModelConfig::new(install, spec.clone()));
            drop(local.warm_in_background(model));
        }
    }

    /// The tray's multi-step tasks. Kept on the worker thread between requests.
    #[derive(Default)]
    pub struct Tasks {
        asked: Asked,
        /// The local model stays loaded between tasks, and the tray warms it up.
        local: SharedModel,
        /// See [`Ended::note`].
        note: Option<String>,
        /// See [`Ended::reply`].
        reply: Option<&'static str>,
        /// The "Which one?" question a no-model open asked, until it is answered.
        choosing: Option<Choosing>,
    }

    impl Tasks {
        pub fn new(local: SharedModel) -> Self {
            Self {
                local,
                ..Self::default()
            }
        }

        /// Run a typed or spoken instruction. The fixed grammar runs it first, so a
        /// single command always runs as itself, unless it chains clauses the grammar
        /// cannot all carry out: then the planner gets the whole sentence before
        /// anything acts. When the grammar finds nothing to do and nothing ran, the
        /// planner takes over: `answer` continues the task whose
        /// question the user is answering in this window; otherwise a new task starts.
        /// `status` shows what Howl waits on, such as the local model loading.
        /// With no app window in front (`target` is `None`) the planner gets the
        /// instruction at once, starting from no window, so it can open an app first.
        /// Returns the window the request ended in, its result, and whether the model
        /// asked a question.
        #[allow(clippy::too_many_arguments)]
        pub fn run(
            &mut self,
            target: Option<&TargetWindow>,
            text: &str,
            spoken: bool,
            pending: Option<&PendingClarification>,
            answer: bool,
            presenter: &mut dyn Presenter,
            ask: &mut dyn FnMut(&Question) -> Option<Answer>,
            log: &dyn Fn(Entry),
            stopped: &dyn Fn() -> bool,
            status: &dyn Fn(&str),
            corrections: &CorrectionLine,
        ) -> (Option<TargetWindow>, StepResult, bool) {
            self.note = None;
            self.reply = None;
            let waiting = self.asked.take(
                target.map_or(0, |target| target.hwnd),
                answer,
                Instant::now(),
            );
            let choosing = self.choosing.take();
            if answer && let Some(choosing) = choosing {
                let mut people = People {
                    presenter: &mut *presenter,
                    ask: &mut *ask,
                    log,
                    stopped,
                    model_on: &|| false,
                };
                match choosing.answer(&mut NativeOpen(NativeDesktop::new()), &mut people, text) {
                    QuickEnd::Asked(result, choosing) => {
                        self.choosing = Some(choosing);
                        return (target.cloned(), result, true);
                    }
                    QuickEnd::Done(result, window) => {
                        return (
                            window.map(target_of).or_else(|| target.cloned()),
                            result,
                            false,
                        );
                    }
                    QuickEnd::NotFound => {}
                }
            }
            let fresh = waiting.is_none() && pending.is_none() && !answer;
            let quick = fresh
                .then(|| quick::parse_with(text, &names_open_window))
                .flatten();
            // "switch to X" runs at once; "open X" too, unless the window in front has a
            // control with exactly that name, which the grammar clicks.
            let quick_name = match quick {
                Some(Quick::Switch(name)) => Some((name, true)),
                Some(Quick::Open(name))
                    if target
                        .is_none_or(|target| opens_app(name, &live::control_names(target))) =>
                {
                    Some((name, false))
                }
                _ => None,
            };
            if let Some((name, switch_only)) = quick_name {
                let mut people = People {
                    presenter: &mut *presenter,
                    ask: &mut *ask,
                    log,
                    stopped,
                    model_on: &|| false,
                };
                let mut desk = NativeOpen(NativeDesktop::new());
                match quick_open(&mut desk, &mut people, name, switch_only) {
                    QuickEnd::NotFound => {}
                    QuickEnd::Done(result, window) => {
                        return (
                            window.map(target_of).or_else(|| target.cloned()),
                            result,
                            false,
                        );
                    }
                    QuickEnd::Asked(result, choosing) => {
                        self.choosing = Some(choosing);
                        return (target.cloned(), result, true);
                    }
                }
            }
            let Some(target) = target else {
                if let Some(result) = without_window(text) {
                    self.reply = Some(reply_speech::no_window(text));
                    return (None, result, false);
                }
                // A recognised instant phrase says it needs a window instead of
                // starting a model task.
                if fresh && let Some(result) = instant_without_window(text) {
                    return (None, result, false);
                }
                let task = match waiting {
                    Some(mut task) => {
                        task.instruct(text);
                        task
                    }
                    None => task(text),
                };
                let people = People {
                    presenter,
                    ask,
                    log,
                    stopped,
                    // `plan` asks the model it picks.
                    model_on: &|| false,
                };
                return self.plan(None, task, None, people, status, corrections);
            };
            // An instant key command presses one standard Windows shortcut with no
            // model: tab switching, a new or closed tab, or zoom. It runs before the
            // grammar so "next tab" is the tab shortcut even in a window with a control
            // named that; a phrase with more words is not one, so chains still go to
            // the planner.
            if fresh
                && instant::parse(text).is_some()
                && let Ok(scope) =
                    WindowScope::attach(HWND(target.hwnd as *mut _), target.title.clone())
            {
                let mut desk = LiveDesk {
                    scope: Some(scope),
                    nowhere: NoWindow,
                    desktop: NativeDesktop::new(),
                };
                let mut people = People {
                    presenter,
                    ask,
                    log,
                    stopped,
                    model_on: &|| false,
                };
                if let Some(result) = run_instant(&mut desk, &mut people, text) {
                    return (Some(target.clone()), result, false);
                }
            }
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
                        return self.plan(
                            Some(target),
                            task(text),
                            None,
                            people,
                            status,
                            corrections,
                        );
                    }
                    Handler::Unread => {
                        self.reply = Some(reply_speech::UNREAD_WINDOW);
                        return (Some(target.clone()), unread_window(), false);
                    }
                    Handler::Grammar => {}
                }
            }
            let (window, result) = live::run_on_window(target, text, spoken, pending, presenter);
            if !takes_over(text, &result, pending, stopped()) {
                return (Some(window), result, false);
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
            self.plan(Some(&window), task, grammar, people, status, corrections)
        }

        /// Run `planned`, a task that finishes a saved task's replay (see
        /// [`super::finish_replay`]), in `target`, or from no window when none is open.
        /// When it runs nothing, such as without a model, the result says first why the
        /// replay stopped.
        #[allow(clippy::too_many_arguments)]
        pub fn finish_replay(
            &mut self,
            target: Option<&TargetWindow>,
            planned: PlanTask,
            presenter: &mut dyn Presenter,
            ask: &mut dyn FnMut(&Question) -> Option<Answer>,
            log: &dyn Fn(Entry),
            stopped_by_user: &dyn Fn() -> bool,
            status: &dyn Fn(&str),
            corrections: &CorrectionLine,
        ) -> (Option<TargetWindow>, StepResult, bool) {
            self.note = None;
            let people = People {
                presenter,
                ask,
                log,
                stopped: stopped_by_user,
                // `plan` asks the model it picks.
                model_on: &|| false,
            };
            self.plan(target, planned, None, people, status, corrections)
        }

        /// Why the last task stopped on its own, for the activity log (see [`Ended::note`]).
        pub fn take_note(&mut self) -> Option<String> {
            self.note.take()
        }

        /// What to say aloud for the last task (see [`Ended::reply`]).
        pub fn take_reply(&mut self) -> Option<&'static str> {
            self.reply.take()
        }

        #[allow(clippy::too_many_arguments)]
        fn plan(
            &mut self,
            target: Option<&TargetWindow>,
            mut task: PlanTask,
            grammar: Option<StepResult>,
            people: People<'_>,
            status: &dyn Fn(&str),
            corrections: &CorrectionLine,
        ) -> (Option<TargetWindow>, StepResult, bool) {
            // While this task runs, the tray hands it what the user types or says. It
            // opens before the model loads, so a correction given meanwhile is kept.
            let _taking = corrections.taking();
            let replayed = task.replayed.clone();
            let not_run = |message: String| {
                let mut result = grammar.clone().unwrap_or_else(|| StepResult {
                    outcome: StepOutcome::Unmatched,
                    message: String::new(),
                    clarification: None,
                    confirmation: None,
                    executed_any: false,
                    skipped_any: false,
                    bounds: None,
                    dialog: None,
                    tour: None,
                });
                result.message = format!("{} {message}", result.message).trim().to_owned();
                result.message = after_replay(replayed.as_deref(), result.message);
                (target.cloned(), result, false)
            };
            let needs_model = |reason: &str| not_run(no_model(target.is_some(), reason.to_owned()));
            let saved_cloud = || {
                SettingsFile::default_location().map_or(Ok(ModelSettings::Off), |file| file.load())
            };
            let install = LocalInstall::default_root().map(LocalInstall::new);
            let cloud_now = saved_cloud();
            let choice = saved_choice(cloud_now.clone(), install.as_ref());
            // The settings are read again before each request, so switching the cloud
            // model off in the Models window stops a running task.
            let model_on = {
                let choice = choice.clone();
                move || choice.still_on(saved_cloud())
            };
            let mut cloud_model;
            let mut local_model;
            let mut unready;
            let model: &mut dyn Model = match choice {
                Choice::None(message) => {
                    self.reply = Some(reply_speech::not_started(
                        &message,
                        target.is_some(),
                        &cloud_now,
                    ));
                    return needs_model(&message);
                }
                Choice::Cloud(settings) => {
                    match models::open(&settings, CredentialStore::default()) {
                        Ok(Some(model)) => {
                            cloud_model = model;
                            &mut cloud_model
                        }
                        Ok(None) => {
                            self.reply = Some(reply_speech::NO_MODEL);
                            return needs_model(NEEDS_MODEL);
                        }
                        Err(failure) => {
                            self.reply = Some(reply_speech::model_failure(failure));
                            return not_run(format!("{} {NOTHING_RUN}", failure.message()));
                        }
                    }
                }
                Choice::Local(spec) => {
                    let Some(install) = install else {
                        self.reply = Some(reply_speech::LOCAL_NOT_DOWNLOADED);
                        return needs_model(NOT_DOWNLOADED);
                    };
                    let wanted = LocalModel::new(LocalModelConfig::new(install, spec.clone()));
                    match ready_local(&self.local, wanted, people.stopped, status) {
                        Ok(local) => {
                            local_model = local;
                            &mut *local_model
                        }
                        Err(failed) => {
                            self.reply = Some(reply_speech::LOCAL_PROBLEM);
                            unready = failed;
                            &mut unready
                        }
                    }
                }
            };
            let scope = match target {
                Some(target) => match reattached(
                    WindowScope::attach(HWND(target.hwnd as *mut _), target.title.clone()),
                    people.stopped,
                ) {
                    Ok(scope) => scope,
                    Err(_) => {
                        self.reply = Some(reply_speech::UNREAD_WINDOW);
                        return not_run(format!("Could not connect to \"{}\".", target.title));
                    }
                },
                None => None,
            };
            let mut desk = LiveDesk {
                scope,
                nowhere: NoWindow,
                desktop: NativeDesktop::new(),
            };
            let mut inbox = corrections.clone();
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
                &mut inbox,
                corrections,
                &SystemClock::default(),
                VERIFY_TIMEOUT,
            );
            let window = desk.window();
            self.note = ended.note;
            self.reply = ended.reply;
            if ended.asked {
                self.asked.keep(
                    window.as_ref().map_or(0, |window| window.hwnd),
                    task,
                    Instant::now(),
                );
            }
            (window, ended.result, ended.asked)
        }
    }
    /// Run Howl Jr job `context` toward `goal` in `target`, with its own model, so the
    /// tray's command thread stays free, within `limits`. Runs on the job's own thread.
    pub fn run_background(
        context: &JobContext,
        goal: &str,
        target: &TargetWindow,
        ask: &mut dyn FnMut(&str, &'static str) -> Option<Answer>,
        log: &dyn Fn(Entry),
        limits: JobLimits,
        changed: &dyn Fn(),
    ) -> JobEnd {
        let number = context.number;
        // The time limit counts from here, so a slow model start counts too.
        let clock = SystemClock::default();
        let stopped = || context.stopped() || clock.now() >= limits.time();
        let not_run = |message: String| {
            log(Entry::note(EndKind::DidNotFinish.words()).in_job(number));
            JobEnd {
                kind: EndKind::DidNotFinish,
                message,
            }
        };
        let saved_cloud =
            || SettingsFile::default_location().map_or(Ok(ModelSettings::Off), |file| file.load());
        let install = LocalInstall::default_root().map(LocalInstall::new);
        let choice = saved_choice(saved_cloud(), install.as_ref());
        // The settings are read again before each request, so switching the cloud model
        // off in the Models window stops a running job.
        let model_on = {
            let choice = choice.clone();
            move || choice.still_on(saved_cloud())
        };
        // The job's own local model slot: the command thread keeps its own, so neither
        // waits for the other.
        let slot = SharedModel::default();
        let mut cloud_model;
        let mut local_model;
        let mut unready;
        let model: &mut dyn Model = match choice {
            Choice::None(message) => return not_run(message),
            Choice::Cloud(settings) => match models::open(&settings, CredentialStore::default()) {
                Ok(Some(model)) => {
                    cloud_model = model;
                    &mut cloud_model
                }
                Ok(None) => return not_run(NEEDS_MODEL.into()),
                Err(failure) => return not_run(format!("{} {NOTHING_RUN}", failure.message())),
            },
            Choice::Local(spec) => {
                let Some(install) = install else {
                    return not_run(NOT_DOWNLOADED.into());
                };
                let wanted = LocalModel::new(LocalModelConfig::new(install, spec.clone()));
                match ready_local(&slot, wanted, &stopped, &|_| {}) {
                    Ok(local) => {
                        local_model = local;
                        &mut *local_model
                    }
                    Err(failed) => {
                        unready = failed;
                        &mut unready
                    }
                }
            }
        };
        let Some(mut desk) = LiveDesk::for_target(target) else {
            return not_run(format!("Could not connect to \"{}\".", target.title));
        };
        run_job(
            number,
            goal,
            model,
            &mut desk,
            JobPeople {
                ask,
                log,
                stopped: &|| context.stopped(),
                model_on: &model_on,
                limits,
                progress: context.progress(),
                changed,
            },
            &clock,
            VERIFY_TIMEOUT,
        )
    }

    /// A live window that draws its own canvas and has no UI Automation children: a
    /// blue square on white that a mouse drag moves. Run by the `windows-tasks` job.
    #[cfg(test)]
    mod canvas {
        use super::*;
        use crate::shell::NoPresenter;
        use howlpc::planner::fakes::{ScriptedModel, trace};
        use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering};
        use windows::{
            Win32::{
                Foundation::{COLORREF, LPARAM, LRESULT, RECT, WPARAM},
                Graphics::Gdi::{
                    BeginPaint, CreateFontW, CreateSolidBrush, DT_CENTER, DT_SINGLELINE,
                    DT_VCENTER, DeleteObject, DrawTextW, EndPaint, FW_BOLD, FillRect, HDC,
                    InvalidateRect, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor,
                    TRANSPARENT,
                },
                System::LibraryLoader::GetModuleHandleW,
                UI::Input::KeyboardAndMouse::{
                    KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_MENU, keybd_event,
                },
                UI::WindowsAndMessaging::{
                    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
                    GetCaretBlinkTime, GetMessageW, MSG, PostMessageW, PostQuitMessage,
                    RegisterClassW, SetCursorPos, SetForegroundWindow, SetTimer, TranslateMessage,
                    WM_CLOSE, WM_DESTROY, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT,
                    WM_PRINTCLIENT, WM_SETFOCUS, WM_TIMER, WNDCLASSW, WS_BORDER, WS_EX_TOPMOST,
                    WS_POPUP, WS_VISIBLE,
                },
            },
            core::w,
        };

        const SIDE: i32 = 60;
        static LEFT: AtomicI32 = AtomicI32::new(60);
        static TOP: AtomicI32 = AtomicI32::new(60);
        static GRAB: AtomicBool = AtomicBool::new(false);
        static LAST: AtomicIsize = AtomicIsize::new(0);
        /// The background turns light blue once the pointer rests on the window, as a
        /// hover tint does, when this is set.
        static TINT_ON_HOVER: AtomicBool = AtomicBool::new(false);
        static TINTED: AtomicBool = AtomicBool::new(false);
        /// Once tinted, the window also paints the word SEND where the pointer rests,
        /// as a hover that reveals a label does, when this is set.
        static REVEAL_ON_HOVER: AtomicBool = AtomicBool::new(false);
        const REVEALED: RECT = RECT {
            left: 220,
            top: 70,
            right: 380,
            bottom: 130,
        };
        /// Once tinted, the window also paints an outlined bin with no words where the
        /// pointer rests, as a row that reveals a delete icon on hover does, when this is
        /// set.
        static ICON_ON_HOVER: AtomicBool = AtomicBool::new(false);
        /// The window paints a caret just right of 300,100 that blinks at the system's
        /// caret blink rate once it has the keyboard focus, as a text field beside a point
        /// does, when this is set.
        static CARET: AtomicBool = AtomicBool::new(false);
        static CARET_SHOWN: AtomicBool = AtomicBool::new(false);
        /// A button painted with the word SEND, which UI Automation cannot see.
        const SEND: RECT = RECT {
            left: 420,
            top: 380,
            right: 600,
            bottom: 440,
        };

        fn xy(lparam: LPARAM) -> (i32, i32) {
            (
                (lparam.0 & 0xFFFF) as i16 as i32,
                ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            )
        }

        fn packed((x, y): (i32, i32)) -> isize {
            ((y as isize & 0xFFFF) << 16) | (x as isize & 0xFFFF)
        }

        fn paint(dc: HDC) {
            let (left, top) = (LEFT.load(Ordering::SeqCst), TOP.load(Ordering::SeqCst));
            let background = if TINTED.load(Ordering::SeqCst) {
                0x00FF_E0C0
            } else {
                0x00FF_FFFF
            };
            unsafe {
                let white = CreateSolidBrush(COLORREF(background));
                let blue = CreateSolidBrush(COLORREF(0x00FF_0000));
                let navy = CreateSolidBrush(COLORREF(0x0060_2000));
                let all = RECT {
                    left: 0,
                    top: 0,
                    right: 4000,
                    bottom: 4000,
                };
                FillRect(dc, &all, white);
                let square = RECT {
                    left,
                    top,
                    right: left + SIDE,
                    bottom: top + SIDE,
                };
                FillRect(dc, &square, blue);
                FillRect(dc, &SEND, navy);
                let font = CreateFontW(
                    40,
                    0,
                    0,
                    0,
                    FW_BOLD.0 as i32,
                    0,
                    0,
                    0,
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    0,
                    w!("Segoe UI"),
                );
                let previous = SelectObject(dc, font.into());
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, COLORREF(0x00FF_FFFF));
                let mut text: Vec<u16> = "SEND".encode_utf16().collect();
                let mut button = SEND;
                DrawTextW(
                    dc,
                    &mut text,
                    &mut button,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                if TINTED.load(Ordering::SeqCst) && REVEAL_ON_HOVER.load(Ordering::SeqCst) {
                    let mut revealed = REVEALED;
                    FillRect(dc, &revealed, navy);
                    DrawTextW(
                        dc,
                        &mut text,
                        &mut revealed,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                }
                if CARET.load(Ordering::SeqCst) && CARET_SHOWN.load(Ordering::SeqCst) {
                    let black = CreateSolidBrush(COLORREF(0));
                    let caret = RECT {
                        left: 310,
                        top: 90,
                        right: 312,
                        bottom: 110,
                    };
                    FillRect(dc, &caret, black);
                    let _ = DeleteObject(black.into());
                }
                if TINTED.load(Ordering::SeqCst) && ICON_ON_HOVER.load(Ordering::SeqCst) {
                    let grey = CreateSolidBrush(COLORREF(0x0040_4040));
                    for (left, top, right, bottom, brush) in [
                        (284, 84, 316, 89, grey),
                        (288, 92, 312, 124, grey),
                        (292, 96, 308, 120, white),
                    ] {
                        let part = RECT {
                            left,
                            top,
                            right,
                            bottom,
                        };
                        FillRect(dc, &part, brush);
                    }
                    let _ = DeleteObject(grey.into());
                }
                SelectObject(dc, previous);
                let _ = DeleteObject(font.into());
                let _ = DeleteObject(white.into());
                let _ = DeleteObject(blue.into());
                let _ = DeleteObject(navy.into());
            }
        }

        extern "system" fn procedure(
            window: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            match message {
                WM_PAINT => {
                    let mut painting = PAINTSTRUCT::default();
                    let dc = unsafe { BeginPaint(window, &mut painting) };
                    paint(dc);
                    let _ = unsafe { EndPaint(window, &painting) };
                    LRESULT(0)
                }
                WM_PRINTCLIENT => {
                    paint(HDC(wparam.0 as *mut _));
                    LRESULT(0)
                }
                WM_LBUTTONDOWN => {
                    let (x, y) = xy(lparam);
                    let (left, top) = (LEFT.load(Ordering::SeqCst), TOP.load(Ordering::SeqCst));
                    if (left..left + SIDE).contains(&x) && (top..top + SIDE).contains(&y) {
                        GRAB.store(true, Ordering::SeqCst);
                        LAST.store(packed((x, y)), Ordering::SeqCst);
                    }
                    LRESULT(0)
                }
                WM_MOUSEMOVE
                    if TINT_ON_HOVER.load(Ordering::SeqCst)
                        && !TINTED.swap(true, Ordering::SeqCst) =>
                {
                    let _ = unsafe { InvalidateRect(Some(window), None, false) };
                    LRESULT(0)
                }
                WM_MOUSEMOVE if GRAB.load(Ordering::SeqCst) => {
                    let (x, y) = xy(lparam);
                    let (last_x, last_y) = xy(LPARAM(LAST.swap(packed((x, y)), Ordering::SeqCst)));
                    LEFT.fetch_add(x - last_x, Ordering::SeqCst);
                    TOP.fetch_add(y - last_y, Ordering::SeqCst);
                    let _ = unsafe { InvalidateRect(Some(window), None, false) };
                    LRESULT(0)
                }
                WM_LBUTTONUP => {
                    GRAB.store(false, Ordering::SeqCst);
                    LRESULT(0)
                }
                WM_SETFOCUS if CARET.load(Ordering::SeqCst) => {
                    unsafe { SetTimer(Some(window), 1, GetCaretBlinkTime(), None) };
                    LRESULT(0)
                }
                WM_TIMER => {
                    CARET_SHOWN.fetch_xor(true, Ordering::SeqCst);
                    let _ = unsafe { InvalidateRect(Some(window), None, false) };
                    LRESULT(0)
                }
                WM_CLOSE => {
                    let _ = unsafe { DestroyWindow(window) };
                    LRESULT(0)
                }
                WM_DESTROY => {
                    unsafe { PostQuitMessage(0) };
                    LRESULT(0)
                }
                _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
            }
        }

        /// Open the fixture on a thread of its own, its square back at 60,60; returns its
        /// window.
        fn open() -> HWND {
            LEFT.store(60, Ordering::SeqCst);
            TOP.store(60, Ordering::SeqCst);
            GRAB.store(false, Ordering::SeqCst);
            TINTED.store(false, Ordering::SeqCst);
            CARET_SHOWN.store(false, Ordering::SeqCst);
            let (sender, receiver) = mpsc::channel();
            std::thread::spawn(move || unsafe {
                let instance = GetModuleHandleW(None).unwrap();
                let class = WNDCLASSW {
                    lpfnWndProc: Some(procedure),
                    hInstance: instance.into(),
                    lpszClassName: w!("HowlCanvasFixture"),
                    ..Default::default()
                };
                RegisterClassW(&class);
                let window = CreateWindowExW(
                    WS_EX_TOPMOST,
                    w!("HowlCanvasFixture"),
                    w!("Howl canvas fixture"),
                    WS_POPUP | WS_BORDER | WS_VISIBLE,
                    200,
                    200,
                    640,
                    480,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
                .unwrap();
                let _ = SetForegroundWindow(window);
                sender.send(window.0 as isize).unwrap();
                let mut message = MSG::default();
                while GetMessageW(&mut message, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            });
            let window = HWND(receiver.recv().unwrap() as *mut _);
            // Windows lets a process take the foreground only after input, so tap Alt.
            unsafe {
                keybd_event(VK_MENU.0 as u8, 0, KEYBD_EVENT_FLAGS(0), 0);
                keybd_event(VK_MENU.0 as u8, 0, KEYEVENTF_KEYUP, 0);
                let _ = SetForegroundWindow(window);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while unsafe { GetForegroundWindow() } != window && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(
                unsafe { GetForegroundWindow() },
                window,
                "the fixture is in front"
            );
            std::thread::sleep(Duration::from_millis(500));
            window
        }

        fn capture(window: HWND) -> Frame {
            let _physical = PhysicalPixels::new();
            vision::windows::capture(window).expect("the fixture can be captured")
        }

        fn rgb(frame: &Frame, x: u32, y: u32) -> [u8; 3] {
            let at = ((y * frame.width + x) * 4) as usize;
            [frame.bgra[at + 2], frame.bgra[at + 1], frame.bgra[at]]
        }

        #[test]
        #[ignore = "requires an interactive Windows desktop"]
        fn a_model_that_sees_drags_a_square_on_a_canvas_with_no_controls_and_the_pixels_show_it() {
            let window = open();
            let before = capture(window);
            assert_eq!(
                rgb(&before, 90, 90),
                [0, 0, 255],
                "the square starts at 60,60"
            );
            assert_eq!(rgb(&before, 390, 290), [255, 255, 255]);
            let scale = f64::from(before.width.max(before.height)).max(1280.0) / 1280.0;
            let shown = |x: u32| (f64::from(x) / scale) as u32;
            let drag = format!(
                r#"{{"act":1,"step":1,"do":"drag","at":[{},{}],"to":[{},{}],"what":"blue square"}}"#,
                shown(90),
                shown(90),
                shown(390),
                shown(290)
            );
            let mut model = ScriptedModel::new(&trace())
                .lines(&[
                    r#"{"step":1,"goal":"The square is near the middle"}"#,
                    &drag,
                ])
                .lines(&[r#"{"done":"Moved the square."}"#])
                .seeing();
            let scope = WindowScope::attach(window, "Howl canvas fixture".into())
                .expect("attach to the fixture");
            let mut desk = LiveDesk {
                scope: Some(scope),
                nowhere: NoWindow,
                desktop: NativeDesktop::new(),
            };
            let logged = RefCell::new(Vec::new());
            let mut ask = |_: &Question| Some(Answer::Approved);
            let ended = run(
                &mut task("move the blue square to the middle"),
                &mut model,
                &mut desk,
                People {
                    presenter: &mut NoPresenter,
                    ask: &mut ask,
                    log: &|entry: Entry| logged.borrow_mut().push(entry.line()),
                    stopped: &|| false,
                    model_on: &|| true,
                },
                &mut (),
                &CorrectionLine::default(),
                &SystemClock::default(),
                VERIFY_TIMEOUT,
            );
            let after = capture(window);
            unsafe {
                let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            let lines = logged.into_inner();
            println!("{}: {lines:#?}", ended.result.message);
            let image = model.prompts[0]
                .image
                .as_ref()
                .expect("a window with no controls is shown to the model");
            assert!(image.width <= 1280 && image.height <= 1280);
            assert_eq!(
                ended.result.outcome,
                StepOutcome::Completed(Verification::Verified),
                "{}: {}",
                ended.result.message,
                model
                    .prompts
                    .last()
                    .map_or("", |prompt| prompt.user.as_str())
            );
            assert_eq!(rgb(&after, 390, 290), [0, 0, 255], "the square was dragged");
            assert_eq!(
                rgb(&after, 70, 70),
                [255, 255, 255],
                "and left where it was"
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("screenshot sent to the model"))
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("action: drag at") && line.contains("result: done"))
            );
        }

        /// The pixel of a picture of `frame` as the model is sent it.
        fn shown(frame: &Frame, x: u32) -> u32 {
            let scale = f64::from(frame.width.max(frame.height)).max(1280.0) / 1280.0;
            (f64::from(x) / scale) as u32
        }

        #[test]
        #[ignore = "requires an interactive Windows desktop"]
        fn a_click_on_painted_text_asks_by_what_windows_ocr_reads_there() {
            let window = open();
            let before = capture(window);
            let (x, y) = ((SEND.left + SEND.right) / 2, (SEND.top + SEND.bottom) / 2);
            let click = format!(
                r#"{{"act":1,"step":1,"do":"click","at":[{},{}],"what":"blue button"}}"#,
                shown(&before, x as u32),
                shown(&before, y as u32)
            );
            let mut model = ScriptedModel::new(&trace())
                .lines(&[r#"{"step":1,"goal":"The button is pressed"}"#, &click])
                .seeing();
            let mut desk = LiveDesk {
                scope: Some(WindowScope::attach(window, "Howl canvas fixture".into()).unwrap()),
                nowhere: NoWindow,
                desktop: NativeDesktop::new(),
            };
            let asked = RefCell::new(Vec::new());
            let mut ask = |question: &Question| {
                asked.borrow_mut().push(question.reason);
                Some(Answer::Declined)
            };
            let ended = run(
                &mut task("press the blue button"),
                &mut model,
                &mut desk,
                People {
                    presenter: &mut NoPresenter,
                    ask: &mut ask,
                    log: &|_| {},
                    stopped: &|| false,
                    model_on: &|| true,
                },
                &mut (),
                &CorrectionLine::default(),
                &SystemClock::default(),
                VERIFY_TIMEOUT,
            );
            unsafe {
                let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            let ocr = howlpc::ocr::read_gray(8, 8, vec![255; 64]).is_ok();
            println!("OCR available: {ocr}; {}", ended.result.message);
            let expected = if ocr { Impact::Send } else { Impact::Unknown };
            assert_eq!(asked.into_inner(), [expected.reason()]);
            assert!(ended.result.message.starts_with("Stopped: you declined"));
        }

        #[test]
        #[ignore = "requires an interactive Windows desktop"]
        fn a_click_is_not_sent_when_the_pointer_reveals_a_label_there() {
            TINT_ON_HOVER.store(true, Ordering::SeqCst);
            REVEAL_ON_HOVER.store(true, Ordering::SeqCst);
            let window = open();
            unsafe {
                let _ = SetCursorPos(0, 0);
            }
            std::thread::sleep(Duration::from_millis(200));
            TINTED.store(false, Ordering::SeqCst);
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
            std::thread::sleep(Duration::from_millis(200));
            let frame = capture(window);
            let size = (frame.width, frame.height);
            let mut desk = LiveDesk {
                scope: Some(WindowScope::attach(window, "Howl canvas fixture".into()).unwrap()),
                nowhere: NoWindow,
                desktop: NativeDesktop::new(),
            };
            let at = Point { x: 300, y: 100 };
            let spot = desk.spot(at, size).expect("the point is on the fixture");
            let clicked = desk
                .point(at, Pointer::Click, size, &[spot], &frame, &|| false)
                .map(|effect| effect.is_some());
            let revealed = TINTED.load(Ordering::SeqCst);
            TINT_ON_HOVER.store(false, Ordering::SeqCst);
            REVEAL_ON_HOVER.store(false, Ordering::SeqCst);
            unsafe {
                let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            assert!(revealed, "the pointer reached the point");
            assert_eq!(
                clicked,
                Err("what is at the point changed when the pointer reached it".into())
            );
        }

        #[test]
        #[ignore = "requires an interactive Windows desktop"]
        fn a_click_is_not_sent_when_the_pointer_reveals_an_icon_with_no_words_there() {
            TINT_ON_HOVER.store(true, Ordering::SeqCst);
            ICON_ON_HOVER.store(true, Ordering::SeqCst);
            let window = open();
            unsafe {
                let _ = SetCursorPos(0, 0);
            }
            std::thread::sleep(Duration::from_millis(200));
            TINTED.store(false, Ordering::SeqCst);
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
            std::thread::sleep(Duration::from_millis(200));
            let frame = capture(window);
            let size = (frame.width, frame.height);
            let mut desk = LiveDesk {
                scope: Some(WindowScope::attach(window, "Howl canvas fixture".into()).unwrap()),
                nowhere: NoWindow,
                desktop: NativeDesktop::new(),
            };
            let at = Point { x: 300, y: 100 };
            let spot = desk.spot(at, size).expect("the point is on the fixture");
            let clicked = desk
                .point(at, Pointer::Click, size, &[spot], &frame, &|| false)
                .map(|effect| effect.is_some());
            let revealed = TINTED.load(Ordering::SeqCst);
            let shown = capture(window);
            TINT_ON_HOVER.store(false, Ordering::SeqCst);
            ICON_ON_HOVER.store(false, Ordering::SeqCst);
            unsafe {
                let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            println!(
                "OCR before: {:?}, after: {:?}",
                ocr_near(&frame, (at.x, at.y)),
                ocr_near(&shown, (at.x, at.y))
            );
            assert!(revealed, "the pointer reached the point");
            assert_eq!(
                rgb(&shown, 289, 100),
                [0x40, 0x40, 0x40],
                "the bin is shown"
            );
            assert_eq!(
                clicked,
                Err("what is at the point changed when the pointer reached it".into())
            );
        }

        #[test]
        #[ignore = "requires an interactive Windows desktop"]
        fn a_blinking_caret_beside_the_point_does_not_hold_a_click() {
            CARET.store(true, Ordering::SeqCst);
            let window = open();
            unsafe {
                let _ = SetCursorPos(0, 0);
            }
            let first = capture(window);
            let blinked = (0..14).any(|_| {
                std::thread::sleep(Duration::from_millis(100));
                rgb(&capture(window), 311, 100) != rgb(&first, 311, 100)
            });
            let mut clicked = Vec::new();
            for _ in 0..3 {
                let frame = capture(window);
                let size = (frame.width, frame.height);
                let mut desk = LiveDesk {
                    scope: Some(WindowScope::attach(window, "Howl canvas fixture".into()).unwrap()),
                    nowhere: NoWindow,
                    desktop: NativeDesktop::new(),
                };
                let at = Point { x: 300, y: 100 };
                let spot = desk.spot(at, size).expect("the point is on the fixture");
                clicked.push(
                    desk.point(at, Pointer::Click, size, &[spot], &frame, &|| false)
                        .map(|effect| effect.is_some()),
                );
                std::thread::sleep(Duration::from_millis(270));
            }
            CARET.store(false, Ordering::SeqCst);
            unsafe {
                let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            println!("caret blinked: {blinked}; clicks: {clicked:?}");
            assert!(blinked, "the caret blinks beside the point");
            assert!(
                clicked.iter().all(Result::is_ok),
                "a blinking caret holds no click: {clicked:?}"
            );
        }

        #[test]
        #[ignore = "requires an interactive Windows desktop"]
        fn a_hover_tint_confirms_a_hover_but_not_a_click() {
            TINT_ON_HOVER.store(true, Ordering::SeqCst);
            let window = open();
            unsafe {
                let _ = SetCursorPos(0, 0);
            }
            std::thread::sleep(Duration::from_millis(200));
            TINTED.store(false, Ordering::SeqCst);
            let frame = capture(window);
            let size = (frame.width, frame.height);
            let mut desk = LiveDesk {
                scope: Some(WindowScope::attach(window, "Howl canvas fixture".into()).unwrap()),
                nowhere: NoWindow,
                desktop: NativeDesktop::new(),
            };
            let at = Point { x: 300, y: 100 };
            let spot = desk.spot(at, size).expect("the point is on the fixture");
            let clicked = desk
                .point(at, Pointer::Click, size, &[spot], &frame, &|| false)
                .map(|effect| effect.is_some());
            let tinted = TINTED.load(Ordering::SeqCst);

            unsafe {
                let _ = SetCursorPos(0, 0);
            }
            std::thread::sleep(Duration::from_millis(200));
            TINTED.store(false, Ordering::SeqCst);
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
            std::thread::sleep(Duration::from_millis(200));
            let frame = capture(window);
            let spot = desk.spot(at, size).expect("the point is on the fixture");
            let hovered = desk
                .point(at, Pointer::Hover, size, &[spot], &frame, &|| false)
                .map(|effect| effect.is_some());
            TINT_ON_HOVER.store(false, Ordering::SeqCst);
            unsafe {
                let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            assert_eq!(clicked, Ok(false), "only the tint changed");
            assert!(tinted, "the pointer rested on the fixture");
            assert_eq!(hovered, Ok(true), "a hover's own tint confirms the hover");
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::shell::NoPresenter;
        use howlpc::planner::fakes::{ScriptedModel, trace};
        use std::{process::Command, thread};
        use windows::Win32::UI::WindowsAndMessaging::{SW_MINIMIZE, ShowWindow};

        /// Minimize every window, as Show desktop does, and wait until no app window is
        /// left for Howl to target. A dialog Minimize all skips, such as a System
        /// Properties box a runner left open, is minimized on its own.
        fn show_desktop() {
            Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "(New-Object -ComObject Shell.Application).MinimizeAll()",
                ])
                .status()
                .expect("run Show desktop");
            let deadline = Instant::now() + Duration::from_secs(10);
            while let Some(window) = live::find_target_window(std::process::id()) {
                assert!(
                    Instant::now() < deadline,
                    "an app window is still in front: {window:?}"
                );
                unsafe {
                    let _ = ShowWindow(HWND(window.hwnd as *mut _), SW_MINIMIZE);
                }
                thread::sleep(Duration::from_millis(100));
            }
        }

        #[test]
        #[ignore = "requires an interactive Windows desktop"]
        fn open_notepad_with_the_desktop_in_front_opens_it_and_ends_in_its_window() {
            show_desktop();
            let mut model = [
                [
                    r#"{"step":1,"goal":"Notepad is open"}"#,
                    r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
                ]
                .as_slice(),
                &[r#"{"done":"Opened Notepad."}"#],
            ]
            .iter()
            .fold(ScriptedModel::new(&trace()), |model, lines| {
                model.lines(lines)
            });
            let mut desk = LiveDesk {
                scope: None,
                nowhere: NoWindow,
                desktop: NativeDesktop::new(),
            };
            let ended = run(
                &mut task("open notepad"),
                &mut model,
                &mut desk,
                People {
                    presenter: &mut NoPresenter,
                    ask: &mut |_| Some(Answer::Approved),
                    log: &|_| {},
                    stopped: &|| false,
                    model_on: &|| true,
                },
                &mut (),
                &CorrectionLine::default(),
                &SystemClock::default(),
                VERIFY_TIMEOUT,
            );
            let window = desk.window();
            if let Some(window) = &window {
                let mut pid = 0;
                unsafe { GetWindowThreadProcessId(HWND(window.hwnd as *mut _), Some(&mut pid)) };
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/F"])
                    .status();
            }
            assert!(
                model.prompts[0]
                    .user
                    .contains("Window: No app window is in front."),
                "{}",
                model.prompts[0].user
            );
            assert_eq!(ended.result.message, "Done: Opened Notepad.");
            let window = window.expect("the task ended in a window");
            assert!(window.title.contains("Notepad"), "{window:?}");
        }

        #[test]
        #[ignore = "requires Windows with no model switched on, as on CI"]
        fn with_no_app_window_and_no_model_a_command_says_what_to_open_and_runs_nothing() {
            let run = |text| {
                Tasks::default().run(
                    None,
                    text,
                    false,
                    None,
                    false,
                    &mut NoPresenter,
                    &mut |_| None,
                    &|_| {},
                    &|| false,
                    &|_| {},
                    &CorrectionLine::default(),
                )
            };
            let (window, result, asked) = run("click Save");
            assert_eq!(window, None);
            assert!(!asked);
            assert!(!result.executed_any);
            // A runner with 8 GB or more has the local model on by default, not downloaded.
            assert!(
                [NO_WINDOW, NOT_DOWNLOADED].contains(&result.message.as_str()),
                "{}",
                result.message
            );

            let (window, result, asked) = run("where is Word Wrap in Notepad");
            assert_eq!((window, asked, result.executed_any), (None, false, false));
            assert!(
                result.message.starts_with("No app window is in front"),
                "{}",
                result.message
            );
        }

        #[test]
        fn a_guide_question_with_no_window_is_spoken() {
            let mut tasks = Tasks::default();
            let (window, result, asked) = tasks.run(
                None,
                "where is Word Wrap in Notepad",
                false,
                None,
                false,
                &mut NoPresenter,
                &mut |_| None,
                &|_| {},
                &|| false,
                &|_| {},
                &CorrectionLine::default(),
            );
            assert_eq!((window, asked), (None, false));
            assert_eq!(result.outcome, StepOutcome::Unmatched);
            assert_eq!(
                tasks.take_reply(),
                Some(reply_speech::NO_WINDOW_GUIDE),
                "the no-window failure is delivered to the speaker, not lost"
            );
        }
    }
}
