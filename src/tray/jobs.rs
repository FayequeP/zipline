//! Howl Jr: one goal worked on in the background while Howl keeps answering foreground
//! commands. A job runs the planner on its own thread with its own task, and every
//! action it takes goes through [`Background`], the one place that decides what a job
//! may touch: it forces the UI Automation route that needs no pointer, keyboard focus
//! or clipboard, and refuses app launches and key presses. A step that needs the
//! screen pauses the job instead. Questions, the cloud-model check and the activity
//! log's masking are the planner's own, so a job asks what a foreground task asks.

use crate::{
    activity_log::{Answer, Entry, Typed},
    correction::CorrectionLine,
    planner::{self, Desk, People, PointEffect, PressRefused, Question, Spot, Unopened},
    shell::{self, Presenter, Preview},
};
use howlpc::{
    actions::{
        contract::{Action as UiAction, ActionError, Receipt, Route},
        desktop::Chord,
        gesture::GestureExecutor,
        open::Opening,
    },
    core::contract::{Proceed, Report, Scope, StepOutcome},
    planner::{Clock, Model, Point, Pointer},
    skills::task::WindowView,
    uia::contract::{Bounds, Element, ElementRef, Snapshot, UiEvent, UiEvents, UiReader},
    vision::Frame,
};
use std::{
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

/// How much of a goal a question or a refusal quotes.
const GOAL_LIMIT: usize = 60;
/// Why a job's desk refuses a step that needs the user's screen.
const NEEDS_SCREEN: &str =
    "a background job does not use the pointer, keyboard, focus or clipboard";

/// The words that hand a goal to Howl Jr, in the order they are tried.
const BACKGROUND_WORDS: &[&str] = &[
    "run in the background",
    "run in background",
    "in the background",
    "in background",
];

/// The goal of an instruction that asks for a background job, such as "in the
/// background, fill in the form" or "fill in the form, in the background"; `None` for
/// any other instruction. At the end, the words must be set off by a comma, a dash or
/// brackets, so a control such as "the background" in an ordinary command never
/// starts a job.
pub fn background_goal(text: &str) -> Option<&str> {
    let text = text.trim();
    let goal = prefix_goal(text).or_else(|| suffix_goal(text))?;
    goal.chars().any(char::is_alphanumeric).then_some(goal)
}

fn prefix_goal(text: &str) -> Option<&str> {
    BACKGROUND_WORDS.iter().find_map(|words| {
        let head = text.get(..words.len())?;
        if !head.eq_ignore_ascii_case(words) {
            return None;
        }
        let rest = &text[words.len()..];
        // "in the backgrounds folder" is not "in the background".
        if rest.chars().next().is_some_and(char::is_alphanumeric) {
            return None;
        }
        Some(
            rest.trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, ',' | ':' | ';' | '-' | '–' | '—')
            })
            .trim_end(),
        )
    })
}

fn suffix_goal(text: &str) -> Option<&str> {
    let text = text
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '.' | '!'))
        .trim_end();
    let (text, bracketed) = match text.strip_suffix(')') {
        Some(inner) => (inner, true),
        None => (text, false),
    };
    BACKGROUND_WORDS.iter().find_map(|words| {
        let start = text.len().checked_sub(words.len())?;
        let tail = text.get(start..)?;
        if !tail.eq_ignore_ascii_case(words) {
            return None;
        }
        let before = text[..start].trim_end();
        let goal = if bracketed {
            before.strip_suffix('(')?
        } else {
            // A hyphen counts only with a space before it, as in "fill in the form -
            // in the background", so a hyphenated word never splits.
            [",", "—", "–", " -"]
                .iter()
                .find_map(|mark| before.strip_suffix(mark))?
        };
        Some(goal.trim_end())
    })
}

/// A desk a background job acts through. Every control action runs with
/// [`Route::BackgroundOnly`], whatever route the caller asked for, so an action with no
/// UI Automation pattern or window message fails as [`ActionError::NeedsForeground`]
/// instead of moving the pointer, the keyboard focus or the clipboard. Opening or
/// switching windows, pressing keys, pointing and copying always need the screen, and
/// so do clicks, drags and menus, which have no gesture executor here. Reading the
/// window, its screenshot included, is unchanged.
pub struct Background<'a> {
    desk: &'a mut dyn Desk,
}

impl<'a> Background<'a> {
    pub fn new(desk: &'a mut dyn Desk) -> Self {
        Self { desk }
    }
}

