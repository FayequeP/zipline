//! Pointer gestures and menus: left, right and double click, drag from one control to
//! another, and opening a menu (menu bar, context menu, combo box) to choose an item.
//!
//! [`run`] is the trusted entry point. It assesses every control a gesture touches
//! exactly as a click on that control (the same `assess_resolved_target` and safety
//! gate as `Operation::Invoke`), including the menu item once the menu is open, and
//! only then lets the executor act. The menu item is assessed in its window, as a
//! button of that window would be. A menu item is chosen only when its name equals the
//! name the user gave; otherwise the menu is closed and nothing is chosen. An item that
//! pastes or types is refused when the control it would put text into is a password
//! field, and so is a drop onto one.

use super::{
    contract::{Action, ActionError, Operation},
    input::{InputStep, PlayError, Unplayed},
};
use crate::{
    commands::{drop_impact, normalize_name},
    safety::{
        assess_resolved_target,
        contract::{Decision, Impact, Proposal, SafetyGate},
        secret_field::{PasswordRefused, puts_text},
    },
    uia::contract::{Bounds, Element, ElementRef, Role, Snapshot, TreeQuality},
    verification::contract::Verification,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    Left,
    Right,
    Double,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuSource {
    /// A menu bar item, menu button or combo box: expanded with ExpandCollapse, or
    /// clicked.
    Opener(ElementRef),
    /// The context menu of a control: shown with UI Automation's ShowContextMenu, or a
    /// right click.
    ContextOf(ElementRef),
}

impl MenuSource {
    pub fn target(self) -> ElementRef {
        match self {
            Self::Opener(target) | Self::ContextOf(target) => target,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gesture {
    Click {
        target: ElementRef,
        click: Click,
    },
    Drag {
        from: ElementRef,
        to: ElementRef,
    },
    /// Drag a slider to a value: UI Automation's RangeValue sets it, with no pointer.
    /// `to` is a finite number as the user wrote it. `onto` is the control named
    /// exactly that number, if any: a target without RangeValue is dragged onto it.
    Slide {
        target: ElementRef,
        to: String,
        onto: Option<ElementRef>,
    },
    OpenMenu(MenuSource),
    /// Open a menu and choose the item with exactly this name.
    Choose {
        menu: MenuSource,
        item: String,
    },
}

impl Gesture {
    /// The controls of the window snapshot this gesture acts on. Each is assessed as a
    /// click; a menu item is assessed separately once the menu is open.
    pub fn touched(&self) -> Vec<ElementRef> {
        match self {
            Self::Click { target, .. } => vec![*target],
            Self::Slide { target, onto, .. } => std::iter::once(*target).chain(*onto).collect(),
            Self::Drag { from, to } => vec![*from, *to],
            Self::OpenMenu(menu) | Self::Choose { menu, .. } => vec![menu.target()],
        }
    }
}

impl Gesture {
    /// What is happening to `target`, for an outline hint: "Right-clicking \"Notes\"".
    pub fn doing(&self, target: &str) -> String {
        match self {
            Self::Click {
                click: Click::Left, ..
            } => format!("Clicking \"{target}\""),
            Self::Click {
                click: Click::Right,
                ..
            } => format!("Right-clicking \"{target}\""),
            Self::Click {
                click: Click::Double,
                ..
            } => format!("Double-clicking \"{target}\""),
            Self::Drag { .. } => format!("Dragging with \"{target}\""),
            Self::Slide { to, .. } => format!("Dragging \"{target}\" to {to}"),
            Self::OpenMenu(_) => format!("Opening \"{target}\""),
            Self::Choose { item, .. } if crate::commands::same_name(item, target) => {
                format!("Choosing \"{target}\"")
            }
            Self::Choose { item, .. } => format!("Opening \"{target}\" to choose \"{item}\""),
        }
    }

    /// What was done, for a result hint: "Done: right-clicked \"Notes\"."
    pub fn done(&self, target: &str) -> String {
        match self {
            Self::Click {
                click: Click::Left, ..
            } => format!("Done: clicked \"{target}\"."),
            Self::Click {
                click: Click::Right,
                ..
            } => format!("Done: right-clicked \"{target}\"."),
            Self::Click {
                click: Click::Double,
                ..
            } => format!("Done: double-clicked \"{target}\"."),
            Self::Drag { .. } => format!("Done: dragged \"{target}\"."),
            Self::Slide { to, .. } => format!("Done: \"{target}\" is at {to}."),
            Self::OpenMenu(_) => format!("Done: opened \"{target}\"."),
            Self::Choose { item, .. } => format!("Done: chose \"{item}\"."),
        }
    }
}

/// A gesture in words for a log, a terminal or a confirmation question: what it does
/// and every control it touches, by name. A gesture types nothing, so there is no text
/// to leave out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GestureWords {
    /// "click", "right-click", "double-click", "drag", "open menu", "open context menu",
    /// "choose from menu" or "choose from context menu".
    pub action: &'static str,
    /// "Notes", "Report.txt onto Archive" or "File > Save as".
    pub controls: String,
    /// `Drag "Report.txt" onto "Archive"` or `Choose "Save as" from the "File" menu`.
    pub sentence: String,
}

impl Gesture {
    /// The gesture in words, naming its controls from `snapshot`, the snapshot it was
    /// resolved against.
    pub fn words(&self, snapshot: &Snapshot) -> GestureWords {
        let name = |target: ElementRef| {
            snapshot
                .elements
                .iter()
                .find(|element| element.reference == target)
                .map_or_else(
                    || "?".to_string(),
                    |element| element.name.trim().to_string(),
                )
        };
        let (action, controls, sentence) = match self {
            Self::Click { target, click } => {
                let target = name(*target);
                let (action, verb) = match click {
                    Click::Left => ("click", "Click"),
                    Click::Right => ("right-click", "Right-click"),
                    Click::Double => ("double-click", "Double-click"),
                };
                (action, target.clone(), format!("{verb} \"{target}\""))
            }
            Self::Drag { from, to } => {
                let (from, to) = (name(*from), name(*to));
                (
                    "drag",
                    format!("{from} onto {to}"),
                    format!("Drag \"{from}\" onto \"{to}\""),
                )
            }
            Self::Slide { target, to, .. } => {
                let target = name(*target);
                (
                    "drag",
                    format!("{target} to {to}"),
                    format!("Drag \"{target}\" to {to}"),
                )
            }
            Self::OpenMenu(MenuSource::Opener(opener)) => {
                let opener = name(*opener);
                (
                    "open menu",
                    opener.clone(),
                    format!("Open the \"{opener}\" menu"),
                )
            }
            Self::OpenMenu(MenuSource::ContextOf(target)) => {
                let target = name(*target);
                (
                    "open context menu",
                    target.clone(),
                    format!("Open the context menu of \"{target}\""),
                )
            }
            Self::Choose {
                menu: MenuSource::Opener(opener),
                item,
            } => {
                let opener = name(*opener);
                (
                    "choose from menu",
                    format!("{opener} > {item}"),
                    format!("Choose \"{item}\" from the \"{opener}\" menu"),
                )
            }
            Self::Choose {
                menu: MenuSource::ContextOf(target),
                item,
            } => {
                let target = name(*target);
                (
                    "choose from context menu",
                    format!("{target} > {item}"),
                    format!("Choose \"{item}\" from the context menu of \"{target}\""),
                )
            }
        };
        GestureWords {
            action,
            controls,
            sentence,
        }
    }
}

/// How the executor carried the gesture out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Invoke,
    ExpandCollapse,
    SelectionItem,
    ShowContextMenu,
    /// Synthesized mouse or keyboard input under a foreground lease.
    Input,
    RangeValue,
    /// Nothing: the list's items were already on screen.
    AlreadyShown,
}

/// The change in the UI that shows the gesture took effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// The target's window changed: its title or text, a window of its process opened
    /// or closed, or the foreground moved.
    WindowChanged,
    /// A menu or drop-down list with at least one item is open.
    MenuOpened,
    /// The menu closed and the choice took effect: a combo box shows the item, or the
    /// window changed.
    ItemChosen,
    /// A slider reads back the value it was set to.
    ValueSet,
    /// The drop took effect: the dragged control left its place (see
    /// [`left_its_place`]), or a drop that copies put a control named like it in the
    /// drop target.
    Dropped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GestureReport {
    pub method: Method,
    pub expected: Effect,
    /// Whether the expected effect was seen before the check timed out.
    pub observed: bool,
}

impl GestureReport {
    /// `Verified` when the expected effect was seen; `Unknown` means not confirmed.
    pub fn verification(&self) -> Verification {
        if self.observed {
            Verification::Verified
        } else {
            Verification::Unknown
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenedMenu {
    /// The open menu's items, as a snapshot of their own. Its references replace the
    /// window snapshot's.
    pub items: Snapshot,
    pub report: GestureReport,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GestureError {
    StaleTarget,
    Unavailable,
    /// The user asked Howl to stop. Held input was released.
    Stopped,
    /// The input did not finish in time. Held input was released.
    TimedOut,
    /// A key or mouse button could not be released. No more input is sent until it is.
    InputStuck,
    /// The drag ran, but no drop was seen to take effect, or a slider did not read back
    /// its new value.
    NothingMoved,
    /// The system took some of the input before the gesture failed, so it may have acted.
    Interrupted,
}

impl From<ActionError> for GestureError {
    fn from(error: ActionError) -> Self {
        match error {
            ActionError::StaleTarget => Self::StaleTarget,
            ActionError::Unavailable => Self::Unavailable,
            // Nothing was sent, and a gesture never types.
            ActionError::NoFocusSafeWay => Self::Unavailable,
            ActionError::Interrupted => Self::Interrupted,
        }
    }
}

impl From<Unplayed> for GestureError {
    fn from(unplayed: Unplayed) -> Self {
        match unplayed.error {
            PlayError::Stopped => Self::Stopped,
            _ if unplayed.sent => Self::Interrupted,
            PlayError::TimedOut => Self::TimedOut,
            PlayError::Rejected => Self::Unavailable,
            PlayError::StillHeld => Self::InputStuck,
        }
    }
}

/// Carries out gestures. Implementations release every key and button they hold before
/// returning, on every path, and check `stop` while input is held.
pub trait GestureExecutor {
    /// True only for an executor with no effects outside an in-memory fixture.
    fn is_simulated(&self) -> bool {
        false
    }

    fn click(
        &mut self,
        target: ElementRef,
        click: Click,
        stop: &dyn Fn() -> bool,
    ) -> Result<GestureReport, GestureError>;

    fn drag(
        &mut self,
        from: ElementRef,
        to: ElementRef,
        stop: &dyn Fn() -> bool,
    ) -> Result<GestureReport, GestureError>;

    /// Set a slider to `value` through UI Automation's RangeValue pattern, never with
    /// the pointer. `Unavailable` when the control has no such pattern, is read-only, or
    /// `value` is outside its range.
    fn slide(&mut self, target: ElementRef, value: f64) -> Result<GestureReport, GestureError>;

    /// Whether `target` can be set to a value through RangeValue: it has the pattern and
    /// is not read-only.
    fn slides(&mut self, target: ElementRef) -> bool;

    fn open_menu(
        &mut self,
        menu: MenuSource,
        stop: &dyn Fn() -> bool,
    ) -> Result<OpenedMenu, GestureError>;

    /// Choose one item of the menu `open_menu` returned.
    fn choose(
        &mut self,
        item: ElementRef,
        stop: &dyn Fn() -> bool,
    ) -> Result<GestureReport, GestureError>;

    /// Close the open menu without choosing anything. Does nothing when none is open.
    fn close_menu(&mut self);

    /// UI Automation's `IsPassword` for a control of the window snapshot, or for the
    /// control with keyboard focus. `None` when it cannot be read.
    fn is_password(&mut self, field: Field) -> Option<bool>;

    /// Where an element of the latest snapshot (or open menu) is on screen.
    fn bounds(&mut self, _element: ElementRef) -> Option<Bounds> {
        None
    }

    /// Whether the gesture may bring its window to the front and send input there.
    /// When not, only UI Automation patterns are used, and a gesture that needs input
    /// (a drag, a click with no pattern) fails as `Unavailable`.
    fn allow_foreground(&mut self, _allowed: bool) {}

    /// Focus-following on for a gesture that may take the foreground, off again when
    /// the guard drops; `None` when the executor has no UI Automation to tell.
    // The guard is crate-internal: the trait is only implemented inside this crate.
    #[cfg(windows)]
    #[allow(private_interfaces)]
    fn foreground_focus(&mut self) -> Option<crate::uia::native::ForegroundFocus> {
        None
    }

    /// The element UI Automation finds at a screen point (physical pixels) of this
    /// window, read now; `None` when there is none or it cannot be read.
    fn found_at(&mut self, _point: (i32, i32)) -> Option<Found> {
        None
    }

    /// The identity of a control of the latest snapshot, as UI Automation gives it,
    /// when the executor can read it.
    fn identity(&mut self, _element: ElementRef) -> Option<Vec<i32>> {
        None
    }

    /// This window's controls, read again now, when the executor can read them: a
    /// gesture that waited for the user can then judge its controls as they are.
    fn screen(&mut self) -> Option<Snapshot> {
        None
    }

    /// Play pointer `steps` at screen points (physical pixels) under a foreground
    /// lease, with `cancel` sent if they end early while a button is down. Refused with
    /// nothing sent unless every one of `points` lies in this window and nothing
    /// covers it once the window is in front.
    fn play_at(
        &mut self,
        _points: &[(i32, i32)],
        _steps: &[InputStep],
        _cancel: &[InputStep],
        _stop: &dyn Fn() -> bool,
    ) -> Result<(), GestureError> {
        Err(GestureError::Unavailable)
    }
}

/// What UI Automation finds at a point of a window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub name: String,
    pub role: Role,
    /// UI Automation's runtime id, when it can be read.
    pub identity: Option<Vec<i32>>,
    /// `IsPassword`, when it can be read.
    pub password: Option<bool>,
    /// A real click target whose name says what a click on it does: a button, menu
    /// item, link, check box, radio button, tab, split button or combo box, or a list,
    /// tree or grid item that can be invoked or selected. Anything else, such as text,
    /// a list, a toolbar, a pane or a custom element, may have anything painted on it.
    pub click_target: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Control(ElementRef),
    Focused,
    /// The control that had focus when [`Field::Focused`] was last read, read again
    /// now. An open menu takes focus, so this is how its paste or typing item's
    /// receiver is read just before the item is chosen.
    Receiver,
    /// The control whose context menu is open, read again. Opening a menu reads the
    /// window anew, so the control's reference from before the menu opened is stale.
    MenuControl,
}

/// Why a gesture did not run to the end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GestureStop {
    /// The safety policy refuses a control the gesture touches.
    Blocked,
    /// A control asked for confirmation and the user said no.
    Declined(Impact),
    /// The open menu has no item with the name the user gave. Nothing was chosen.
    NoSuchItem {
        offered: Vec<String>,
    },
    /// Several items of the open menu have that name. Nothing was chosen.
    AmbiguousItem,
    /// The gesture would paste, type or drop into a password field, or into a control
    /// that cannot be shown not to be one.
    PasswordField(PasswordRefused),
    Failed(GestureError),
}

impl From<GestureError> for GestureStop {
    fn from(error: GestureError) -> Self {
        Self::Failed(error)
    }
}

/// The user's side of a gesture: questions, the outline before each act, and the stop.
pub trait GestureOperator {
    /// The policy wants `target` confirmed before `what` runs. Return `true` only when
    /// the user approved it.
    fn confirm(
        &mut self,
        target: &Element,
        impact: Impact,
        what: &str,
        bounds: Option<Bounds>,
    ) -> bool;

    /// Outline `target` before the executor acts on it. Return `false` to stop.
    fn about_to_act(&mut self, _target: &Element, _what: &str, _bounds: Option<Bounds>) -> bool {
        true
    }

    /// The user asked to stop. Checked before each act and while input is held.
    fn stopped(&self) -> bool {
        false
    }

    /// The command is paused because the user touched the mouse or keyboard. A drag in
    /// progress takes this as a stop and cancels; before an act, the outline waits it out.
    fn paused(&self) -> bool {
        false
    }

    /// The ends of a drag were outlined and the user may have waited there: judge them
    /// again on the screen as it is now, read through `executor`. `Ok(None)` keeps the
    /// planned controls, `Ok(Some(ends))` runs the drag on the current ones, and `Err`
    /// stops it.
    fn recheck_ends(
        &mut self,
        _executor: &mut dyn GestureExecutor,
        _ends: &[ElementRef],
    ) -> Result<Option<Vec<ElementRef>>, GestureStop> {
        Ok(None)
    }
}

/// What trusted code supplies to run a gesture.
pub struct Guard<'a> {
    pub gate: &'a dyn SafetyGate,
    /// Passed to `assess_resolved_target` as for a click.
    pub require_confirmation: bool,
    pub operator: &'a mut dyn GestureOperator,
}

pub fn run(
    executor: &mut dyn GestureExecutor,
    snapshot: &Snapshot,
    gesture: &Gesture,
    guard: Guard,
) -> Result<GestureReport, GestureStop> {
    let mut guard = guard;
    match gesture {
        Gesture::Click { target, click } => {
            let what = match click {
                Click::Left => "click",
                Click::Right => "right-click",
                Click::Double => "double-click",
            };
            let element = clear(executor, snapshot, *target, what, &mut guard)?;
            // A Paste button puts text into the focused control, as a menu's Paste does.
            let pastes = puts_text(&element.name);
            if pastes {
                refuse_password(executor.is_password(Field::Focused))?;
            }
            outline(executor, element, what, &mut guard)?;
            if pastes {
                refuse_password(executor.is_password(Field::Focused))?;
            }
            let stop = || guard.operator.stopped();
            Ok(executor.click(*target, *click, &stop)?)
        }
        Gesture::Drag { from, to } => {
            let (source, source_asked) = assess(
                executor,
                snapshot,
                *from,
                "drag",
                Impact::Routine,
                &mut guard,
            )?;
            let (destination, destination_asked) = assess(
                executor,
                snapshot,
                *to,
                "drop onto",
                Impact::Routine,
                &mut guard,
            )?;
            // A drop onto a bin deletes what is dropped, whatever else the bin's name
            // says, so it asks as a delete unless that was the question already.
            let deletes = drop_impact(&destination.name) == Impact::Delete;
            if deletes && destination_asked != Some(Impact::Delete) {
                ask_as(
                    executor,
                    destination,
                    "drop onto",
                    Impact::Delete,
                    &mut guard,
                )?;
            }
            // A drop moves what is dragged, as a file into another folder, so a drag
            // that asked nothing else asks once as a move.
            if source_asked.is_none() && destination_asked.is_none() && !deletes {
                assess(executor, snapshot, *from, "move", Impact::Move, &mut guard)?;
            }
            refuse_password(executor.is_password(Field::Control(*to)))?;
            outline(executor, source, "drag", &mut guard)?;
            outline(executor, destination, "drop onto", &mut guard)?;
            // The outlines may have waited for the user, in a preview or a pause,
            // while the screen changed: judge the ends as they are now.
            let (from, to) = match guard.operator.recheck_ends(executor, &[*from, *to])? {
                Some(ends) => (ends[0], ends[1]),
                None => (*from, *to),
            };
            refuse_password(executor.is_password(Field::Control(to)))?;
            let stop = || guard.operator.stopped() || guard.operator.paused();
            let report = executor.drag(from, to, &stop)?;
            if !report.observed {
                return Err(GestureStop::Failed(GestureError::NothingMoved));
            }
            Ok(report)
        }
        Gesture::Slide { target, to, onto } => {
            if let Some(onto) = onto
                && !executor.slides(*target)
            {
                let drag = Gesture::Drag {
                    from: *target,
                    to: *onto,
                };
                return run(executor, snapshot, &drag, guard);
            }
            let value = slide_value(to).ok_or(GestureError::Unavailable)?;
            let element = clear(executor, snapshot, *target, "drag", &mut guard)?;
            outline(executor, element, "drag", &mut guard)?;
            let report = executor.slide(*target, value)?;
            if !report.observed {
                return Err(GestureStop::Failed(GestureError::NothingMoved));
            }
            Ok(report)
        }
        Gesture::OpenMenu(menu) => {
            let what = opening(*menu);
            let opener = clear(executor, snapshot, menu.target(), what, &mut guard)?;
            outline(executor, opener, what, &mut guard)?;
            let stop = || guard.operator.stopped();
            Ok(executor.open_menu(*menu, &stop)?.report)
        }
        Gesture::Choose { menu, item } => {
            let what = opening(*menu);
            let opener = clear(executor, snapshot, menu.target(), what, &mut guard)?;
            let typing = puts_text(item) || loose_wordings(item).iter().any(|w| puts_text(w));
            if typing {
                refuse_password(password_receiver(executor, *menu, Field::Focused))?;
            }
            outline(executor, opener, what, &mut guard)?;
            let receiver = if typing {
                let receiver = password_receiver(executor, *menu, Field::Focused);
                refuse_password(receiver)?;
                receiver
            } else {
                None
            };
            let opened = {
                let stop = || guard.operator.stopped();
                executor.open_menu(*menu, &stop)?
            };
            let chosen = (|| {
                if guard.operator.stopped() {
                    return Err(GestureStop::Failed(GestureError::Stopped));
                }
                let chosen = menu_item(&opened.items, item)?;
                if puts_text(&chosen.name) {
                    refuse_password(receiver)?;
                }
                let target = chosen.reference;
                let context = in_window(snapshot, chosen);
                let element = clear(executor, &context, target, "choose", &mut guard)?;
                outline(executor, element, "choose", &mut guard)?;
                if typing || puts_text(&chosen.name) {
                    refuse_password(password_receiver(executor, *menu, Field::Receiver))?;
                }
                let stop = || guard.operator.stopped();
                Ok(executor.choose(target, &stop)?)
            })();
            if chosen.is_err() {
                executor.close_menu();
            }
            chosen
        }
    }
}

/// Whether the control a menu's paste or typing item would put text into is a password
/// field: the control with focus, and for a context menu, its control too (a right
/// click focuses it). Read only for an item that would put text in (any other item is
/// refused as one if it turns out to): once before the opener is outlined, again just
/// before the menu opens and takes focus, and a last time, as [`Field::Receiver`], just
/// before the item is chosen (with the menu's control as [`Field::MenuControl`]), so
/// neither outline's wait can leave the reading stale. A drop's destination is likewise
/// read again just before the drag.
fn password_receiver(
    executor: &mut dyn GestureExecutor,
    menu: MenuSource,
    focus: Field,
) -> Option<bool> {
    let focused = executor.is_password(focus);
    match menu {
        MenuSource::Opener(_) => focused,
        MenuSource::ContextOf(target) => {
            let control = match focus {
                Field::Receiver => Field::MenuControl,
                _ => Field::Control(target),
            };
            match (focused, executor.is_password(control)) {
                (Some(false), Some(false)) => Some(false),
                (Some(true), _) | (_, Some(true)) => Some(true),
                _ => None,
            }
        }
    }
}

fn refuse_password(is_password: Option<bool>) -> Result<(), GestureStop> {
    if is_password == Some(false) {
        Ok(())
    } else {
        Err(GestureStop::PasswordField(PasswordRefused))
    }
}

/// The window snapshot with the chosen menu item in it and the menu's other items left
/// out, so the item is assessed as a button of the window would be: an agreeing name
/// such as OK does whatever the window's text is about, and the menu's other items are
/// separate actions that say nothing about it.
fn in_window(window: &Snapshot, item: &Element) -> Snapshot {
    let version = item.reference.snapshot;
    let mut elements: Vec<Element> = window
        .elements
        .iter()
        .enumerate()
        .map(|(index, element)| Element {
            reference: ElementRef {
                snapshot: version,
                id: u64::MAX - index as u64,
            },
            ..element.clone()
        })
        .filter(|element| element.reference.id != item.reference.id)
        .collect();
    elements.push(item.clone());
    Snapshot {
        version,
        quality: if window.quality == TreeQuality::Usable {
            TreeQuality::Usable
        } else {
            TreeQuality::Partial
        },
        elements,
    }
}

fn opening(menu: MenuSource) -> &'static str {
    match menu {
        MenuSource::Opener(_) => "open",
        MenuSource::ContextOf(_) => "open the context menu of",
    }
}

/// Show the user what is about to be acted on; a stop or a refusal to outline ends the
/// gesture before the executor acts.
fn outline(
    executor: &mut dyn GestureExecutor,
    element: &Element,
    what: &str,
    guard: &mut Guard,
) -> Result<(), GestureStop> {
    let bounds = executor.bounds(element.reference);
    if guard.operator.stopped() || !guard.operator.about_to_act(element, what, bounds) {
        return Err(GestureStop::Failed(GestureError::Stopped));
    }
    if guard.operator.stopped() {
        return Err(GestureStop::Failed(GestureError::Stopped));
    }
    Ok(())
}

/// Assess `target` exactly as a click on it, and ask when the policy says to.
fn clear<'s>(
    executor: &mut dyn GestureExecutor,
    snapshot: &'s Snapshot,
    target: ElementRef,
    what: &str,
    guard: &mut Guard,
) -> Result<&'s Element, GestureStop> {
    assess(executor, snapshot, target, what, Impact::Routine, guard).map(|(element, _)| element)
}

