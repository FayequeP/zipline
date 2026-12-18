//! Howl Jr: one goal worked on in the background while Howl keeps answering foreground
//! commands. A job runs the planner on its own thread with its own task, and every
//! action it takes goes through [`Background`], the one place that decides what a job
//! may touch: it forces the UI Automation route that needs no pointer, keyboard focus
//! or clipboard, and refuses app launches and key presses. A step that needs the
//! screen pauses the job instead. Questions, the cloud-model check and the activity
//! log's masking are the planner's own, so a job asks what a foreground task asks.
//!
//! The user stays in charge: [`Jobs::list`] shows each job in the tray, [`Jobs::stop`]
//! ends one job, the existing Stop ends every job with the foreground command, and a
//! job ends on its own once it reaches its [`JobLimits`].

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
    planner::{Clock, Limits, Model, Point, Pointer},
    skills::task::WindowView,
    uia::contract::{Bounds, Element, ElementRef, Snapshot, UiEvent, UiEvents, UiReader},
    vision::Frame,
};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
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
    /// Whether the job may not go on: the user stopped it or its time is up.
    stopped: &'a dyn Fn() -> bool,
    /// Whether the job may take no further step: [`JobPresenter::stopped`], or its
    /// step limit is reached.
    no_more_steps: &'a dyn Fn() -> bool,
    progress: &'a Progress,
    changed: &'a dyn Fn(),
}

impl JobPresenter<'_> {
    /// Count a step that was done; one that failed, was refused or stopped ran nothing
    /// the user would count.
    fn stepped(&self, report: &Report) {
        if matches!(report.outcome, StepOutcome::Completed(_)) {
            self.progress.step();
        }
        (self.changed)();
    }
}

impl Presenter for JobPresenter<'_> {
    // Checked right before each action, after the model's reply, any question and any
    // verification, so nothing that arrives after a stop or a limit runs a step.
    fn about_to_act(&mut self, _preview: &Preview) -> Proceed {
        if (self.no_more_steps)() {
            Proceed::Stop
        } else {
            Proceed::Act
        }
    }

    // The same shared masking as the tray's own presenter: a step never names text an
    // earlier step typed.
    fn step_done(&mut self, clause: &str, report: &Report, typed: &Typed) {
        (self.log)(Entry::step_after(clause, report, typed));
        self.stepped(report);
    }

    fn step_done_naming(&mut self, clause: &str, report: &Report, control: &str) {
        (self.log)(Entry {
            instruction: clause.to_owned(),
            control: control.to_owned(),
            ..Entry::step(clause, report)
        });
        self.stepped(report);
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
    /// Stopped on its own on reaching its step or time limit.
    LimitReached,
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
            EndKind::LimitReached => "stopped: limit reached",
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
    /// Whether the user stopped the job.
    pub stopped: &'a dyn Fn() -> bool,
    pub model_on: &'a dyn Fn() -> bool,
    pub limits: JobLimits,
    /// Where the job counts its steps and shows that it waits for an answer.
    pub progress: &'a Progress,
    /// Told after each step and each question, so the tray's job list can update.
    pub changed: &'a dyn Fn(),
}

/// How far one job may go before it ends on its own. The tray reads them from its
/// settings file; a value out of range is brought into range, so no setting lifts the
/// limits altogether.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobLimits {
    /// Steps a job may take.
    pub steps: u32,
    /// Minutes a job may run, from its start.
    pub minutes: u32,
}

impl Default for JobLimits {
    fn default() -> Self {
        Self {
            steps: 30,
            minutes: 10,
        }
    }
}

/// The highest limits a setting can raise a job to.
const MOST_STEPS: u32 = 200;
const MOST_MINUTES: u32 = 120;

impl JobLimits {
    /// These limits within 1 to the most a setting allows: zero never means no limit.
    pub fn bounded(self) -> Self {
        Self {
            steps: self.steps.clamp(1, MOST_STEPS),
            minutes: self.minutes.clamp(1, MOST_MINUTES),
        }
    }

    /// How long a job may run.
    pub fn time(self) -> Duration {
        Duration::from_secs(u64::from(self.bounded().minutes) * 60)
    }

    /// The planner's own limits for a job's task: its time, plan steps and tries reach
    /// at least as far as the job's, so the job's limits are the ones that end it. The
    /// planner's limits on replies and repeats still end a job that keeps failing.
    fn for_planner(self) -> Limits {
        let planner = Limits::default();
        // One more than the job's limit, so the planner takes the step past it and the
        // job's own check ends the job before that step runs.
        let steps = self.bounded().steps as usize + 1;
        Limits {
            max_time: self.time().max(planner.max_time),
            max_steps: planner.max_steps.max(steps),
            max_actions: planner.max_actions.max(steps),
            ..planner
        }
    }
}