impl UiReader for Background<'_> {
    fn snapshot(&mut self) -> Snapshot {
        self.desk.scope().snapshot()
    }

    fn bounds(&mut self, element: ElementRef) -> Option<Bounds> {
        self.desk.scope().bounds(element)
    }

    fn value(&mut self, element: ElementRef) -> Option<String> {
        self.desk.scope().value(element)
    }

    fn is_save_file_name(&mut self, element: ElementRef) -> bool {
        self.desk.scope().is_save_file_name(element)
    }

    fn focus_is_password(&mut self) -> Option<bool> {
        self.desk.scope().focus_is_password()
    }

    fn identity(&mut self, element: ElementRef) -> Option<Vec<i32>> {
        self.desk.scope().identity(element)
    }
}

impl UiEvents for Background<'_> {
    fn discard_pending(&mut self) {
        self.desk.scope().discard_pending();
    }

    fn next_event(&mut self, timeout: Duration) -> Option<UiEvent> {
        self.desk.scope().next_event(timeout)
    }
}

impl Scope for Background<'_> {
    fn execute(&mut self, action: &UiAction, _route: Route) -> Result<Receipt, ActionError> {
        self.desk.scope().execute(action, Route::BackgroundOnly)
    }

    fn is_simulated(&self) -> bool {
        false
    }

    fn title(&mut self) -> Option<String> {
        self.desk.scope().title()
    }

    fn before_action(&mut self, action: &UiAction, target: &Element) {
        self.desk.scope().before_action(action, target);
    }

    fn effect_seen(&mut self) -> bool {
        self.desk.scope().effect_seen()
    }

    fn window_id(&mut self) -> Option<u64> {
        self.desk.scope().window_id()
    }

    fn follow_dialog(&mut self) -> Option<String> {
        self.desk.scope().follow_dialog()
    }

    fn opens_menu(&mut self, element: &Element) -> bool {
        self.desk.scope().opens_menu(element)
    }

    fn gestures(&mut self) -> Option<&mut dyn GestureExecutor> {
        None
    }
}

impl Desk for Background<'_> {
    fn scope(&mut self) -> &mut dyn Scope {
        self
    }

    // The planner refuses every step that needs the screen before it reaches these
    // (see `takes_screen`); they refuse again, so nothing gets past by another route.
    fn opening(&mut self, _app: &str) -> Result<Opening, String> {
        Err(NEEDS_SCREEN.into())
    }

    fn open(
        &mut self,
        _app: &str,
        _opening: &Opening,
    ) -> Result<(bool, Option<WindowView>), Unopened> {
        Err(Unopened::Refused(NEEDS_SCREEN.into()))
    }

    fn switch(&mut self, _window: &str) -> Result<(bool, String), String> {
        Err(NEEDS_SCREEN.into())
    }

    fn press(&mut self, _chord: &Chord) -> Result<bool, PressRefused> {
        Err(PressRefused::Other(NEEDS_SCREEN.into()))
    }

    fn point(
        &mut self,
        _at: Point,
        _pointer: Pointer,
        _size: (u32, u32),
        _spots: &[Spot],
        _chosen: &Frame,
        _stop: &dyn Fn() -> bool,
    ) -> Result<Option<PointEffect>, String> {
        Err(NEEDS_SCREEN.into())
    }

    fn copy_picture(&mut self, _picture: &Frame) -> Result<(), String> {
        Err(NEEDS_SCREEN.into())
    }

    fn protected(&self, program: &str) -> bool {
        self.desk.protected(program)
    }

    fn windows(&mut self) -> Vec<String> {
        self.desk.windows()
    }

    fn window_in_front(&self) -> bool {
        self.desk.window_in_front()
    }

    fn scope_window(&mut self) -> Option<(WindowView, usize)> {
        self.desk.scope_window()
    }

    fn capture(&mut self) -> Result<Frame, String> {
        self.desk.capture()
    }

    fn spot(&mut self, at: Point, size: (u32, u32)) -> Result<Spot, String> {
        self.desk.spot(at, size)
    }

    fn text_at(&mut self, at: Point) -> Option<String> {
        self.desk.text_at(at)
    }

    fn identity(&mut self, element: ElementRef) -> Option<Vec<i32>> {
        self.desk.identity(element)
    }

    fn is_password(&mut self, element: ElementRef) -> Option<bool> {
        self.desk.is_password(element)
    }

    fn focused_is_password(&mut self) -> Option<bool> {
        self.desk.focused_is_password()
    }

    fn takes_screen(&self) -> bool {
        false
    }
}

/// A job's question, naming its goal so the user knows which job asks.
pub fn job_question(goal: &str, question: &Question) -> String {
    format!(
        "Howl Jr job \"{}\" asks:\r\n\r\n{}",
        shell::brief(goal, GOAL_LIMIT),
        question.text()
    )
}

/// Runs a job's actions without an outline: the user is working in another window,
/// so nothing is drawn over it and nothing waits for the user's hands. Each step goes
/// to the activity log, labelled with the job.
struct JobPresenter<'a> {
    log: &'a dyn Fn(Entry),
    stopped: &'a dyn Fn() -> bool,
}