/// [`clear`], starting from `impact` rather than routine, so the control's own name can
/// only make it graver. Also returns what the user was asked about, if anything.
fn assess<'s>(
    executor: &mut dyn GestureExecutor,
    snapshot: &'s Snapshot,
    target: ElementRef,
    what: &str,
    impact: Impact,
    guard: &mut Guard,
) -> Result<(&'s Element, Option<Impact>), GestureStop> {
    let proposal = Proposal {
        action: Action {
            target,
            operation: Operation::Invoke,
        },
        impact,
    };
    let (proposal, element) =
        assess_resolved_target(snapshot, proposal, guard.require_confirmation)
            .map_err(|error| GestureStop::Failed(error.into()))?;
    decide(executor, element, &proposal, what, guard).map(|asked| (element, asked))
}

/// Ask about `element` as `impact`, which trusted code assigned whatever its name says.
fn ask_as(
    executor: &mut dyn GestureExecutor,
    element: &Element,
    what: &str,
    impact: Impact,
    guard: &mut Guard,
) -> Result<(), GestureStop> {
    let proposal = Proposal {
        action: Action {
            target: element.reference,
            operation: Operation::Invoke,
        },
        impact,
    };
    decide(executor, element, &proposal, what, guard).map(|_| ())
}

/// The gate's decision on `proposal`, asking the user when it says to. Returns what the
/// user was asked about, if anything.
fn decide(
    executor: &mut dyn GestureExecutor,
    element: &Element,
    proposal: &Proposal,
    what: &str,
    guard: &mut Guard,
) -> Result<Option<Impact>, GestureStop> {
    match guard.gate.assess(proposal) {
        Decision::Allow => Ok(None),
        Decision::Block => Err(GestureStop::Blocked),
        Decision::Confirm(impact) => {
            let what = format!("{what} '{}'", element.name);
            let bounds = executor.bounds(element.reference);
            if guard.operator.confirm(element, impact, &what, bounds) {
                Ok(Some(impact))
            } else {
                Err(GestureStop::Declined(impact))
            }
        }
    }
}