/// Which limit ended a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Limit {
    Steps,
    Time,
}

/// What a job has done so far, shared with the tray's job list.
#[derive(Debug, Default)]
pub struct Progress {
    steps: AtomicU32,
    asking: AtomicBool,
}

impl Progress {
    /// Steps the job has taken.
    pub fn steps(&self) -> u32 {
        self.steps.load(Ordering::SeqCst)
    }

    /// Whether the job waits for the user's answer to its question.
    pub fn asking(&self) -> bool {
        self.asking.load(Ordering::SeqCst)
    }

    fn step(&self) {
        self.steps.fetch_add(1, Ordering::SeqCst);
    }

    fn set_asking(&self, asking: bool) {
        self.asking.store(asking, Ordering::SeqCst);
    }
}

/// Work on `goal` as Howl Jr job `number` until it is done, pauses, stops or reaches a
/// limit. Every action goes through [`Background`]. `clock` reads the time since the
/// job started, which the time limit counts.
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
        stopped: stopped_by_you,
        model_on,
        limits,
        progress,
        changed,
    } = people;
    let limits = limits.bounded();
    let log = |entry: Entry| log(entry.in_job(number));
    log(Entry::note("started"));
    // The limit that ended the job, once one has: it stays reached.
    let reached = Cell::new(None);
    let reach = |limit| {
        if reached.get().is_none() {
            reached.set(Some(limit));
        }
        true
    };
    let time_up =
        || reached.get().is_some() || (clock.now() >= limits.time() && reach(Limit::Time));
    let stopped = || stopped_by_you() || time_up();
    let no_more_steps = || stopped() || (progress.steps() >= limits.steps && reach(Limit::Steps));
    let mut presenter = JobPresenter {
        log: &log,
        stopped: &stopped,
        no_more_steps: &no_more_steps,
        progress,
        changed,
    };
    // A question is always about a step to come: none opens once the job may take no
    // further step, and an answer that arrives after a stop or a limit counts as Stop.
    let mut ask = |question: &Question| {
        if no_more_steps() {
            return Some(Answer::Stopped);
        }
        progress.set_asking(true);
        changed();
        let answer = ask(&job_question(goal, question), question.reason);
        progress.set_asking(false);
        changed();
        if no_more_steps() {
            Some(Answer::Stopped)
        } else {
            answer
        }
    };
    // Corrections the user types or says go to the foreground command, never to a job.
    let corrections = CorrectionLine::default();
    let ended = planner::run(
        &mut planner::task_within(goal, limits.for_planner()),
        model,
        &mut Background::new(desk),
        People {
            presenter: &mut presenter,
            ask: &mut ask,
            log: &log,
            stopped: &stopped,
            model_on,
        },
        &mut corrections.clone(),
        &corrections,
        clock,
        timeout,
    );
    let kind = if ended.needs_screen {
        EndKind::NeedsScreen
    } else if stopped_by_you() {
        EndKind::StoppedByYou
    } else if reached.get().is_some() {
        EndKind::LimitReached
    } else {
        match ended.result.outcome {
            StepOutcome::Completed(_) => EndKind::Finished,
            StepOutcome::Stopped => EndKind::Stopped,
            _ => EndKind::DidNotFinish,
        }
    };
    let message = if let (EndKind::LimitReached, Some(limit)) = (kind, reached.get()) {
        limit_message(limit, limits, progress.steps())
    } else if ended.asked {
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

/// What a job that reached `limit` says: which limit, and how far it got.
fn limit_message(limit: Limit, limits: JobLimits, steps: u32) -> String {
    let reached = match limit {
        Limit::Steps => format!("its limit of {}", count(limits.steps, "step")),
        Limit::Time => format!("its limit of {}", count(limits.minutes, "minute")),
    };
    format!(
        "Stopped: limit reached. The job reached {reached} after {} and took no further step. The limits are in Howl's settings.json.",
        count(steps, "step")
    )
}

/// `n` and `noun`, plural unless `n` is 1.
fn count(n: u32, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// What a job's body can see: its number, whether the user stopped it, and where it
/// counts its progress.
pub struct JobContext {
    pub number: u64,
    stop: Arc<AtomicBool>,
    progress: Arc<Progress>,
}

impl JobContext {
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// The job's stop, for a question box that must close when the job stops.
    pub fn stop(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }

    pub fn progress(&self) -> &Progress {
        &self.progress
    }
}

struct Slot {
    number: u64,
    goal: String,
    paused: bool,
    stop: Arc<AtomicBool>,
    started: Instant,
    progress: Arc<Progress>,
}

/// Where a job stands, as the tray's job list shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Running,
    /// Its question is open.
    Asking,
    /// Paused before a step that needs the user's screen.
    NeedsScreen,
    /// Stopped, and ending at its next check.
    Stopping,
}

impl JobState {
    pub fn words(self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Asking => "waiting for your answer",
            JobState::NeedsScreen => EndKind::NeedsScreen.words(),
            JobState::Stopping => "stopping",
        }
    }
}