impl Presenter for JobPresenter<'_> {
    fn about_to_act(&mut self, _preview: &Preview) -> Proceed {
        if (self.stopped)() {
            Proceed::Stop
        } else {
            Proceed::Act
        }
    }

    // The same shared masking as the tray's own presenter: a step never names text an
    // earlier step typed.
    fn step_done(&mut self, clause: &str, report: &Report, typed: &Typed) {
        (self.log)(Entry::step_after(clause, report, typed));
    }

    fn step_done_naming(&mut self, clause: &str, report: &Report, control: &str) {
        (self.log)(Entry {
            instruction: clause.to_owned(),
            control: control.to_owned(),
            ..Entry::step(clause, report)
        });
    }

    fn stopped(&self) -> bool {
        (self.stopped)()
    }

    fn paused(&self) -> bool {
        false
    }
}

/// How a job ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndKind {
    Finished,
    /// Paused before a step that needs the pointer, keyboard, focus or clipboard.
    NeedsScreen,
    StoppedByYou,
    /// Stopped on its own, such as after a declined question.
    Stopped,
    DidNotFinish,
}

impl EndKind {
    /// The words a notification's title and the activity log use for this end.
    pub fn words(self) -> &'static str {
        match self {
            EndKind::Finished => "finished",
            EndKind::NeedsScreen => "paused, needs your screen",
            EndKind::StoppedByYou => "stopped by you",
            EndKind::Stopped => "stopped",
            EndKind::DidNotFinish => "did not finish",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobEnd {
    pub kind: EndKind,
    /// What the notification says, in full. It may quote the goal and text the user
    /// asked for, so it is never written to the activity log.
    pub message: String,
}

impl JobEnd {
    /// The notification's title and text for job `number`.
    pub fn notice(&self, number: u64) -> (String, String) {
        (
            format!("Howl Jr job {number} {}", self.kind.words()),
            self.message.clone(),
        )
    }
}

/// The user's side of a job.
pub struct JobPeople<'a> {
    /// Ask a yes/no question, already worded with the job's goal, with its fixed
    /// reason.
    pub ask: &'a mut dyn FnMut(&str, &'static str) -> Option<Answer>,
    /// Writes an activity-log entry; the job labels each one first.
    pub log: &'a dyn Fn(Entry),
    pub stopped: &'a dyn Fn() -> bool,
    pub model_on: &'a dyn Fn() -> bool,
}

/// Work on `goal` as Howl Jr job `number` until it is done, pauses or stops. Every
/// action goes through [`Background`].
pub fn run_job(
    number: u64,
    goal: &str,
    model: &mut dyn Model,
    desk: &mut dyn Desk,
    people: JobPeople<'_>,
    clock: &dyn Clock,
    timeout: Duration,
) -> JobEnd {
    let JobPeople {
        ask,
        log,
        stopped,
        model_on,
    } = people;
    let log = |entry: Entry| log(entry.in_job(number));
    log(Entry::note("started"));
    let mut presenter = JobPresenter { log: &log, stopped };
    let mut ask = |question: &Question| ask(&job_question(goal, question), question.reason);
    // Corrections the user types or says go to the foreground command, never to a job.
    let corrections = CorrectionLine::default();
    let ended = planner::run(
        &mut planner::task(goal),
        model,
        &mut Background::new(desk),
        People {
            presenter: &mut presenter,
            ask: &mut ask,
            log: &log,
            stopped,
            model_on,
        },
        &mut corrections.clone(),
        &corrections,
        clock,
        timeout,
    );
    let kind = if ended.needs_screen {
        EndKind::NeedsScreen
    } else if stopped() {
        EndKind::StoppedByYou
    } else {
        match ended.result.outcome {
            StepOutcome::Completed(_) => EndKind::Finished,
            StepOutcome::Stopped => EndKind::Stopped,
            _ => EndKind::DidNotFinish,
        }
    };
    let message = if ended.asked {
        format!(
            "{} Howl Jr cannot take an answer yet: start the job again with the answer in its goal.",
            planner::question_only(&ended.result.message)
        )
    } else {
        ended.result.message
    };
    if let Some(note) = &ended.note {
        log(Entry::note(note));
    }
    log(Entry::note(kind.words()));
    JobEnd { kind, message }
}

/// What a job's body can see: its number, and whether the user stopped it.
pub struct JobContext {
    pub number: u64,
    stop: Arc<AtomicBool>,
}

impl JobContext {
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// The job's stop, for a question box that must close when the job stops.
    pub fn stop(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }
}

struct Slot {
    number: u64,
    goal: String,
    paused: bool,
    stop: Arc<AtomicBool>,
}

#[derive(Default)]
struct Shared {
    last: u64,
    slot: Option<Slot>,
}