/// The one item of an open menu whose name is the name the user gave. Case, spacing,
/// access-key `&` and a trailing ellipsis are ignored; nothing else is: no partial or
/// fuzzy match, so an item the user did not name is never chosen. Only when no item has
/// the name as given do a leading "the" and a trailing "item", "option", "entry" or
/// "command" count as the user's wording rather than the name, and then only one item
/// may match: "Run command" is the Run command item when there is no "Run command".
pub fn menu_item<'s>(items: &'s Snapshot, name: &str) -> Result<&'s Element, GestureStop> {
    let named = |wanted: &str| -> Vec<&'s Element> {
        let wanted = normalize_name(wanted);
        items
            .elements
            .iter()
            .filter(|item| !wanted.is_empty() && normalize_name(&item.name) == wanted)
            .collect()
    };
    let mut matches = named(name);
    if matches.is_empty() {
        for wording in loose_wordings(name) {
            for item in named(&wording) {
                if !matches
                    .iter()
                    .any(|known| known.reference == item.reference)
                {
                    matches.push(item);
                }
            }
        }
    }
    match matches[..] {
        [item] => Ok(item),
        [_, _, ..] => Err(GestureStop::AmbiguousItem),
        [] => Err(GestureStop::NoSuchItem {
            offered: items
                .elements
                .iter()
                .map(|item| item.name.clone())
                .filter(|name| !name.trim().is_empty())
                .collect(),
        }),
    }
}