/// One job in the tray's list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobRow {
    pub number: u64,
    /// The goal, shortened to fit a menu.
    pub goal: String,
    pub state: JobState,
    pub steps: u32,
    pub elapsed: Duration,
}

impl JobRow {
    /// The row as one line: the job, its goal, state, steps and time.
    pub fn text(&self) -> String {
        format!(
            "Howl Jr job {}: \"{}\" - {}, {}, {}",
            self.number,
            self.goal,
            self.state.words(),
            count(self.steps, "step"),
            elapsed_words(self.elapsed)
        )
    }

    /// The row for the tray icon's tip, which has little room and updates only after a
    /// step or a question: the job, its state and steps, without its goal or time.
    pub fn tip_text(&self) -> String {
        format!(
            "Howl Jr job {}: {}, {}",
            self.number,
            self.state.words(),
            count(self.steps, "step")
        )
    }

    /// [`JobRow::text`] for a menu, where `&` marks a shortcut key, so a goal's own `&`
    /// is doubled to show as itself.
    pub fn menu_text(&self) -> String {
        self.text().replace('&', "&&")
    }
}

/// Time as a list shows it: seconds under a minute, then whole minutes.
fn elapsed_words(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        format!("{seconds} s")
    } else {
        format!("{} min", seconds / 60)
    }
}

/// How much of a goal the job list quotes.
const ROW_GOAL_LIMIT: usize = 40;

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
        let progress = Arc::new(Progress::default());
        shared.slot = Some(Slot {
            number,
            goal: goal.to_owned(),
            paused: false,
            stop: stop.clone(),
            started: Instant::now(),
            progress: progress.clone(),
        });
        drop(shared);
        let jobs = self.clone();
        let context = JobContext {
            number,
            stop,
            progress,
        };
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

    /// Stop every job, from wherever the stop arrives. A running job ends at its next
    /// check and reports its end; a paused job ends at [`Jobs::release_stopped`].
    pub fn stop_all(&self) {
        if let Some(slot) = &self.lock().slot {
            slot.stop.store(true, Ordering::SeqCst);
        }
    }

    /// Stop job `number` alone, as [`Jobs::stop_all`] stops it; the foreground command
    /// carries on. `false` when that job has already ended, so a list that is out of
    /// date never stops a newer job.
    pub fn stop(&self, number: u64) -> bool {
        match &self.lock().slot {
            Some(slot) if slot.number == number => {
                slot.stop.store(true, Ordering::SeqCst);
                true
            }
            _ => false,
        }
    }

    /// Each job with where it stands, `now`.
    pub fn list(&self, now: Instant) -> Vec<JobRow> {
        let shared = self.lock();
        shared
            .slot
            .iter()
            .map(|slot| JobRow {
                number: slot.number,
                goal: shell::brief(&slot.goal, ROW_GOAL_LIMIT),
                state: if slot.stop.load(Ordering::SeqCst) {
                    JobState::Stopping
                } else if slot.paused {
                    JobState::NeedsScreen
                } else if slot.progress.asking() {
                    JobState::Asking
                } else {
                    JobState::Running
                },
                steps: slot.progress.steps(),
                elapsed: now.saturating_duration_since(slot.started),
            })
            .collect()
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

/// The tray menu's item that stops job `number` alone.
pub fn stop_label(number: u64) -> String {
    format!("Stop Howl Jr job {number}")
}

fn busy_message(slot: &Slot) -> String {
    let goal = shell::brief(&slot.goal, GOAL_LIMIT);
    if slot.paused {
        format!(
            "Howl Jr job \"{goal}\" is paused because it needs your screen. One background job runs at a time: choose \"{}\" in the tray menu to end it, then start the new one.",
            stop_label(slot.number)
        )
    } else {
        format!(
            "Howl Jr is already working on \"{goal}\". One background job runs at a time: wait for it to finish, or choose \"{}\" in the tray menu to end it.",
            stop_label(slot.number)
        )
    }
}

#[cfg(test)]
mod tests;
