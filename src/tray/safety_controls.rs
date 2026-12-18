//! Controls that let the user take back a running command: a Stop button, a pause when
//! they touch the mouse or keyboard, a confirmation box that counts silence as no, and
//! the activity log. This part holds the decisions; [`native`] puts them on screen.

use crate::{
    activity_log::{ActivityLog, Answer, Entry, Typed},
    jobs::Jobs,
    shell::{Presenter, Preview},
};
use howlpc::core::contract::{Proceed, Report};
use std::{
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
#[allow(unsafe_code)]
pub mod native;

#[cfg(windows)]
use native::pointer_moved_off as moved_off;

/// Without the input hooks, nothing tells where the pointer went.
#[cfg(not(windows))]
fn moved_off() -> bool {
    false
}

/// A confirmation box not answered within this time counts as no.
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the outline and label stay up before an action runs, and again after
/// Continue.
pub const PREVIEW_DWELL: Duration = Duration::from_millis(1_000);
/// Input this soon after a command starts acting is the end of the user's own request,
/// such as letting go of the talk button, not a reach for the controls.
pub const TOUCH_GRACE_MS: u32 = 400;
/// After Continue, the hand that clicked it settles for this long. It ends well before
/// the re-shown action can run, so a fresh touch still pauses that action.
pub const RESUME_GRACE_MS: u32 = 300;
/// The pointer must move this far, in pixels, before it counts as the user's hand.
pub const TOUCH_DISTANCE: i32 = 16;
/// An untagged move to the exact point Howl just put the pointer, this soon after, is
/// Windows echoing Howl's own move, as a Remote Desktop session does about 18 ms later.
pub const ECHO_MS: u32 = 100;
/// After Howl's own action is dispatched, untagged injected input that arrives this
/// soon is still that action's side effect, not the user's.
pub const DISPATCH_SETTLE: Duration = Duration::from_millis(250);
/// A dispatch whose step never reports its end stops covering injected input after this
/// long, so a caller that shows actions without ending steps cannot widen the window.
pub const DISPATCH_LIMIT: Duration = Duration::from_secs(2);
/// The Stop bar's text while a command is paused, and the overlay label's.
pub const PAUSED_TEXT: &str = "Paused: you used the mouse or keyboard.";
pub const PAUSED_HINT: &str = "Paused. Continue or Stop?";
pub const WORKING_TEXT: &str = "Working. Esc twice also stops.";
/// The Stop bar's text while a command runs in Drive mode, typing in front.
pub const DRIVING_TEXT: &str = "Driving the screen. Esc twice stops.";

/// The Stop bar's text while a command runs, saying so when Howl drives the screen.
pub fn working_text(driving: bool) -> &'static str {
    if driving { DRIVING_TEXT } else { WORKING_TEXT }
}
/// The Stop bar's text while a step shown in preview waits for Go, Skip or Stop.
pub const PREVIEW_TEXT: &str = "Nothing runs until Go.";
/// How long a step shown in preview waits for Go or Skip. No answer counts as Stop.
pub const PREVIEW_LIMIT: Duration = CONFIRM_TIMEOUT;

/// What a running command shares with the window thread: whether it is paused or
/// stopped, and the log it writes each step to.
pub struct TaskControls {
    pub pause: PauseLatch,
    pub log: ActivityLog,
    /// Every request with an id up to this one is stopped before its next action.
    pub stopped_through: Arc<AtomicU64>,
    /// The id of the request the window thread last started.
    pub active: AtomicU64,
    /// While Howl's own action is being dispatched.
    pub dispatch: DispatchWindow,
    /// The Go or Skip for the step a request in preview shows.
    pub step: StepGate,
    /// The Howl Jr background job, which Stop ends too.
    pub jobs: Jobs,
    /// A Stop taken while a box that belongs to no running request was open.
    asking_stop: Arc<AtomicBool>,
}