/// The name without the wording around it: "the Bold item" -> "the Bold", "Bold item",
/// "Bold".
fn loose_wordings(name: &str) -> Vec<String> {
    let name = name.trim();
    let without_the = name
        .get(..4)
        .filter(|head| head.eq_ignore_ascii_case("the "))
        .map(|_| name[4..].trim_start());
    let without_suffix = |text: &str| -> Option<String> {
        [" item", " option", " entry", " command"]
            .iter()
            .find_map(|suffix| {
                let split = text.len().checked_sub(suffix.len())?;
                let (head, tail) = (text.get(..split)?, text.get(split..)?);
                (tail.eq_ignore_ascii_case(suffix) && !head.trim().is_empty())
                    .then(|| head.trim_end().to_owned())
            })
    };
    let mut wordings: Vec<String> = Vec::new();
    wordings.extend(without_the.map(str::to_owned));
    wordings.extend(without_suffix(name));
    wordings.extend(without_the.and_then(without_suffix));
    wordings.retain(|wording| !wording.trim().is_empty());
    wordings
}

/// The value of a slide, `to` as the user wrote it: a plain decimal number such as
/// "50", "-3" or "12.5". Anything else, such as words or an exponent, is not one.
pub fn slide_value(to: &str) -> Option<f64> {
    let digits = to.strip_prefix('-').unwrap_or(to);
    let plain = !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
        && digits.chars().filter(|&c| c == '.').count() <= 1
        && digits.chars().any(|c| c.is_ascii_digit());
    plain.then(|| to.parse().ok()).flatten()
}