/// The background job, one at a time. A job holds its place while it runs, and while
/// it is paused needing the user's screen, until the user stops it.
#[derive(Clone, Default)]
pub struct Jobs {
    shared: Arc<Mutex<Shared>>,
}

impl Jobs {
    /// Start `body` for `goal` on a thread of its own and return the job's number;
    /// `done` hears how it ended. Refused with a message while another job runs or is
    /// paused, and that job is left as it is. `log` takes the line for a job that was
    /// stopped just as it paused, so the log says how it ended.
    pub fn start(
        &self,
        goal: &str,
        body: impl FnOnce(&JobContext) -> JobEnd + Send + 'static,
        log: impl Fn(Entry) + Send + 'static,
        done: impl FnOnce(u64, JobEnd) + Send + 'static,
    ) -> Result<u64, String> {
        let mut shared = self.lock();
        if let Some(slot) = &shared.slot {
            return Err(busy_message(slot));
        }
        shared.last += 1;
        let number = shared.last;
        let stop = Arc::new(AtomicBool::new(false));
        shared.slot = Some(Slot {
            number,
            goal: goal.to_owned(),
            paused: false,
            stop: stop.clone(),
        });
        drop(shared);
        let jobs = self.clone();
        let context = JobContext { number, stop };
        let started = thread::Builder::new()
            .name("howl-jr-job".into())
            .spawn(move || {
                let end = body(&context);
                let end = jobs.finish(number, end, &log);
                done(number, end);
            });
        match started {
            Ok(_) => Ok(number),
            Err(_) => {
                self.lock().slot = None;
                Err("Howl could not start the background job. Nothing was run.".into())
            }
        }
    }

    /// Stop the job, from wherever the stop arrives. A running job ends at its next step
    /// and reports its end; a paused job ends at [`Jobs::release_stopped`].
    pub fn stop_all(&self) {
        if let Some(slot) = &self.lock().slot {
            slot.stop.store(true, Ordering::SeqCst);
        }
    }

    /// End a paused job that was stopped: log it and return its number and end so the
    /// caller can tell the user. A running job reports its own end.
    pub fn release_stopped(&self, log: &dyn Fn(Entry)) -> Option<(u64, JobEnd)> {
        let number = {
            let mut shared = self.lock();
            let slot = shared.slot.as_ref()?;
            if !(slot.paused && slot.stop.load(Ordering::SeqCst)) {
                return None;
            }
            shared.slot.take()?.number
        };
        Some((number, stopped_at_pause(number, log)))
    }

    /// Whether a job runs or is paused.
    pub fn busy(&self) -> bool {
        self.lock().slot.is_some()
    }

    /// Free the slot, or keep it for a job that paused, and return the end to report.
    /// A job stopped as it paused has ended, so it reports a stop, never a pause.
    fn finish(&self, number: u64, end: JobEnd, log: &dyn Fn(Entry)) -> JobEnd {
        let mut shared = self.lock();
        let Some(slot) = shared.slot.as_mut().filter(|slot| slot.number == number) else {
            return end;
        };
        let stopped = slot.stop.load(Ordering::SeqCst);
        if end.kind == EndKind::NeedsScreen && !stopped {
            slot.paused = true;
            return end;
        }
        shared.slot = None;
        drop(shared);
        if end.kind == EndKind::NeedsScreen {
            stopped_at_pause(number, log)
        } else {
            end
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The end of job `number`, stopped by the user while it paused for the screen, logged.
fn stopped_at_pause(number: u64, log: &dyn Fn(Entry)) -> JobEnd {
    let kind = EndKind::StoppedByYou;
    log(Entry::note(kind.words()).in_job(number));
    JobEnd {
        kind,
        message: "Stopped by you. The step that needed your screen was not run.".into(),
    }
}

/// Said when a job is asked for in preview: preview waits for Go before each step, and a
/// job never waits, so nothing starts.
pub const NOT_IN_PREVIEW: &str = "Howl Jr jobs run on their own, so they cannot run in preview. Nothing was started. Turn off Preview first, or ask without \"show me\", to start one.";

/// What the user sees once job `number` has started.
pub fn started_message(number: u64, goal: &str) -> String {
    format!(
        "Started Howl Jr job {number} in the background: \"{}\". You can keep working; Howl tells you when it ends.",
        shell::brief(goal, GOAL_LIMIT)
    )
}

fn busy_message(slot: &Slot) -> String {
    let goal = shell::brief(&slot.goal, GOAL_LIMIT);
    if slot.paused {
        format!(
            "Howl Jr job \"{goal}\" is paused because it needs your screen. One background job runs at a time: choose \"Stop current command\" in the tray menu to end it, then start the new one."
        )
    } else {
        format!(
            "Howl Jr is already working on \"{goal}\". One background job runs at a time: wait for it to finish, or choose \"Stop current command\" in the tray menu to end it."
        )
    }
}

#[cfg(test)]
mod tests;