impl TaskControls {
    pub fn new(log: ActivityLog) -> Self {
        Self {
            pause: PauseLatch::default(),
            log,
            stopped_through: Arc::new(AtomicU64::new(0)),
            active: AtomicU64::new(0),
            dispatch: DispatchWindow::default(),
            step: StepGate::default(),
            jobs: Jobs::default(),
            asking_stop: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A check for a box that belongs to no running request, such as the tray menu's
    /// delete question: Esc twice while it is open counts as a Stop.
    pub fn any_stop_check(&self) -> StopCheck {
        StopCheck {
            through: self.stopped_through.clone(),
            id: 0,
            asking: Some(self.asking_stop.clone()),
        }
    }

    /// A Stop was taken while such a box was open, from the message loop that
    /// dispatched it.
    pub fn note_asking_stop(&self) {
        self.asking_stop.store(true, Ordering::SeqCst);
    }

    /// The check for a box with no request of its own, just as it opens: a Stop
    /// taken before it is forgotten, so only one while it is open counts.
    pub fn fresh_any_stop_check(&self) -> StopCheck {
        self.asking_stop.store(false, Ordering::SeqCst);
        self.any_stop_check()
    }

    /// Stop the request the window thread last started, and the background job, from
    /// wherever the stop arrives, even from inside a menu or message box.
    pub fn request_stop(&self) {
        self.stopped_through
            .fetch_max(self.active.load(Ordering::SeqCst), Ordering::SeqCst);
        self.jobs.stop_all();
    }

    #[cfg(test)]
    pub fn is_stopped(&self, id: u64) -> bool {
        self.stopped_through.load(Ordering::SeqCst) >= id
    }

    /// Typing in front must not send its next key: the request that runs now was
    /// stopped, or the user paused it.
    pub fn drive_halted(&self) -> bool {
        self.stopped_through.load(Ordering::SeqCst) >= self.active.load(Ordering::SeqCst)
            || self.pause.is_paused()
    }

    /// Typing in front ended early on its own, such as when its window left the front:
    /// pause the command until Continue, as a touch does. True when this paused it.
    pub fn drive_interrupted(&self) -> bool {
        self.pause.touched()
    }

    /// Whether request `id` has been stopped, for a question it asks.
    pub fn stop_check(&self, id: u64) -> StopCheck {
        StopCheck {
            through: self.stopped_through.clone(),
            id,
            asking: None,
        }
    }
}

/// Whether the request or background job a step question belongs to has been stopped.
/// It can be read from any thread, including the timer that runs while the question's
/// box is open.
#[derive(Clone, Debug)]
pub struct StopCheck {
    through: Arc<AtomicU64>,
    id: u64,
    /// A box with no request of its own, or a background job's question: set once a
    /// Stop that counts for it is taken.
    asking: Option<Arc<AtomicBool>>,
}

impl StopCheck {
    /// Follows a background job's stop.
    pub fn job(stop: Arc<AtomicBool>) -> Self {
        Self {
            through: Arc::new(AtomicU64::new(0)),
            id: 0,
            asking: Some(stop),
        }
    }

    pub fn stopped(&self) -> bool {
        if let Some(asking) = &self.asking {
            return asking.load(Ordering::SeqCst);
        }
        self.through.load(Ordering::SeqCst) >= self.id
    }
}

/// Ask a step question for the request `stop` follows. `show` puts the box up and returns
/// whether OK was clicked and how long the box was open. A stopped request opens no box,
/// and an answer that comes once the request is stopped is no, so Stop only ever turns a
/// question into a no. When the box closes without OK, `settle` runs first: the close may
/// be the first Esc of a double tap, and a Stop that lands meanwhile counts as Stop.
pub fn ask_timed(
    stop: &StopCheck,
    limit: Duration,
    show: impl FnOnce() -> (bool, Duration),
    settle: impl FnOnce(),
) -> Answer {
    if stop.stopped() {
        return Answer::Stopped;
    }
    let (clicked_ok, waited) = show();
    if !clicked_ok && !stop.stopped() {
        settle();
    }
    if stop.stopped() {
        return Answer::Stopped;
    }
    timed_answer(clicked_ok, waited, limit)
}

const OFF: u8 = 0;
const ARMED: u8 = 1;
const PAUSED: u8 = 2;

/// Off while nothing runs; armed while a command acts; paused once the user touched the
/// mouse or keyboard, until they choose Continue or Stop.
#[derive(Debug, Default)]
pub struct PauseLatch(AtomicU8);

impl PauseLatch {
    pub fn arm(&self) {
        let _ = self
            .0
            .compare_exchange(OFF, ARMED, Ordering::SeqCst, Ordering::SeqCst);
    }

    pub fn disarm(&self) {
        self.0.store(OFF, Ordering::SeqCst);
    }

    /// The user touched the mouse or keyboard. True when this paused the command.
    pub fn touched(&self) -> bool {
        self.0
            .compare_exchange(ARMED, PAUSED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// The user chose Continue. True when the command was paused.
    pub fn resume(&self) -> bool {
        self.0
            .compare_exchange(PAUSED, ARMED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    #[cfg(test)]
    pub fn is_armed(&self) -> bool {
        self.0.load(Ordering::SeqCst) == ARMED
    }

    pub fn is_paused(&self) -> bool {
        self.0.load(Ordering::SeqCst) == PAUSED
    }

    /// Wait while paused. False when the command was stopped meanwhile.
    pub fn hold(&self, stopped: &dyn Fn() -> bool, poll: Duration) -> bool {
        while self.is_paused() {
            if stopped() {
                return false;
            }
            thread::sleep(poll);
        }
        !stopped()
    }
}

/// The pause a correction box took when it opened, so it resumes only that one: a
/// pause the user made before it opened stays until they choose Continue.
#[derive(Debug, Default)]
pub struct PauseHold(bool);

impl PauseHold {
    /// The box opened: pause the command unless it is paused already, and remember
    /// whether this took the pause.
    pub fn took(&mut self, pause: &PauseLatch) -> bool {
        self.0 = pause.touched();
        self.0
    }

    /// The box closed, was sent, or its talk key was let go: whether the pause to
    /// resume now is the box's own. It is given back once.
    pub fn mine(&mut self) -> bool {
        std::mem::take(&mut self.0)
    }
}

const IDLE: u8 = 0;
const WAITING: u8 = 1;
const GO: u8 = 2;
const SKIP: u8 = 3;

/// The answer to a step shown in preview. Go and Skip count only while a step waits for
/// them, so a late or repeated click never answers the step after it.
#[derive(Debug, Default)]
pub struct StepGate(AtomicU8);

impl StepGate {
    fn open(&self) {
        self.0.store(WAITING, Ordering::SeqCst);
    }

    pub fn is_waiting(&self) -> bool {
        self.0.load(Ordering::SeqCst) == WAITING
    }

    /// The user picked Go (`true`) or Skip. True when a step was waiting for it.
    pub fn answer(&self, go: bool) -> bool {
        self.0
            .compare_exchange(
                WAITING,
                if go { GO } else { SKIP },
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    fn take(&self) -> Option<Proceed> {
        match self.0.load(Ordering::SeqCst) {
            GO => Some(Proceed::Act),
            SKIP => Some(Proceed::Skip),
            _ => None,
        }
    }

    fn close(&self) {
        self.0.store(IDLE, Ordering::SeqCst);
    }
}

/// Show a step in preview and wait for the user's Go or Skip. Stop, or no answer within
/// `limit`, is `Stop`. A pause holds the step before it is shown, as for any action.
pub fn wait_for_go(
    show: &dyn Fn(),
    stopped: &dyn Fn() -> bool,
    pause: &PauseLatch,
    gate: &StepGate,
    limit: Duration,
    poll: Duration,
) -> Proceed {
    if !pause.hold(stopped, poll) {
        return Proceed::Stop;
    }
    gate.open();
    show();
    let shown = Instant::now();
    let answer = loop {
        if let Some(answer) = gate.take() {
            break answer;
        }
        if stopped() || shown.elapsed() >= limit {
            break Proceed::Stop;
        }
        thread::sleep(poll);
    };
    gate.close();
    answer
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dispatch {
    Running(Instant),
    /// The step ended; the window stays open until this instant.
    Settling(Instant),
}

/// The time from an approved action's dispatch to the end of its step, plus
/// [`DISPATCH_SETTLE`], and never past [`DISPATCH_LIMIT`] after dispatch. UI Automation providers may carry out Howl's action with
/// input of their own: the classic Win32 menu proxy invokes a menu item by sending
/// keys and clicks without Howl's tag. Inside this window such injected input is the
/// action's, not the user's. Hardware input always counts as the user's.
#[derive(Debug, Default)]
pub struct DispatchWindow(Mutex<Option<Dispatch>>);

impl DispatchWindow {
    pub fn begin(&self, at: Instant) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Dispatch::Running(at));
    }

    pub fn end(&self, at: Instant) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(Dispatch::Running(began)) = *state {
            let open_until = (at + DISPATCH_SETTLE).min(began + DISPATCH_LIMIT);
            *state = Some(Dispatch::Settling(open_until));
        }
    }

    /// The command ended: nothing of it is being dispatched.
    pub fn clear(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    pub fn covers(&self, at: Instant) -> bool {
        match *self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(Dispatch::Running(began)) => at < began + DISPATCH_LIMIT,
            Some(Dispatch::Settling(open_until)) => at < open_until,
            None => false,
        }
    }
}

/// Windows marks mouse events it makes from a touchscreen or pen with this signature in
/// `dwExtraInfo`, low byte excepted. They arrive flagged as injected, but they are the
/// user's hand.
const PEN_OR_TOUCH_SIGNATURE: usize = 0xFF51_5700;

pub fn from_pen_or_touch(extra_info: usize) -> bool {
    extra_info & 0xFFFF_FF00 == PEN_OR_TOUCH_SIGNATURE
}

/// Whether an input event belongs to Howl rather than the user: it carries the action
/// layer's tag, or it was injected without one while Howl's own action was being
/// dispatched. Untagged injected input outside that window, such as the On-Screen
/// Keyboard or a remote-desktop tool, and all hardware input are the user's.
pub fn howl_input(tagged: bool, injected: bool, dispatching: impl FnOnce() -> bool) -> bool {
    tagged || (injected && dispatching())
}

/// Show the action that is about to run for `dwell`, then let it run, unless the command
/// is stopped first. A pause holds the action; after Continue it is shown for the full
/// time again, so the user sees what is about to happen before it does.
pub fn show_then_wait(
    show: &dyn Fn(),
    stopped: &dyn Fn() -> bool,
    pause: &PauseLatch,
    dwell: Duration,
    poll: Duration,
) -> bool {
    'shown: loop {
        if !pause.hold(stopped, poll) {
            return false;
        }
        show();
        let shown = Instant::now();
        while shown.elapsed() < dwell {
            if stopped() {
                return false;
            }
            if pause.is_paused() {
                continue 'shown;
            }
            thread::sleep(poll);
        }
        if pause.is_paused() {
            continue;
        }
        return !stopped();
    }
}

/// The tray's presenter with the safety controls on: each action waits out a pause, can
/// be stopped while shown, and is written to the activity log when its step ends. In
/// preview, each action first waits for the user's Go or Skip.
pub struct GuardedPresenter<'a> {
    pub show: &'a dyn Fn(Preview),
    pub stopped: &'a dyn Fn() -> bool,
    pub controls: &'a TaskControls,
    pub dwell: Duration,
    pub poll: Duration,
    /// Set for a request in preview: how long each action waits for Go or Skip.
    pub preview: Option<Duration>,
}

impl Presenter for GuardedPresenter<'_> {
    fn stopped(&self) -> bool {
        (self.stopped)()
    }

    fn paused(&self) -> bool {
        paused_now(&self.controls.pause, moved_off)
    }

    fn about_to_act(&mut self, preview: &Preview) -> Proceed {
        self.controls.dispatch.end(Instant::now());
        if let Some(limit) = self.preview {
            let asking = Preview {
                text: format!("{} - Go, Skip or Stop?", preview.text),
                ..preview.clone()
            };
            match wait_for_go(
                &|| (self.show)(asking.clone()),
                self.stopped,
                &self.controls.pause,
                &self.controls.step,
                limit,
                self.poll,
            ) {
                Proceed::Act => self.controls.log.record(Entry::preview_go()),
                Proceed::Skip => return Proceed::Skip,
                Proceed::Stop => {
                    if !(self.stopped)() {
                        self.controls.log.record(Entry::note(&format!(
                            "no Go or Skip in {} s, stopped",
                            limit.as_secs()
                        )));
                        self.controls.request_stop();
                    }
                    return Proceed::Stop;
                }
            }
        }
        let go = show_then_wait(
            &|| (self.show)(preview.clone()),
            self.stopped,
            &self.controls.pause,
            self.dwell,
            self.poll,
        );
        if go {
            self.controls.dispatch.begin(Instant::now());
        }
        go.into()
    }

    fn step_done(&mut self, clause: &str, report: &Report, typed: &Typed) {
        self.controls.dispatch.end(Instant::now());
        self.controls
            .log
            .record(Entry::step_after(clause, report, typed));
    }

    fn step_done_naming(&mut self, clause: &str, report: &Report, control: &str) {
        self.controls.dispatch.end(Instant::now());
        self.controls.log.record(Entry {
            instruction: clause.to_owned(),
            control: control.to_owned(),
            ..Entry::step(clause, report)
        });
    }
}

/// One input event the user's mouse or keyboard produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    MouseMove { x: i32, y: i32 },
    MouseButton,
    Wheel,
    KeyDown(u32),
}

pub const VK_ESCAPE: u32 = 0x1B;

/// Tells input from the user's hand apart from Howl's own input and from noise.
#[derive(Clone, Copy, Debug)]
pub struct InputWatch {
    armed_at: u32,
    anchor: Option<(i32, i32)>,
    grace: u32,
    /// Where Howl's latest pointer moves put the pointer, and when, each until echoed.
    placed: [Option<(i32, i32, u32)>; PLACED_MOVES],
    next: usize,
    /// Where Howl's last move put the pointer, and where the last move from anyone did.
    latest: Option<(i32, i32)>,
    pointer: Option<(i32, i32)>,
}

/// Howl's pointer moves remembered for their echo: a drag glides in fewer steps than
/// this within [`ECHO_MS`].
const PLACED_MOVES: usize = 16;

impl InputWatch {
    /// Start watching at `at` milliseconds, with the pointer at `cursor` when known.
    pub fn new(at: u32, cursor: Option<(i32, i32)>) -> Self {
        Self {
            armed_at: at,
            anchor: cursor,
            grace: TOUCH_GRACE_MS,
            placed: [None; PLACED_MOVES],
            next: 0,
            latest: None,
            pointer: None,
        }
    }

    /// Start watching again after the user chose Continue.
    pub fn after_continue(at: u32, cursor: Option<(i32, i32)>) -> Self {
        Self {
            grace: RESUME_GRACE_MS,
            ..Self::new(at, cursor)
        }
    }

    /// Measure pointer travel from `cursor` from now on, as when a confirmation box
    /// closes: travel to and from the box was not a touch.
    pub fn reanchor(&mut self, cursor: Option<(i32, i32)>) {
        self.anchor = cursor;
    }

    /// True when `input` at `at` milliseconds is the user touching the mouse or keyboard.
    /// Howl's own input (`ours`, see [`howl_input`]) and Esc, which belongs to the
    /// double-Esc stop, never pause. Input other programs inject on the user's behalf,
    /// such as the On-Screen Keyboard or a remote-desktop tool, does.
    /// An untagged move to the exact point one of Howl's own moves put the pointer within
    /// [`ECHO_MS`] before is that move's echo, which Windows sends once per move.
    pub fn touched(&mut self, input: Input, at: u32, ours: bool) -> bool {
        if let Input::MouseMove { x, y } = input {
            self.pointer = Some((x, y));
        }
        if ours {
            if let Input::MouseMove { x, y } = input {
                self.placed[self.next] = Some((x, y, at));
                self.next = (self.next + 1) % PLACED_MOVES;
                self.latest = Some((x, y));
            }
            return false;
        }
        let settling = at.wrapping_sub(self.armed_at) < self.grace;
        match input {
            Input::MouseMove { x, y } => {
                if let Some(echoed) = self.placed.iter_mut().find(|placed| {
                    placed.is_some_and(|(px, py, put)| {
                        (px, py) == (x, y) && at.wrapping_sub(put) < ECHO_MS
                    })
                }) {
                    *echoed = None;
                    return false;
                }
                let Some((left, top)) = self.anchor else {
                    self.anchor = Some((x, y));
                    return false;
                };
                if settling {
                    self.anchor = Some((x, y));
                    return false;
                }
                let (dx, dy) = (i64::from(x - left), i64::from(y - top));
                dx * dx + dy * dy > i64::from(TOUCH_DISTANCE * TOUCH_DISTANCE)
            }
            Input::KeyDown(VK_ESCAPE) => false,
            Input::MouseButton | Input::Wheel | Input::KeyDown(_) => !settling,
        }
    }
}

impl InputWatch {
    /// True when the pointer is not where Howl's last move put it. A move onto one of
    /// Howl's earlier points looks like Windows echoing that move, so it does not pause
    /// as it lands, but it may be the user's hand: Howl checks this before it lets go
    /// of a button, so a drag never drops where the user moved the pointer.
    pub fn moved_off(&self) -> bool {
        self.latest.is_some() && self.pointer != self.latest
    }
}

/// Whether the command is paused. Just before Howl lets go of a mouse button, a pointer
/// that `moved_off` where Howl put it counts as the user's touch too.
pub fn paused_now(pause: &PauseLatch, moved_off: impl FnOnce() -> bool) -> bool {
    pause.is_paused() || (howlpc::actions::input::releasing() && moved_off())
}

/// A key or mouse button down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    Key(u32),
    Button(MouseButton),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// The keys and buttons Howl's own input pressed and has not let go yet. When a
/// command is stopped, paused or ends, these are released, so nothing stays held.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeldInputs(Vec<Held>);

impl HeldInputs {
    /// A key or button went down or up. Only downs Howl's action layer sent (`ours`)
    /// are tracked; any up, from anyone, means it is no longer held.
    pub fn observe(&mut self, held: Held, down: bool, ours: bool) {
        self.0.retain(|&known| known != held);
        if down && ours {
            self.0.push(held);
        }
    }

    /// Everything still held, newest first, to be released in that order.
    pub fn take(&mut self) -> Vec<Held> {
        let mut held = std::mem::take(&mut self.0);
        held.reverse();
        held
    }
}

/// How the user answered a timed confirmation box. Only OK clicked before the time ran
/// out approves; the box closing on its own, Cancel, or a late click are all no.
pub fn timed_answer(clicked_ok: bool, waited: Duration, limit: Duration) -> Answer {
    if waited >= limit {
        Answer::TimedOut
    } else if clicked_ok {
        Answer::Approved
    } else {
        Answer::Declined
    }
}

/// Whole seconds left to answer, rounded up, so the box shows 30 down to 1.
pub fn seconds_left(waited: Duration, limit: Duration) -> u64 {
    let left = limit.saturating_sub(waited);
    left.as_secs() + u64::from(left.subsec_nanos() > 0)
}

pub fn confirm_caption(left: u64) -> String {
    format!("Howl · Confirm action · {left} s left, then Cancel")
}

pub fn confirm_note(limit: Duration) -> String {
    format!(
        "If you do not answer within {} seconds, Howl cancels this. It never runs it on its own.",
        limit.as_secs()
    )
}

/// Where the Stop bar goes: the bottom-right corner of the work area, above the tray,
/// kept inside the work area even on a small screen.
pub fn bar_origin(work: [i32; 4], size: (i32, i32), margin: i32) -> (i32, i32) {
    let [left, top, right, bottom] = work;
    let x = (right - margin - size.0).max(left);
    let y = (bottom - margin - size.1).max(top);
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::{
        ConfirmationDetail, Presenter, StepResult, execute_approved_in_window,
        execute_command_in_window, stopped_at_question,
    };
    use howlpc::{
        actions::{
            FixtureExecutor,
            contract::{Action, ActionError, ActionExecutor, Operation, Receipt, Route},
            input::{self, InputSink, InputStep, PlayError},
        },
        core::contract::{Scope, SplitScope, StepOutcome},
        safety::contract::Impact,
        uia::{
            FixtureUi,
            contract::{Element, ElementRef, Role, Snapshot, TreeQuality},
        },
        verification::contract::Verification,
    };
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::{Arc, atomic::AtomicBool},
    };

    const POLL: Duration = Duration::from_millis(2);
    const DWELL: Duration = Duration::from_millis(40);

    #[test]
    fn typing_in_front_halts_on_stop_or_pause_and_its_interruption_pauses() {
        let controls = TaskControls::new(ActivityLog::new(None));
        controls.active.store(7, Ordering::SeqCst);
        controls.pause.arm();
        assert!(!controls.drive_halted());
        controls.request_stop();
        assert!(controls.drive_halted(), "Stop halts it");

        let controls = TaskControls::new(ActivityLog::new(None));
        controls.active.store(7, Ordering::SeqCst);
        controls.pause.arm();
        assert!(controls.pause.touched(), "a touch before the first key");
        assert!(controls.drive_halted(), "a pause halts it");

        let controls = TaskControls::new(ActivityLog::new(None));
        controls.active.store(7, Ordering::SeqCst);
        controls.pause.arm();
        assert!(controls.drive_interrupted());
        assert!(controls.pause.is_paused(), "the command waits for Continue");
        assert!(controls.drive_halted());
    }

    #[test]
    fn the_stop_bar_says_howl_drives_the_screen_only_in_drive_mode() {
        assert_eq!(working_text(false), WORKING_TEXT);
        assert_eq!(working_text(true), DRIVING_TEXT);
        assert!(DRIVING_TEXT.starts_with("Driving"));
        assert!(
            DRIVING_TEXT.len() <= PAUSED_TEXT.len(),
            "fits the label the paused text fits"
        );
    }

    #[test]
    fn the_pause_latch_pauses_only_a_running_command_and_resumes_on_continue() {
        let latch = PauseLatch::default();
        assert!(!latch.touched(), "nothing runs, so nothing pauses");
        latch.arm();
        assert!(latch.touched());
        assert!(!latch.touched(), "a second touch does not pause again");
        latch.arm();
        assert!(latch.is_paused(), "arming again does not undo a pause");
        assert!(latch.resume());
        assert!(latch.is_armed());
        latch.disarm();
        assert!(!latch.resume());
    }

    /// The correction box resumes only the pause it took itself: Esc, a submit and
    /// letting the talk key go all go through the same release, and a pause the user
    /// made before the box opened survives all three, with no "continued by you".
    #[test]
    fn a_user_pause_survives_the_correction_box() {
        for path in ["Esc", "submit", "release"] {
            let pause = PauseLatch::default();
            pause.arm();
            assert!(pause.touched(), "{path}: the user paused the command");
            let mut hold = PauseHold::default();
            assert!(!hold.took(&pause), "{path}: the box took no pause");
            assert!(!hold.mine(), "{path}: it has nothing to resume");
            assert!(pause.is_paused(), "{path}: the user's pause stays");
        }
        // Opened while running, the box takes the pause, and gives it back once.
        let pause = PauseLatch::default();
        pause.arm();
        let mut hold = PauseHold::default();
        assert!(hold.took(&pause));
        assert!(pause.is_paused());
        assert!(hold.mine());
        assert!(pause.resume(), "the Continue path resumes it");
        assert!(!hold.mine(), "a second release does nothing");
    }

    #[test]
    fn a_pause_holds_the_next_action_until_continue() {
        let latch = Arc::new(PauseLatch::default());
        latch.arm();
        latch.touched();
        let shown = AtomicBool::new(false);
        let resumer = {
            let latch = latch.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(60));
                assert!(latch.resume());
            })
        };
        let started = Instant::now();
        let go = show_then_wait(
            &|| shown.store(true, Ordering::SeqCst),
            &|| false,
            &latch,
            DWELL,
            POLL,
        );
        resumer.join().unwrap();
        assert!(go);
        assert!(shown.load(Ordering::SeqCst));
        assert!(started.elapsed() >= Duration::from_millis(60) + DWELL);
    }

    #[test]
    fn stop_while_paused_cancels_the_action() {
        let latch = PauseLatch::default();
        latch.arm();
        latch.touched();
        let started = Instant::now();
        let stopped = || started.elapsed() >= Duration::from_millis(30);
        let shows = RefCell::new(0);
        assert!(!show_then_wait(
            &|| *shows.borrow_mut() += 1,
            &stopped,
            &latch,
            DWELL,
            POLL
        ));
        assert_eq!(
            *shows.borrow(),
            0,
            "a paused action is not shown as about to run"
        );
    }

    #[test]
    fn a_touch_during_the_outline_holds_the_action_and_shows_it_again_after_continue() {
        let latch = Arc::new(PauseLatch::default());
        latch.arm();
        let shows = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let toucher = {
            let latch = latch.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(10));
                assert!(latch.touched());
                thread::sleep(Duration::from_millis(30));
                assert!(latch.resume());
            })
        };
        let counter = shows.clone();
        assert!(show_then_wait(
            &move || {
                counter.fetch_add(1, Ordering::SeqCst);
            },
            &|| false,
            &latch,
            DWELL,
            POLL,
        ));
        toucher.join().unwrap();
        assert_eq!(shows.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn only_the_users_own_mouse_and_keys_count_as_a_touch() {
        let mut watch = InputWatch::new(1_000, Some((100, 100)));
        // Letting go of the talk button and settling the hand.
        assert!(!watch.touched(Input::MouseButton, 1_100, false));
        assert!(!watch.touched(Input::MouseMove { x: 140, y: 100 }, 1_200, false));
        // Howl's own clicks and keys.
        assert!(!watch.touched(Input::MouseButton, 2_000, true));
        assert!(!watch.touched(Input::KeyDown(0x41), 2_000, true));
        assert!(!watch.touched(Input::MouseMove { x: 900, y: 900 }, 2_000, true));
        // A tremor, and Esc, which belongs to the double-Esc stop.
        assert!(!watch.touched(Input::MouseMove { x: 150, y: 108 }, 2_000, false));
        assert!(!watch.touched(Input::KeyDown(VK_ESCAPE), 2_000, false));
        // The user reaching for the mouse or typing.
        assert!(watch.touched(Input::MouseMove { x: 170, y: 100 }, 2_000, false));
        assert!(watch.touched(Input::KeyDown(0x41), 2_000, false));
        assert!(watch.touched(Input::Wheel, 2_000, false));
        assert!(watch.touched(Input::MouseButton, 2_000, false));
    }

    #[test]
    fn windows_echoing_howl_s_own_pointer_moves_is_not_the_user() {
        let mut watch = InputWatch::new(0, Some((100, 100)));
        // A drag glides in steps 15 ms apart; over Remote Desktop, Windows sends an
        // untagged move to each point about 18 ms after Howl put the pointer there.
        for (x, at) in [(731, 5_000), (760, 5_015), (790, 5_030)] {
            assert!(!watch.touched(Input::MouseMove { x, y: 385 }, at, true));
        }
        assert!(!watch.touched(Input::MouseMove { x: 731, y: 385 }, 5_018, false));
        assert!(!watch.touched(Input::MouseMove { x: 760, y: 385 }, 5_034, false));
        assert!(!watch.touched(Input::MouseMove { x: 790, y: 385 }, 5_050, false));
    }

    #[test]
    fn the_user_moving_clicking_or_typing_after_howl_moved_the_pointer_still_pauses() {
        let howl_moved = || {
            let mut watch = InputWatch::new(0, Some((100, 100)));
            assert!(!watch.touched(Input::MouseMove { x: 731, y: 385 }, 5_000, true));
            watch
        };
        // Anywhere but the exact point Howl put the pointer.
        assert!(howl_moved().touched(Input::MouseMove { x: 732, y: 385 }, 5_010, false));
        assert!(howl_moved().touched(Input::MouseMove { x: 300, y: 300 }, 5_010, false));
        // The same point, but too long after Howl moved there to be its echo.
        assert!(howl_moved().touched(Input::MouseMove { x: 731, y: 385 }, 5_000 + ECHO_MS, false));
        // Each of Howl's moves is echoed once; the pointer arriving there again is a hand.
        let mut watch = howl_moved();
        assert!(!watch.touched(Input::MouseMove { x: 731, y: 385 }, 5_018, false));
        assert!(watch.touched(Input::MouseMove { x: 731, y: 385 }, 5_030, false));
        // A click, wheel or key right after Howl moved the pointer.
        for input in [Input::MouseButton, Input::Wheel, Input::KeyDown(0x41)] {
            assert!(howl_moved().touched(input, 5_010, false), "{input:?}");
        }
    }

    #[test]
    fn the_pointer_left_where_howl_put_it_once_a_move_lands_anywhere_else() {
        let (a, b) = ((731, 385), (760, 385));
        let to = |(x, y)| Input::MouseMove { x, y };
        // Windows echoes A late, after Howl moved on to B, then echoes B.
        let mut watch = InputWatch::new(0, Some((100, 100)));
        assert!(!watch.moved_off(), "Howl has not moved the pointer");
        assert!(!watch.touched(to(a), 5_000, true));
        assert!(!watch.touched(to(b), 5_015, true));
        assert!(!watch.touched(to(a), 5_018, false));
        assert!(watch.moved_off(), "the pointer is at A, not B, for now");
        assert!(!watch.touched(to(b), 5_033, false));
        assert!(
            !watch.moved_off(),
            "B's echo put it back where Howl left it"
        );
        // The hand back on A before its echo arrives.
        let mut watch = InputWatch::new(0, Some((100, 100)));
        assert!(!watch.touched(to(a), 5_000, true));
        assert!(!watch.touched(to(b), 5_015, true));
        watch.touched(to(a), 5_016, false);
        assert!(watch.moved_off());
        // Howl put the pointer on A twice, A was echoed once, then Howl moved to B and
        // the hand went back to A.
        let mut watch = InputWatch::new(0, Some((650, 385)));
        assert!(!watch.touched(to(a), 5_000, true));
        assert!(!watch.touched(to(a), 5_015, true));
        assert!(!watch.touched(to(a), 5_018, false));
        assert!(!watch.touched(to(b), 5_030, true));
        watch.touched(to(a), 5_031, false);
        assert!(watch.moved_off());
    }

    /// A drag played with the pointer the watch follows: each of Howl's moves reaches the
    /// watch tagged, 15 ms after the one before, and `untagged(previous, now)` lists the
    /// untagged moves that follow it, each with its delay after it. Returns how the drag
    /// ended, where its button came up, and whether a move counted as a touch.
    fn drag_with(
        untagged: impl Fn(Option<(i32, i32)>, (i32, i32)) -> Vec<((i32, i32), u32)>,
    ) -> (Result<(), PlayError>, Option<(i32, i32)>, bool) {
        struct Pointer<'a, F> {
            watch: &'a RefCell<InputWatch>,
            untagged: F,
            at: u32,
            placed: Option<(i32, i32)>,
            at_point: (i32, i32),
            released_at: Option<(i32, i32)>,
            touched: bool,
        }
        impl<F: Fn(Option<(i32, i32)>, (i32, i32)) -> Vec<((i32, i32), u32)>> InputSink for Pointer<'_, F> {
            fn send(&mut self, step: InputStep) -> bool {
                match step {
                    InputStep::MoveTo { x, y } => {
                        self.at += 15;
                        let mut watch = self.watch.borrow_mut();
                        watch.touched(Input::MouseMove { x, y }, self.at, true);
                        self.at_point = (x, y);
                        for ((x, y), delay) in (self.untagged)(self.placed, (x, y)) {
                            let hand = Input::MouseMove { x, y };
                            self.touched |= watch.touched(hand, self.at + delay, false);
                            self.at_point = (x, y);
                        }
                        self.placed = Some((x, y));
                    }
                    InputStep::Release(input::Held::Mouse(_)) => {
                        self.released_at = Some(self.at_point)
                    }
                    _ => {}
                }
                true
            }
        }
        let (from, to) = ((-598, 385), (-400, 385));
        let watch = RefCell::new(InputWatch::new(0, Some((100, 100))));
        let pause = PauseLatch::default();
        pause.arm();
        let mut pointer = Pointer {
            watch: &watch,
            untagged,
            at: 5_000,
            placed: None,
            at_point: (100, 100),
            released_at: None,
            touched: false,
        };
        let ended = input::play_cancellable(
            &mut pointer,
            &input::drag_steps(from, to),
            &input::drag_cancel(from),
            &|| true,
            &|| paused_now(&pause, || watch.borrow().moved_off()),
            Instant::now() + Duration::from_secs(5),
        );
        (
            ended.map_err(|unplayed| unplayed.error),
            pointer.released_at,
            pointer.touched,
        )
    }

    #[test]
    fn a_drag_over_remote_desktop_drops_where_howl_put_the_pointer() {
        // Windows sends an untagged move to each point 18 ms after Howl put the pointer
        // there: 3 ms after Howl's next move, or 18 ms into the hold before the release.
        let (ended, released_at, touched) = drag_with(|previous, now| {
            let last = (now == (-400, 385)).then_some((now, 18));
            previous
                .map(|previous| (previous, 3))
                .into_iter()
                .chain(last)
                .collect()
        });
        assert_eq!(ended, Ok(()));
        assert_eq!(released_at, Some((-400, 385)));
        assert!(!touched);
    }

    #[test]
    fn a_hand_back_on_the_last_glide_point_cancels_the_drag_instead_of_dropping_there() {
        let (ended, released_at, _) = drag_with(|previous, now| match (previous, now) {
            (Some(previous), (-400, 385)) => vec![(previous, 20)],
            _ => Vec::new(),
        });
        assert_eq!(ended, Err(PlayError::Stopped));
        assert_eq!(
            released_at,
            Some((-598, 385)),
            "the button came up back where the drag started"
        );
    }

    #[test]
    fn injected_input_is_howl_s_only_while_its_own_action_is_dispatched() {
        let window = DispatchWindow::default();
        let at = Instant::now();
        let ours = |tagged, injected, at| howl_input(tagged, injected, || window.covers(at));
        // Outside a dispatch: the On-Screen Keyboard or a remote tool is the user.
        assert!(!ours(false, true, at));
        assert!(!ours(false, false, at), "hardware is the user");
        assert!(ours(true, true, at), "the action layer's tag is Howl");
        window.begin(at);
        // A UI Automation provider's keys and clicks for Howl's Invoke.
        assert!(ours(false, true, at + DISPATCH_LIMIT / 2));
        assert!(
            !ours(false, true, at + DISPATCH_LIMIT),
            "a step that never ends stops covering"
        );
        assert!(!ours(false, false, at), "hardware still is the user");
        window.end(at);
        assert!(
            ours(false, true, at + DISPATCH_SETTLE / 2),
            "still settling"
        );
        assert!(!ours(false, true, at + DISPATCH_SETTLE));
        assert!(!ours(false, false, at + DISPATCH_SETTLE / 2));
        window.end(at + Duration::from_secs(9));
        assert!(
            !ours(false, true, at + Duration::from_secs(9)),
            "a step end without a dispatch opens nothing"
        );
        window.begin(at);
        window.end(at + DISPATCH_LIMIT + DISPATCH_SETTLE);
        for late in [DISPATCH_LIMIT, DISPATCH_LIMIT + DISPATCH_SETTLE / 2] {
            assert!(
                !ours(false, true, at + late),
                "a late step end does not reopen the window"
            );
        }
        window.begin(at);
        window.end(at + DISPATCH_LIMIT - DISPATCH_SETTLE / 2);
        assert!(ours(false, true, at + DISPATCH_LIMIT - DISPATCH_SETTLE / 4));
        assert!(
            !ours(false, true, at + DISPATCH_LIMIT),
            "settling never runs past the limit"
        );
        window.begin(at);
        window.clear();
        assert!(!ours(false, true, at), "the command ended");
    }

    #[test]
    fn a_caller_that_never_ends_its_steps_does_not_keep_the_window_open() {
        let (controls, path) = controls("planner-like");
        let outline_ended_dispatching = std::cell::Cell::new(true);
        let stopped = || {
            outline_ended_dispatching.set(controls.dispatch.covers(Instant::now()));
            false
        };
        let mut presenter = GuardedPresenter {
            show: &|_| {},
            stopped: &stopped,
            controls: &controls,
            dwell: DISPATCH_SETTLE + DWELL,
            poll: POLL,
            preview: None,
        };
        let preview = Preview {
            text: "Opening Notepad".into(),
            bounds: None,
            approved: false,
        };
        assert_eq!(presenter.about_to_act(&preview), Proceed::Act);
        assert!(controls.dispatch.covers(Instant::now()));
        assert_eq!(presenter.about_to_act(&preview), Proceed::Act);
        assert!(
            !outline_ended_dispatching.get(),
            "the next outline closes the last dispatch"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_touch_or_pen_tap_is_the_user_s_hand_even_while_howl_dispatches() {
        assert!(from_pen_or_touch(0xFF51_5700));
        assert!(
            from_pen_or_touch(0xFF51_5780),
            "touch, with the low byte set"
        );
        assert!(!from_pen_or_touch(0));
        assert!(!from_pen_or_touch(howlpc::actions::SYNTHETIC_INPUT_TAG));
        assert!(!from_pen_or_touch(0x7F51_5700));
        let window = DispatchWindow::default();
        window.begin(Instant::now());
        let injected = |extra| !from_pen_or_touch(extra);
        assert!(
            !howl_input(false, injected(0xFF51_5780), || window
                .covers(Instant::now())),
            "a tap during an action pauses it"
        );
        assert!(howl_input(false, injected(0), || window.covers(Instant::now())));
    }

    #[test]
    fn a_hands_off_multi_step_instruction_never_reads_its_own_dispatch_as_a_touch() {
        struct Provider<'a> {
            inner: FixtureExecutor,
            controls: &'a TaskControls,
            watch: &'a RefCell<InputWatch>,
            acted: Acted,
            outline_ended_dispatching: &'a std::cell::Cell<bool>,
            outlines: &'a RefCell<Vec<bool>>,
        }
        impl ActionExecutor for Provider<'_> {
            fn execute(&mut self, action: &Action, route: Route) -> Result<Receipt, ActionError> {
                self.acted.borrow_mut().push(action.operation.clone());
                self.outlines
                    .borrow_mut()
                    .push(self.outline_ended_dispatching.get());
                // The provider carries out the action with untagged injected keys.
                let ours = howl_input(false, true, || {
                    self.controls.dispatch.covers(Instant::now())
                });
                if self
                    .watch
                    .borrow_mut()
                    .touched(Input::KeyDown(0x0D), 5_000, ours)
                {
                    self.controls.pause.touched();
                }
                self.inner.execute(action, route)
            }
        }
        let (controls, path) = controls("dispatch");
        controls.pause.arm();
        let watch = RefCell::new(InputWatch::new(0, Some((10, 10))));
        let outline_ended_dispatching = std::cell::Cell::new(true);
        let outlines = RefCell::new(Vec::new());
        let snapshot = form();
        let acted = Acted::default();
        let mut reader = FixtureUi::new(snapshot.clone(), []);
        let mut events = FixtureUi::new(snapshot.clone(), []);
        let mut actions = Provider {
            inner: FixtureExecutor::new(snapshot, events.event_sink()),
            controls: &controls,
            watch: &watch,
            acted: acted.clone(),
            outline_ended_dispatching: &outline_ended_dispatching,
            outlines: &outlines,
        };
        let mut scope = SplitScope {
            reader: &mut reader,
            events: &mut events,
            actions: &mut actions,
        };
        let started = Instant::now();
        let stopped = || {
            outline_ended_dispatching.set(controls.dispatch.covers(Instant::now()));
            started.elapsed() > Duration::from_secs(5)
        };
        let mut presenter = GuardedPresenter {
            show: &|_| {},
            stopped: &stopped,
            controls: &controls,
            dwell: DISPATCH_SETTLE + DWELL,
            poll: POLL,
            preview: None,
        };
        let result = execute_command_in_window(
            &mut scope,
            &mut presenter,
            "click save and type report.txt into file name",
            false,
            None,
            None,
            None,
            Duration::from_millis(50),
        );
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(
            *acted.borrow(),
            vec![Operation::Invoke, Operation::SetValue("report.txt".into())]
        );
        assert!(!controls.pause.is_paused(), "Howl paused itself");
        // By the end of each outline, other programs' injected input pauses again.
        assert_eq!(*outlines.borrow(), vec![false, false]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_first_pointer_position_is_the_anchor_when_the_cursor_was_unknown() {
        let mut watch = InputWatch::new(0, None);
        assert!(!watch.touched(Input::MouseMove { x: 500, y: 500 }, 5_000, false));
        assert!(watch.touched(Input::MouseMove { x: 500, y: 520 }, 5_010, false));
        let mut wrapped = InputWatch::new(u32::MAX - 100, None);
        assert!(!wrapped.touched(Input::KeyDown(0x41), 100, false));
        assert!(wrapped.touched(Input::KeyDown(0x41), 400, false));
    }

    #[test]
    fn the_click_on_continue_does_not_pause_again_but_a_touch_before_the_action_does() {
        assert!(u128::from(RESUME_GRACE_MS) < PREVIEW_DWELL.as_millis() / 2);
        let mut watch = InputWatch::after_continue(10_000, Some((700, 900)));
        assert!(!watch.touched(Input::MouseButton, 10_050, false));
        assert!(!watch.touched(Input::MouseMove { x: 740, y: 870 }, 10_200, false));
        assert!(!watch.touched(Input::MouseMove { x: 742, y: 870 }, 10_500, false));
        // The re-shown action runs at about +1000 ms; each of these comes before it.
        for (input, at) in [
            (Input::KeyDown(0x41), 10_800),
            (Input::MouseButton, 10_900),
            (Input::Wheel, 10_600),
        ] {
            assert!(watch.clone().touched(input, at, false), "{input:?} at {at}");
        }
        assert!(watch.touched(Input::MouseMove { x: 742, y: 900 }, 11_000, false));
    }

    #[test]
    fn a_stop_from_anywhere_stops_the_request_last_started() {
        let controls = TaskControls::new(ActivityLog::new(None));
        controls.active.store(4, Ordering::SeqCst);
        assert!(!controls.is_stopped(4));
        controls.request_stop();
        assert!(controls.is_stopped(3) && controls.is_stopped(4));
        assert!(!controls.is_stopped(5), "a later request is not stopped");
    }

    #[test]
    fn keys_and_buttons_howl_pressed_are_released_newest_first() {
        let mut held = HeldInputs::default();
        held.observe(Held::Key(0x11), true, true);
        held.observe(Held::Button(MouseButton::Left), true, true);
        held.observe(Held::Key(0x10), true, false);
        held.observe(Held::Key(0x41), true, true);
        held.observe(Held::Key(0x41), false, true);
        assert_eq!(
            held.take(),
            vec![Held::Button(MouseButton::Left), Held::Key(0x11)]
        );
        assert!(held.take().is_empty());
        held.observe(Held::Key(0x11), true, true);
        held.observe(Held::Key(0x11), false, false);
        assert!(held.take().is_empty(), "the user let go of it");
    }

    #[test]
    fn a_confirmation_never_approves_on_its_own() {
        let limit = CONFIRM_TIMEOUT;
        assert_eq!(
            timed_answer(true, Duration::from_secs(3), limit),
            Answer::Approved
        );
        assert_eq!(
            timed_answer(false, Duration::from_secs(3), limit),
            Answer::Declined
        );
        assert_eq!(timed_answer(false, limit, limit), Answer::TimedOut);
        assert_eq!(
            timed_answer(true, limit + Duration::from_millis(1), limit),
            Answer::TimedOut,
            "OK clicked after the time ran out is still no"
        );
        assert_eq!(seconds_left(Duration::ZERO, limit), 30);
        assert_eq!(seconds_left(Duration::from_millis(29_001), limit), 1);
        assert_eq!(seconds_left(limit, limit), 0);
        assert_eq!(
            confirm_caption(7),
            "Howl · Confirm action · 7 s left, then Cancel"
        );
        assert!(confirm_note(limit).contains("30 seconds"));
    }

    #[test]
    fn a_stopped_request_opens_no_question_and_an_ok_after_stop_is_no() {
        let controls = TaskControls::new(ActivityLog::new(None));
        controls.active.store(2, Ordering::SeqCst);
        let stop = controls.stop_check(2);

        let shown = std::cell::Cell::new(false);
        let answer = ask_timed(
            &stop,
            CONFIRM_TIMEOUT,
            || {
                shown.set(true);
                controls.request_stop();
                (true, Duration::from_secs(1))
            },
            || panic!("OK needs no settling"),
        );
        assert!(shown.get());
        assert_eq!(answer, Answer::Stopped, "OK pressed as Stop closed the box");

        let shown = std::cell::Cell::new(false);
        let answer = ask_timed(
            &stop,
            CONFIRM_TIMEOUT,
            || {
                shown.set(true);
                (true, Duration::from_secs(1))
            },
            || {},
        );
        assert_eq!(answer, Answer::Stopped);
        assert!(!shown.get(), "a stopped request never opens a question");

        let later = controls.stop_check(3);
        let answer = ask_timed(
            &later,
            CONFIRM_TIMEOUT,
            || (true, Duration::from_secs(1)),
            || {},
        );
        assert_eq!(answer, Answer::Approved, "a later request is not stopped");
    }

    #[test]
    fn esc_twice_on_a_step_question_is_stop_not_a_no() {
        let controls = TaskControls::new(ActivityLog::new(None));
        controls.active.store(2, Ordering::SeqCst);
        let stop = controls.stop_check(2);
        // The first Esc closes the box as Cancel; the second lands while it settles.
        let answer = ask_timed(
            &stop,
            CONFIRM_TIMEOUT,
            || (false, Duration::from_millis(300)),
            || controls.request_stop(),
        );
        assert_eq!(answer, Answer::Stopped);

        let later = controls.stop_check(3);
        let settled = std::cell::Cell::new(false);
        let answer = ask_timed(
            &later,
            CONFIRM_TIMEOUT,
            || (false, Duration::from_millis(300)),
            || settled.set(true),
        );
        assert!(settled.get());
        assert_eq!(
            answer,
            Answer::Declined,
            "Cancel with no Stop is still a no"
        );
    }

    #[test]
    fn the_stop_bar_stays_in_the_work_area() {
        assert_eq!(bar_origin([0, 0, 1920, 1040], (320, 44), 12), (1588, 984));
        assert_eq!(bar_origin([-1280, 0, 0, 1000], (320, 44), 12), (-332, 944));
        assert_eq!(bar_origin([0, 0, 200, 30], (320, 44), 12), (0, 0));
    }

    // The tray's shared instruction path, with the guarded presenter in front of a live-like
    // window: stopping or pausing cancels before anything runs, and each step is logged.

    type Acted = Rc<RefCell<Vec<Operation>>>;

    struct LiveLike {
        inner: FixtureExecutor,
        acted: Acted,
    }

    impl ActionExecutor for LiveLike {
        fn execute(&mut self, action: &Action, route: Route) -> Result<Receipt, ActionError> {
            self.acted.borrow_mut().push(action.operation.clone());
            self.inner.execute(action, route)
        }
    }

    fn form() -> Snapshot {
        let element = |id, role, name: &str| Element {
            reference: ElementRef { snapshot: 1, id },
            role,
            name: name.into(),
        };
        Snapshot {
            version: 1,
            quality: TreeQuality::Usable,
            elements: vec![
                element(1, Role::Button, "Save"),
                element(2, Role::Edit, "File name"),
                element(3, Role::Button, "Delete draft"),
            ],
        }
    }

    fn controls(name: &str) -> (TaskControls, std::path::PathBuf) {
        let path = std::env::temp_dir()
            .join(format!(
                "howlpc-safety-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| since.as_nanos())
            ))
            .join("activity.log");
        (
            TaskControls::new(ActivityLog::new(Some(path.clone()))),
            path,
        )
    }

    fn run(
        controls: &TaskControls,
        command: &str,
        approved: Option<&ConfirmationDetail>,
        stopped: &dyn Fn() -> bool,
    ) -> (StepResult, Vec<Operation>) {
        let snapshot = form();
        let acted = Acted::default();
        let mut reader = FixtureUi::new(snapshot.clone(), []);
        let mut events = FixtureUi::new(snapshot.clone(), []);
        let mut actions = LiveLike {
            inner: FixtureExecutor::new(snapshot, events.event_sink()),
            acted: acted.clone(),
        };
        let mut scope = SplitScope {
            reader: &mut reader,
            events: &mut events,
            actions: &mut actions,
        };
        let mut presenter = GuardedPresenter {
            show: &|_| {},
            stopped,
            controls,
            dwell: DWELL,
            poll: POLL,
            preview: None,
        };
        let timeout = Duration::from_millis(50);
        let result = match approved {
            Some(confirmed) => {
                execute_approved_in_window(&mut scope, &mut presenter, confirmed, None, timeout)
            }
            None => execute_command_in_window(
                &mut scope,
                &mut presenter,
                command,
                false,
                None,
                None,
                None,
                timeout,
            ),
        };
        let acted = acted.borrow().clone();
        (result, acted)
    }

    #[test]
    fn stop_while_paused_ends_the_instruction_before_its_next_action() {
        let (controls, path) = controls("stop");
        controls.pause.arm();
        controls.pause.touched();
        let started = Instant::now();
        let stopped = || started.elapsed() >= Duration::from_millis(20);
        let (result, acted) = run(
            &controls,
            "click save and click delete draft",
            None,
            &stopped,
        );
        assert_eq!(result.outcome, StepOutcome::Stopped);
        assert!(acted.is_empty(), "nothing ran: {acted:?}");
        assert!(!result.executed_any);
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(log.contains("instruction: click save | control: Save | action: click | result: stopped before acting"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn continue_after_a_pause_runs_the_action_and_logs_it() {
        let (controls, path) = controls("continue");
        let controls = Arc::new(controls);
        controls.pause.arm();
        controls.pause.touched();
        let resumer = {
            let controls = controls.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(30));
                controls.pause.resume();
            })
        };
        let (result, acted) = run(&controls, "type report.txt into file name", None, &|| false);
        resumer.join().unwrap();
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(acted, vec![Operation::SetValue("report.txt".into())]);
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(
            log.contains("type [typed text hidden] into file name"),
            "{log}"
        );
        assert!(!log.contains("report.txt"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A step whose caller already named its control, as the planner does from the
    /// user's own words, is logged with that name and no other.
    #[test]
    fn a_step_named_by_its_caller_is_logged_with_that_control_name() {
        let (controls, path) = controls("naming");
        let before = form();
        let target = before.elements.first().cloned();
        let report = howlpc::core::contract::Report {
            outcome: StepOutcome::Completed(Verification::Verified),
            before,
            target,
            operation: Some(Operation::Invoke),
            gesture: None,
            impact: None,
            bounds: None,
            approved: false,
            suggested: false,
            dialog: None,
            menu_opened: false,
        };
        let mut presenter = GuardedPresenter {
            show: &|_| {},
            stopped: &|| false,
            controls: &controls,
            dwell: DWELL,
            poll: POLL,
            preview: None,
        };
        presenter.step_done_naming("Click control (other) in a window", &report, "control");
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(
            log.contains("instruction: Click control (other) in a window | control: control | action: click | result: done"),
            "{log}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    // Preview: every action waits for the user's Go or Skip before anything is dispatched.

    type Dispatched = Arc<std::sync::Mutex<Vec<Operation>>>;

    struct Counted {
        inner: FixtureExecutor,
        dispatched: Dispatched,
    }

    impl ActionExecutor for Counted {
        fn execute(&mut self, action: &Action, route: Route) -> Result<Receipt, ActionError> {
            self.dispatched
                .lock()
                .unwrap()
                .push(action.operation.clone());
            self.inner.execute(action, route)
        }
    }

    /// Run `command` in preview on the form. A second thread plays the user: at each step
    /// that waits for an answer it notes what was dispatched so far, then gives the next
    /// pick (`true` is Go, `false` Skip); with no pick left it presses Stop.
    fn run_in_preview(
        controls: &Arc<TaskControls>,
        command: &str,
        approved: Option<&ConfirmationDetail>,
        picks: Vec<bool>,
    ) -> (StepResult, Vec<Operation>, Vec<Vec<Operation>>) {
        let timeout = Duration::from_millis(50);
        run_in_preview_with(controls, form(), picks, |scope, presenter| match approved {
            Some(confirmed) => {
                execute_approved_in_window(scope, presenter, confirmed, None, timeout)
            }
            None => execute_command_in_window(
                scope, presenter, command, false, None, None, None, timeout,
            ),
        })
    }

    /// As [`run_in_preview`], with `run` choosing how the instruction is run.
    fn run_in_preview_with(
        controls: &Arc<TaskControls>,
        snapshot: Snapshot,
        picks: Vec<bool>,
        run: impl FnOnce(&mut dyn Scope, &mut dyn Presenter) -> StepResult,
    ) -> (StepResult, Vec<Operation>, Vec<Vec<Operation>>) {
        let dispatched = Dispatched::default();
        let stop = Arc::new(AtomicBool::new(false));
        let user = {
            let (controls, dispatched, stop) = (controls.clone(), dispatched.clone(), stop.clone());
            thread::spawn(move || {
                let mut seen = Vec::new();
                let mut picks = picks.into_iter();
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
                    if controls.step.is_waiting() {
                        seen.push(dispatched.lock().unwrap().clone());
                        match picks.next() {
                            Some(go) => assert!(controls.step.answer(go)),
                            None => stop.store(true, Ordering::SeqCst),
                        }
                    }
                    thread::sleep(POLL);
                }
                seen
            })
        };
        let mut reader = FixtureUi::new(snapshot.clone(), []);
        let mut events = FixtureUi::new(snapshot.clone(), []);
        let mut actions = Counted {
            inner: FixtureExecutor::new(snapshot, events.event_sink()),
            dispatched: dispatched.clone(),
        };
        let mut scope = SplitScope {
            reader: &mut reader,
            events: &mut events,
            actions: &mut actions,
        };
        let stopped = || stop.load(Ordering::SeqCst);
        let mut presenter = GuardedPresenter {
            show: &|_| {},
            stopped: &stopped,
            controls,
            dwell: DWELL,
            poll: POLL,
            preview: Some(Duration::from_secs(5)),
        };
        let result = run(&mut scope, &mut presenter);
        stop.store(true, Ordering::SeqCst);
        let seen = user.join().unwrap();
        let dispatched = dispatched.lock().unwrap().clone();
        (result, dispatched, seen)
    }

    #[test]
    fn in_preview_nothing_is_dispatched_until_go() {
        let (controls, path) = controls("preview-go");
        let controls = Arc::new(controls);
        let (result, dispatched, seen) = run_in_preview(
            &controls,
            "click save and type report.txt into file name",
            None,
            vec![true, true],
        );
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(
            seen,
            vec![vec![], vec![Operation::Invoke]],
            "each step waited with nothing of it dispatched"
        );
        assert_eq!(
            dispatched,
            vec![Operation::Invoke, Operation::SetValue("report.txt".into())]
        );
        let log = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            log.matches("action: preview | result: Go by you").count(),
            2,
            "{log}"
        );
        assert!(
            log.contains("instruction: click save | control: Save | action: click | result: done")
        );
        assert!(!log.contains("report.txt"), "{log}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn skip_in_preview_leaves_the_step_out_and_goes_on_with_the_next() {
        let (controls, path) = controls("preview-skip");
        let controls = Arc::new(controls);
        let (result, dispatched, seen) = run_in_preview(
            &controls,
            "click save and type report.txt into file name",
            None,
            vec![false, true],
        );
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(seen, vec![vec![], vec![]]);
        assert_eq!(dispatched, vec![Operation::SetValue("report.txt".into())]);
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(
            log.contains("instruction: click save | control: Save | action: click | result: skipped by you in preview, nothing was run"),
            "{log}"
        );
        assert!(
            log.contains("type [typed text hidden] into file name"),
            "{log}"
        );
        assert!(!log.contains("report.txt"), "{log}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_skipped_clause_is_not_offered_again_or_handed_to_the_planner() {
        let (controls, _) = controls("preview-skip-retry");
        let controls = Arc::new(controls);
        let command = "click save and click export";
        let (result, dispatched, seen) =
            run_in_preview_with(&controls, form(), vec![false, false], |scope, presenter| {
                crate::planner::run_in_grammar(
                    scope,
                    presenter,
                    command,
                    false,
                    None,
                    Duration::from_millis(50),
                    &mut || {},
                )
            });
        assert_eq!(seen, vec![Vec::<Operation>::new()], "Save was offered once");
        assert!(dispatched.is_empty(), "{dispatched:?}");
        assert!(
            !crate::planner::takes_over(command, &result, None, false),
            "{result:?}"
        );
    }

    #[test]
    fn a_skip_after_go_says_the_earlier_step_ran() {
        let (controls, _) = controls("preview-go-skip");
        let controls = Arc::new(controls);
        let (result, dispatched, _) = run_in_preview(
            &controls,
            "click save and type report.txt into file name",
            None,
            vec![true, false],
        );
        assert_eq!(dispatched, vec![Operation::Invoke]);
        assert_eq!(result.outcome, StepOutcome::Skipped);
        assert!(result.executed_any);
        assert_eq!(result.message, "Skipped \"File name\". 1 earlier step ran.");
    }

    #[test]
    fn a_skip_counts_only_the_earlier_steps_that_ran() {
        let (controls, _) = controls("preview-mixed");
        let controls = Arc::new(controls);
        let (result, dispatched, _) = run_in_preview(
            &controls,
            "click save and click save and type report.txt into file name",
            None,
            vec![false, true, false],
        );
        assert_eq!(dispatched, vec![Operation::Invoke]);
        assert_eq!(result.outcome, StepOutcome::Skipped);
        assert!(result.executed_any);
        assert_eq!(result.message, "Skipped \"File name\". 1 earlier step ran.");
    }

    #[test]
    fn a_skip_after_a_safety_question_still_counts_the_step_that_ran_before_it() {
        let (controls, _) = controls("preview-approved-progress");
        let controls = Arc::new(controls);
        let (asked, dispatched, _) = run_in_preview(
            &controls,
            "click save and click delete draft",
            None,
            vec![true],
        );
        assert_eq!(dispatched, vec![Operation::Invoke]);
        assert_eq!(
            asked.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete)
        );
        let detail = asked.confirmation.expect("asks before deleting");
        let (result, dispatched, _) = run_in_preview(&controls, "", Some(&detail), vec![false]);
        assert!(dispatched.is_empty(), "{dispatched:?}");
        assert_eq!(result.outcome, StepOutcome::Skipped);
        assert!(result.executed_any);
        assert_eq!(
            result.message,
            "Skipped \"Delete draft\". 1 earlier step ran."
        );
    }

    #[test]
    fn a_skip_after_a_clarifying_question_still_counts_the_step_that_ran_before_it() {
        let (controls, _) = controls("preview-clarified-progress");
        let controls = Arc::new(controls);
        let mut window = form();
        for (id, name) in [(4, "Search docs"), (5, "Search web")] {
            window.elements.push(Element {
                reference: ElementRef { snapshot: 1, id },
                role: Role::Button,
                name: name.into(),
            });
        }
        let timeout = Duration::from_millis(50);
        let (asked, dispatched, _) =
            run_in_preview_with(&controls, window.clone(), vec![true], |scope, presenter| {
                execute_command_in_window(
                    scope,
                    presenter,
                    "click save and click search",
                    false,
                    None,
                    None,
                    None,
                    timeout,
                )
            });
        assert_eq!(dispatched, vec![Operation::Invoke]);
        assert_eq!(asked.outcome, StepOutcome::Ambiguous, "{asked:?}");
        let pending = asked.clarification.expect("asks which search");
        let (result, dispatched, _) =
            run_in_preview_with(&controls, window, vec![false], |scope, presenter| {
                execute_command_in_window(
                    scope,
                    presenter,
                    "web",
                    true,
                    Some(&pending),
                    None,
                    None,
                    timeout,
                )
            });
        assert!(dispatched.is_empty(), "{dispatched:?}");
        assert_eq!(result.outcome, StepOutcome::Skipped, "{result:?}");
        assert!(result.executed_any);
        assert_eq!(
            result.message,
            "Skipped \"Search web\". 1 earlier step ran."
        );
    }

    #[test]
    fn a_skip_of_every_step_says_nothing_was_run() {
        let (controls, _) = controls("preview-skip-all");
        let controls = Arc::new(controls);
        let (result, dispatched, _) = run_in_preview(
            &controls,
            "click save and type report.txt into file name",
            None,
            vec![false, false],
        );
        assert!(dispatched.is_empty());
        assert!(!result.executed_any);
        assert_eq!(result.message, "Skipped \"File name\". Nothing was run.");
    }

    #[test]
    fn skipping_an_approved_step_does_not_count_it_as_run() {
        let (controls, _) = controls("preview-approved-skip");
        let controls = Arc::new(controls);
        let (asked, _, _) = run_in_preview(
            &controls,
            "click delete draft and click delete draft",
            None,
            vec![],
        );
        let detail = asked.confirmation.expect("asks before deleting");
        let (result, dispatched, _) = run_in_preview(&controls, "", Some(&detail), vec![false]);
        assert!(dispatched.is_empty(), "{dispatched:?}");
        assert_eq!(
            result.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete)
        );
        assert!(!result.executed_any);
        assert_eq!(
            stopped_at_question("Delete draft", result.executed_any),
            "Stopped. Nothing was run."
        );
    }

    #[test]
    fn stop_in_preview_runs_nothing() {
        let (controls, path) = controls("preview-stop");
        let controls = Arc::new(controls);
        let (result, dispatched, seen) = run_in_preview(
            &controls,
            "click save and type report.txt into file name",
            None,
            vec![],
        );
        assert_eq!(result.outcome, StepOutcome::Stopped);
        assert_eq!(seen, vec![Vec::<Operation>::new()]);
        assert!(dispatched.is_empty(), "{dispatched:?}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_risky_step_in_preview_still_asks_first_and_runs_only_after_go() {
        let (controls, path) = controls("preview-risky");
        let controls = Arc::new(controls);
        let (asked, dispatched, seen) =
            run_in_preview(&controls, "click delete draft", None, vec![]);
        assert_eq!(
            asked.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete),
            "the safety question comes as before"
        );
        assert!(seen.is_empty() && dispatched.is_empty());
        let detail = asked.confirmation.expect("asks before deleting");
        let (approved, dispatched, seen) = run_in_preview(&controls, "", Some(&detail), vec![true]);
        assert_eq!(
            approved.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(
            seen,
            vec![Vec::<Operation>::new()],
            "the approved step waited for Go"
        );
        assert_eq!(dispatched, vec![Operation::Invoke]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_step_shown_in_preview_with_no_answer_stops_the_request() {
        let (controls, path) = controls("preview-silence");
        let gate = StepGate::default();
        let shown = AtomicBool::new(false);
        let answer = wait_for_go(
            &|| shown.store(true, Ordering::SeqCst),
            &|| false,
            &controls.pause,
            &gate,
            DWELL,
            POLL,
        );
        assert_eq!(answer, Proceed::Stop);
        assert!(shown.load(Ordering::SeqCst));
        assert!(
            !gate.answer(true),
            "a Go after the step stopped answers nothing"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_sensitive_step_is_logged_as_asked_and_its_approval_as_approved() {
        let (controls, path) = controls("approval");
        let (result, acted) = run(&controls, "click delete draft", None, &|| false);
        assert_eq!(
            result.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete)
        );
        assert!(acted.is_empty());
        let detail = result.confirmation.expect("asks before deleting");
        let (approved, acted) = run(&controls, "", Some(&detail), &|| false);
        assert_eq!(
            approved.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(acted, vec![Operation::Invoke]);
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(log.contains("result: waiting for your approval | approval: asked first (Delete)"));
        assert!(log.contains("result: done | approval: approved by you"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