/// Whether a dragged item left its place, from its container's items (by identity,
/// such as UI Automation runtime ids) read before and after it was dropped onto
/// `target`: it is gone from the container, or, among the items listed both times, it
/// moved and now sits next to the target where it was not next to it, or not on that
/// side, before, while every other item kept its order. Other items appearing, going or
/// trading places, even across it or as the target, and any text changing, are not the
/// drag's effect. An item not listed before cannot be
/// shown to move, and one still listed moved only onto a target in the same container.
pub fn left_its_place<T: PartialEq>(before: &[T], after: &[T], source: &T, target: &T) -> bool {
    if !before.contains(source) {
        return false;
    }
    if !after.contains(source) {
        return true;
    }
    let index = |reading: &[T], other: &[T], item: &T| {
        reading
            .iter()
            .filter(|known| other.contains(known))
            .position(|known| known == item)
            .and_then(|at| isize::try_from(at).ok())
    };
    let (Some(was), Some(is), Some(target_was), Some(target_is)) = (
        index(before, after, source),
        index(after, before, source),
        index(before, after, target),
        index(after, before, target),
    ) else {
        return false;
    };
    let others = |reading: &[T], other: &[T]| -> Vec<usize> {
        reading
            .iter()
            .filter(|item| *item != source && other.contains(item))
            .filter_map(|item| before.iter().position(|known| known == item))
            .collect()
    };
    let (from, to) = (was - target_was, is - target_is);
    was != is
        && to.abs() == 1
        && (from.abs() != 1 || from.signum() != to.signum())
        && others(before, after) == others(after, before)
}

/// What a [`FixtureGestures`] did, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FixtureStep {
    Clicked(ElementRef, Click),
    Dragged(ElementRef, ElementRef),
    Slid(ElementRef, String),
    Opened(MenuSource),
    Chose(String),
    Closed,
}

/// Simulates gestures in memory for tests and the demo.
pub struct FixtureGestures {
    snapshot: Snapshot,
    menus: Vec<(MenuSource, Vec<String>)>,
    open: Option<Snapshot>,
    /// What the open menu was opened from.
    opened_from: Option<MenuSource>,
    next_version: u64,
    /// Whether gestures show their expected effect.
    pub effective: bool,
    /// The fields that read as password fields; every other reads as not one.
    pub password_fields: Vec<Field>,
    /// The fields whose kind cannot be read.
    pub unreadable_fields: Vec<Field>,
    /// Every field whose kind was read, in order.
    pub password_reads: Vec<Field>,
    /// A field that reads as a password field once this many fields have been read.
    pub password_after_reads: Option<(usize, Field)>,
    /// What [`GestureExecutor::allow_foreground`] was last told.
    pub foreground_allowed: Option<bool>,
    /// The controls without RangeValue; every other one slides.
    pub without_range: Vec<ElementRef>,
    pub log: Vec<FixtureStep>,
}

impl FixtureGestures {
    pub fn new(snapshot: Snapshot, menus: Vec<(MenuSource, Vec<String>)>) -> Self {
        let next_version = snapshot.version + 1_000_000;
        Self {
            snapshot,
            menus,
            open: None,
            opened_from: None,
            next_version,
            effective: true,
            password_fields: Vec::new(),
            unreadable_fields: Vec::new(),
            password_reads: Vec::new(),
            password_after_reads: None,
            foreground_allowed: None,
            without_range: Vec::new(),
            log: Vec::new(),
        }
    }

    fn live(&self, target: ElementRef) -> Result<(), GestureError> {
        (target.snapshot == self.snapshot.version
            && self
                .snapshot
                .elements
                .iter()
                .any(|element| element.reference == target))
        .then_some(())
        .ok_or(GestureError::StaleTarget)
    }

    fn report(&self, method: Method, expected: Effect) -> GestureReport {
        GestureReport {
            method,
            expected,
            observed: self.effective,
        }
    }
}

impl GestureExecutor for FixtureGestures {
    fn is_simulated(&self) -> bool {
        true
    }

    fn click(
        &mut self,
        target: ElementRef,
        click: Click,
        _stop: &dyn Fn() -> bool,
    ) -> Result<GestureReport, GestureError> {
        self.live(target)?;
        self.log.push(FixtureStep::Clicked(target, click));
        Ok(self.report(
            if click == Click::Left {
                Method::Invoke
            } else {
                Method::Input
            },
            if click == Click::Right {
                Effect::MenuOpened
            } else {
                Effect::WindowChanged
            },
        ))
    }

    fn drag(
        &mut self,
        from: ElementRef,
        to: ElementRef,
        stop: &dyn Fn() -> bool,
    ) -> Result<GestureReport, GestureError> {
        self.live(from)?;
        self.live(to)?;
        if from == to {
            return Err(GestureError::Unavailable);
        }
        // A drag checks `stop` while it holds the button; a stop then drops nothing.
        if stop() {
            return Err(GestureError::Stopped);
        }
        self.log.push(FixtureStep::Dragged(from, to));
        Ok(self.report(Method::Input, Effect::Dropped))
    }

    fn slides(&mut self, target: ElementRef) -> bool {
        !self.without_range.contains(&target)
    }

    fn slide(&mut self, target: ElementRef, value: f64) -> Result<GestureReport, GestureError> {
        self.live(target)?;
        if !self.slides(target) {
            return Err(GestureError::Unavailable);
        }
        self.log.push(FixtureStep::Slid(target, value.to_string()));
        Ok(self.report(Method::RangeValue, Effect::ValueSet))
    }

    fn open_menu(
        &mut self,
        menu: MenuSource,
        _stop: &dyn Fn() -> bool,
    ) -> Result<OpenedMenu, GestureError> {
        self.live(menu.target())?;
        let names = self
            .menus
            .iter()
            .find(|(source, _)| *source == menu)
            .map(|(_, names)| names.clone())
            .ok_or(GestureError::Unavailable)?;
        let version = self.next_version;
        self.next_version += 1;
        let items = Snapshot {
            version,
            quality: TreeQuality::Usable,
            elements: names
                .into_iter()
                .enumerate()
                .map(|(id, name)| Element {
                    reference: ElementRef {
                        snapshot: version,
                        id: id as u64,
                    },
                    role: Role::Other,
                    name,
                })
                .collect(),
        };
        self.open = Some(items.clone());
        self.opened_from = Some(menu);
        self.log.push(FixtureStep::Opened(menu));
        Ok(OpenedMenu {
            items,
            report: self.report(
                match menu {
                    MenuSource::Opener(_) => Method::ExpandCollapse,
                    MenuSource::ContextOf(_) => Method::ShowContextMenu,
                },
                Effect::MenuOpened,
            ),
        })
    }

    fn choose(
        &mut self,
        item: ElementRef,
        _stop: &dyn Fn() -> bool,
    ) -> Result<GestureReport, GestureError> {
        let open = self.open.take().ok_or(GestureError::StaleTarget)?;
        let Some(element) = open
            .elements
            .iter()
            .find(|element| element.reference == item)
        else {
            self.open = Some(open);
            return Err(GestureError::StaleTarget);
        };
        self.log.push(FixtureStep::Chose(element.name.clone()));
        Ok(self.report(Method::Invoke, Effect::ItemChosen))
    }

    fn close_menu(&mut self) {
        self.opened_from = None;
        if self.open.take().is_some() {
            self.log.push(FixtureStep::Closed);
        }
    }

    fn allow_foreground(&mut self, allowed: bool) {
        self.foreground_allowed = Some(allowed);
    }

    fn is_password(&mut self, field: Field) -> Option<bool> {
        let reads = self.password_reads.len();
        self.password_reads.push(field);
        let read = match (field, self.opened_from, &self.open) {
            (Field::Receiver, ..) => Field::Focused,
            (Field::MenuControl, Some(MenuSource::ContextOf(target)), _) => Field::Control(target),
            (Field::MenuControl, ..) => return None,
            // An open menu's reading of the window renews its references, as in the
            // native session: one from before the menu opened no longer reads.
            (Field::Control(target), _, Some(open)) if target.snapshot != open.version => {
                return None;
            }
            (field, ..) => field,
        };
        self.read_password(read, reads)
    }
}

impl FixtureGestures {
    /// Whether `field` reads as a password field after `reads` earlier readings. The
    /// focus does not move in memory, so the receiver reads as the focused field.
    fn read_password(&self, field: Field, reads: usize) -> Option<bool> {
        if self
            .password_after_reads
            .is_some_and(|(after, changed)| changed == field && reads >= after)
        {
            return Some(true);
        }
        (!self.unreadable_fields.contains(&field)).then(|| self.password_fields.contains(&field))
    }
}

#[cfg(test)]
mod tests;
