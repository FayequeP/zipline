//! Clicks, drags and menus on Windows. UI Automation patterns first (Invoke,
//! ExpandCollapse, SelectionItem, ShowContextMenu), synthesized input under a foreground
//! lease otherwise. Every key and button pressed here goes through `input::play`, which
//! releases it on every path.

use super::{
    ForegroundLease, LEASE_DURATION, NativeExecutor, absolute_point, action_error, dispatch_failed,
    key, mouse, pattern, user_input_held,
};
use crate::{
    actions::{
        gesture::{
            Click, Effect, Field, Found, GestureError, GestureExecutor, GestureReport, MenuSource,
            Method, OpenedMenu,
        },
        input::{self, Button, Held, InputSink, InputStep},
    },
    commands::same_name,
    safety::windows::is_password_field,
    uia::{
        contract::{Bounds, ElementRef, Role, Snapshot},
        native::{ForegroundFocus, Observation, current_runtime_id},
    },
};
use std::{
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, POINT},
        UI::{Accessibility::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::Interface,
};

const DRAG_LEASE: Duration = Duration::from_secs(3);
const EFFECT_TIMEOUT: Duration = Duration::from_millis(1_000);
/// A dropped file or item can take longer to leave its list than a click takes to show.
const DRAG_EFFECT_TIMEOUT: Duration = Duration::from_millis(3_000);
const EFFECT_POLL: Duration = Duration::from_millis(50);
/// How many passive parts may lie between the hit point and the element.
const MAX_PART_DEPTH: usize = 3;

pub(crate) struct OpenMenu {
    opener: IUIAutomationElement,
    context: bool,
    combo: bool,
    /// A list whose items were already on screen: nothing was opened, so nothing is
    /// closed.
    list: bool,
    /// The window as it was before the menu opened, so the menu closing again is not
    /// taken as the effect of a choice.
    before: Observation,
}

fn report(method: Method, expected: Effect, observed: bool) -> GestureReport {
    GestureReport {
        method,
        expected,
        observed,
    }
}

fn failed(error: windows::core::Error) -> GestureError {
    action_error(error).into()
}

/// A pattern call that acts, failed or timed out: the app may have acted on it first.
fn dispatched(error: windows::core::Error) -> GestureError {
    dispatch_failed(error).into()
}

/// Poll until `seen` holds, the check times out, or the user stops.
fn wait_for(timeout: Duration, stop: &dyn Fn() -> bool, mut seen: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if seen() {
            return true;
        }
        if start.elapsed() >= timeout || stop() {
            return false;
        }
        thread::sleep(EFFECT_POLL);
    }
}

/// Sends one input at a time so a partial failure is known exactly. Presses and moves
/// go only while `window` is in front; releases always go. Cleanup after an early end
/// moves the pointer wherever the window is, presses a key only while it is in front,
/// and never presses a mouse button.
pub(super) struct Sink {
    pub(super) window: HWND,
}

impl Sink {
    fn in_front(&self) -> bool {
        (unsafe { GetForegroundWindow() }) == self.window
    }
}

fn submit(input: INPUT) -> bool {
    unsafe { SendInput(&[input], size_of::<INPUT>() as i32) == 1 }
}

fn move_to(x: i32, y: i32) -> bool {
    let Ok((x, y)) = absolute_point(POINT { x, y }) else {
        return false;
    };
    submit(mouse(
        x,
        y,
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    ))
}

impl InputSink for Sink {
    fn send_cleanup(&mut self, step: InputStep) -> bool {
        match step {
            InputStep::MoveTo { x, y } => move_to(x, y),
            InputStep::Press(Held::Mouse(_)) => false,
            _ => self.send(step),
        }
    }

    fn send(&mut self, step: InputStep) -> bool {
        let input = match step {
            InputStep::Pause(_) => return true,
            InputStep::MoveTo { x, y } => return self.in_front() && move_to(x, y),
            InputStep::Press(held) => {
                if !self.in_front() {
                    return false;
                }
                match held {
                    Held::Mouse(Button::Left) => mouse(0, 0, 0, MOUSEEVENTF_LEFTDOWN),
                    Held::Mouse(Button::Right) => mouse(0, 0, 0, MOUSEEVENTF_RIGHTDOWN),
                    Held::Key(code) => key(VIRTUAL_KEY(code), 0, KEYBD_EVENT_FLAGS(0)),
                }
            }
            InputStep::Wheel(lines) => {
                if !self.in_front() {
                    return false;
                }
                mouse(0, 0, (-120 * lines) as u32, MOUSEEVENTF_WHEEL)
            }
            InputStep::Release(held) => match held {
                Held::Mouse(Button::Left) => mouse(0, 0, 0, MOUSEEVENTF_LEFTUP),
                Held::Mouse(Button::Right) => mouse(0, 0, 0, MOUSEEVENTF_RIGHTUP),
                Held::Key(code) => key(VIRTUAL_KEY(code), 0, KEYEVENTF_KEYUP),
            },
            InputStep::Type(character) => {
                if !self.in_front() {
                    return false;
                }
                let inputs: Vec<INPUT> = character
                    .encode_utf16(&mut [0; 2])
                    .iter()
                    .flat_map(|&unit| {
                        [
                            key(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE),
                            key(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
                        ]
                    })
                    .collect();
                return unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) } as usize
                    == inputs.len();
            }
        };
        submit(input)
    }
}

fn control_type(element: &IUIAutomationElement) -> Option<UIA_CONTROLTYPE_ID> {
    unsafe { element.CurrentControlType() }.ok()
}

fn expanded(element: &IUIAutomationElement) -> bool {
    pattern::<IUIAutomationExpandCollapsePattern>(element, UIA_ExpandCollapsePatternId)
        .ok()
        .flatten()
        .and_then(|expand| unsafe { expand.CurrentExpandCollapseState() }.ok())
        == Some(ExpandCollapseState_Expanded)
}

/// The combo box itself (its value, or its name when it has no value) reads as the item.
fn combo_shows(combo: &IUIAutomationElement, item: &str) -> bool {
    let value = pattern::<IUIAutomationValuePattern>(combo, UIA_ValuePatternId)
        .ok()
        .flatten()
        .and_then(|value| unsafe { value.CurrentValue() }.ok())
        .map(|value| value.to_string());
    let selected = || {
        let selection =
            pattern::<IUIAutomationSelectionPattern>(combo, UIA_SelectionPatternId).ok()??;
        let chosen = unsafe { selection.GetCurrentSelection() }.ok()?;
        if unsafe { chosen.Length() }.ok()? != 1 {
            return None;
        }
        Some(
            unsafe { chosen.GetElement(0).ok()?.CurrentName() }
                .ok()?
                .to_string(),
        )
    };
    value
        .or_else(selected)
        .is_some_and(|shown| same_name(&shown, item))
}

/// A part with no action of its own (text, an image, a pane drawing the item, or a
/// read-only value such as a file's name or date cell in Explorer's details view): a
/// click on it is a click on what contains it.
fn is_passive_part(element: &IUIAutomationElement) -> bool {
    let has = |id| unsafe { element.GetCurrentPattern(id) }.is_ok();
    let editable = match pattern::<IUIAutomationValuePattern>(element, UIA_ValuePatternId) {
        Ok(None) => false,
        Ok(Some(value)) => {
            !unsafe { value.CurrentIsReadOnly() }.is_ok_and(|read_only| read_only.as_bool())
        }
        Err(_) => true,
    };
    !editable
        && ![
            UIA_InvokePatternId,
            UIA_TogglePatternId,
            UIA_SelectionItemPatternId,
            UIA_ExpandCollapsePatternId,
        ]
        .into_iter()
        .any(has)
}

/// A list, tree or grid shows its items without being opened, and a click on it would
/// pick whichever item is under the pointer.
#[allow(non_upper_case_globals)]
fn is_plain_list(element: &IUIAutomationElement) -> bool {
    matches!(
        control_type(element),
        Some(UIA_ListControlTypeId | UIA_TreeControlTypeId | UIA_DataGridControlTypeId)
    )
}

/// For list, tree and data items, Invoke is the default action a double click performs.
#[allow(non_upper_case_globals)]
fn invoke_is_activation(element: &IUIAutomationElement) -> bool {
    matches!(
        control_type(element),
        Some(UIA_ListItemControlTypeId | UIA_TreeItemControlTypeId | UIA_DataItemControlTypeId)
    )
}

impl NativeExecutor {
    fn live(&self, target: ElementRef) -> Result<IUIAutomationElement, GestureError> {
        let element = self
            .session
            .element(target)
            .ok_or(GestureError::StaleTarget)?;
        if !unsafe { element.CurrentIsEnabled() }
            .map_err(failed)?
            .as_bool()
        {
            return Err(GestureError::Unavailable);
        }
        Ok(element)
    }

    /// Where to press on the element: its clickable point, else the middle of its
    /// bounding rectangle.
    fn point(&self, element: &IUIAutomationElement) -> Result<POINT, GestureError> {
        if unsafe { element.CurrentIsOffscreen() }
            .map_err(failed)?
            .as_bool()
        {
            return Err(GestureError::Unavailable);
        }
        let mut point = POINT::default();
        if unsafe { element.GetClickablePoint(&mut point) }.is_ok_and(|found| found.as_bool()) {
            return Ok(point);
        }
        let rect = unsafe { element.CurrentBoundingRectangle() }.map_err(failed)?;
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return Err(GestureError::Unavailable);
        }
        Ok(POINT {
            x: rect.left + (rect.right - rect.left) / 2,
            y: rect.top + (rect.bottom - rect.top) / 2,
        })
    }

    /// The point lands on the element itself, in this window, or for a popup menu, in a
    /// window of the same process. A part drawn inside the element with no action of its
    /// own (no Invoke, Toggle, SelectionItem, ExpandCollapse or Value) counts as the
    /// element, as a list item's text does; a control inside it that has an action does
    /// not, since it was not assessed.
    fn hit(
        &self,
        element: &IUIAutomationElement,
        point: POINT,
        popup: bool,
    ) -> Result<(), GestureError> {
        let root = unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) };
        let ours = if popup {
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(root, Some(&mut pid)) };
            Some(pid) == self.session.process_id()
        } else {
            root == self.session.window
        };
        if !ours {
            return Err(GestureError::Unavailable);
        }
        let automation = &self.session.automation;
        let walker = unsafe { automation.ControlViewWalker() }.map_err(failed)?;
        let mut node = unsafe { automation.ElementFromPoint(point) }.map_err(failed)?;
        for depth in 0..=MAX_PART_DEPTH {
            if unsafe { automation.CompareElements(element, &node) }
                .map_err(failed)?
                .as_bool()
            {
                return Ok(());
            }
            if depth == MAX_PART_DEPTH || !is_passive_part(&node) {
                break;
            }
            node = unsafe { walker.GetParentElement(&node) }.map_err(failed)?;
        }
        Err(GestureError::Unavailable)
    }

    fn play(
        &self,
        lease: &ForegroundLease,
        steps: &[InputStep],
        cancel: &[InputStep],
        stop: &dyn Fn() -> bool,
    ) -> Result<(), GestureError> {
        input::play_cancellable(
            &mut Sink {
                window: lease.window,
            },
            steps,
            cancel,
            &|| !user_input_held() && lease.check().is_ok(),
            stop,
            lease.start + lease.duration,
        )?;
        Ok(())
    }

    /// Click with synthesized input. Returns the window as it was once the lease had
    /// brought it forward, just before the click, for the effect check.
    fn input_click(
        &self,
        element: &IUIAutomationElement,
        button: Button,
        clicks: usize,
        popup: bool,
        stop: &dyn Fn() -> bool,
    ) -> Result<Observation, GestureError> {
        let (lease, before) = self.lease_and_observe(LEASE_DURATION)?;
        let point = self.point(element)?;
        self.hit(element, point, popup)?;
        self.play(
            &lease,
            &input::click_steps((point.x, point.y), button, clicks),
            &[],
            stop,
        )?;
        Ok(before)
    }

    /// Bring the window forward, read it for the effect check, and only then start the
    /// lease the input runs under, so a slow reading does not use up its time. The
    /// window must still be in front once read.
    fn lease_and_observe(
        &self,
        duration: Duration,
    ) -> Result<(ForegroundLease, Observation), GestureError> {
        if !self.gesture_foreground {
            return Err(GestureError::Unavailable);
        }
        let mut forward = ForegroundLease::acquire_for(self.session.window, duration)?;
        forward.restore = false;
        drop(forward);
        let before = self.session.observe_before();
        let mut lease = ForegroundLease::acquire_for(self.session.window, duration)?;
        lease.restore = false;
        Ok((lease, before))
    }

    /// The control with keyboard focus in this window, which is where a paste from its
    /// menu goes. Only UI Automation's focused element identifies it: the focus window
    /// handle of a window behind another is the whole window for WPF, Qt, Chromium and
    /// Electron. So a window behind another is brought forward first, and the focused
    /// element must belong to this window's process; otherwise it is unknown.
    fn focused(&self) -> Option<IUIAutomationElement> {
        let window = self.session.window;
        if unsafe { GetForegroundWindow() } != window {
            if !self.gesture_foreground {
                return None;
            }
            let mut lease = ForegroundLease::acquire_for(window, LEASE_DURATION).ok()?;
            lease.restore = false;
        }
        if unsafe { GetForegroundWindow() } != window {
            return None;
        }
        let focused = unsafe { self.session.automation.GetFocusedElement() }.ok()?;
        let process = unsafe { focused.CurrentProcessId() }.ok()?;
        (u32::try_from(process).ok() == self.session.process_id()).then_some(focused)
    }

    /// A combo box's list stays in the tree when it closes, so only its expanded state
    /// tells whether it is open.
    fn menu_shown(&self, opener: &IUIAutomationElement, context: bool) -> bool {
        if !context && control_type(opener) == Some(UIA_ComboBoxControlTypeId) {
            return expanded(opener);
        }
        (!context && expanded(opener))
            || !self
                .session
                .menu_items((!context).then_some(opener), false)
                .is_empty()
    }

    /// Show the element's context menu: ShowContextMenu, and a right click if no menu
    /// appeared. Also returns the window as it was just before the menu was shown.
    fn show_context_menu(
        &self,
        element: &IUIAutomationElement,
        stop: &dyn Fn() -> bool,
    ) -> Result<(Method, bool, Observation), GestureError> {
        let before = self.session.observe_before();
        if element
            .cast::<IUIAutomationElement3>()
            .is_ok_and(|element| unsafe { element.ShowContextMenu() }.is_ok())
            && wait_for(EFFECT_TIMEOUT / 2, stop, || self.menu_shown(element, true))
        {
            return Ok((Method::ShowContextMenu, true, before));
        }
        if stop() {
            return Err(GestureError::Stopped);
        }
        let before = self.input_click(element, Button::Right, 1, false, stop)?;
        Ok((
            Method::Input,
            wait_for(EFFECT_TIMEOUT, stop, || self.menu_shown(element, true)),
            before,
        ))
    }

    fn close(&self, menu: &OpenMenu) {
        if menu.list {
            return;
        }
        if !menu.context
            && let Ok(Some(expand)) = pattern::<IUIAutomationExpandCollapsePattern>(
                &menu.opener,
                UIA_ExpandCollapsePatternId,
            )
            && expanded(&menu.opener)
        {
            let _ = unsafe { expand.Collapse() };
        }
        let never = || false;
        if wait_for(EFFECT_TIMEOUT / 4, &never, || {
            !self.menu_shown(&menu.opener, menu.context)
        }) {
            return;
        }
        if !self.gesture_foreground {
            return;
        }
        if let Ok(mut lease) = ForegroundLease::acquire_for(self.session.window, LEASE_DURATION) {
            lease.restore = false;
            let escape = Held::Key(VK_ESCAPE.0);
            let _ = self.play(
                &lease,
                &[InputStep::Press(escape), InputStep::Release(escape)],
                &[],
                &never,
            );
        }
    }
}

/// Whether `point` lies in `window` with no other window over it.
fn in_window(window: HWND, (x, y): (i32, i32)) -> bool {
    unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) == window }
}

/// See [`Found::click_target`].
#[allow(non_upper_case_globals)]
fn is_click_target(element: &IUIAutomationElement) -> bool {
    match control_type(element) {
        Some(
            UIA_ButtonControlTypeId
            | UIA_MenuItemControlTypeId
            | UIA_HyperlinkControlTypeId
            | UIA_CheckBoxControlTypeId
            | UIA_RadioButtonControlTypeId
            | UIA_TabItemControlTypeId
            | UIA_SplitButtonControlTypeId
            | UIA_ComboBoxControlTypeId,
        ) => true,
        Some(UIA_ListItemControlTypeId | UIA_TreeItemControlTypeId | UIA_DataItemControlTypeId) => {
            pattern::<IUIAutomationInvokePattern>(element, UIA_InvokePatternId)
                .is_ok_and(|invoke| invoke.is_some())
                || pattern::<IUIAutomationSelectionItemPattern>(element, UIA_SelectionItemPatternId)
                    .is_ok_and(|select| select.is_some())
        }
        _ => false,
    }
}

#[allow(non_upper_case_globals)]
fn found_role(element: &IUIAutomationElement) -> Role {
    match control_type(element) {
        Some(UIA_ButtonControlTypeId) => Role::Button,
        Some(UIA_EditControlTypeId) => Role::Edit,
        Some(UIA_DocumentControlTypeId) => Role::Document,
        Some(UIA_CheckBoxControlTypeId) => Role::Checkbox,
        _ => Role::Other,
    }
}

impl GestureExecutor for NativeExecutor {
    fn identity(&mut self, element: ElementRef) -> Option<Vec<i32>> {
        self.session.identity(element)
    }

    fn screen(&mut self) -> Option<Snapshot> {
        Some(self.session.snapshot())
    }

    fn found_at(&mut self, point: (i32, i32)) -> Option<Found> {
        if !in_window(self.session.window, point) {
            return None;
        }
        let element = unsafe {
            self.session.automation.ElementFromPoint(POINT {
                x: point.0,
                y: point.1,
            })
        }
        .ok()?;
        Some(Found {
            name: unsafe { element.CurrentName() }
                .map(|name| name.to_string())
                .unwrap_or_default(),
            role: found_role(&element),
            identity: current_runtime_id(&element),
            password: is_password_field(&element),
            click_target: is_click_target(&element),
        })
    }

    fn play_at(
        &mut self,
        points: &[(i32, i32)],
        steps: &[InputStep],
        cancel: &[InputStep],
        stop: &dyn Fn() -> bool,
    ) -> Result<(), GestureError> {
        let (lease, _) = self.lease_and_observe(DRAG_LEASE)?;
        if !points
            .iter()
            .all(|point| in_window(self.session.window, *point))
        {
            return Err(GestureError::Unavailable);
        }
        self.play(&lease, steps, cancel, stop)
    }

    fn click(
        &mut self,
        target: ElementRef,
        click: Click,
        stop: &dyn Fn() -> bool,
    ) -> Result<GestureReport, GestureError> {
        let element = self.live(target)?;
        if click == Click::Right {
            self.close_menu();
            let (method, opened, before) = self.show_context_menu(&element, stop)?;
            if opened {
                self.menu = Some(OpenMenu {
                    opener: element,
                    context: true,
                    combo: false,
                    list: false,
                    before,
                });
            }
            return Ok(report(method, Effect::MenuOpened, opened));
        }
        let invoke = pattern::<IUIAutomationInvokePattern>(&element, UIA_InvokePatternId)
            .map_err(failed)?
            .filter(|_| click == Click::Left || invoke_is_activation(&element));
        let (method, before) = if let Some(invoke) = invoke {
            let before = self.session.observe_before();
            unsafe { invoke.Invoke() }.map_err(dispatched)?;
            (Method::Invoke, before)
        } else {
            let clicks = if click == Click::Double { 2 } else { 1 };
            let before = self.input_click(&element, Button::Left, clicks, false, stop)?;
            (Method::Input, before)
        };
        let observed = wait_for(EFFECT_TIMEOUT, stop, || {
            before.changed_to(&self.session.observe())
        });
        Ok(report(method, Effect::WindowChanged, observed))
    }

    fn drag(
        &mut self,
        from: ElementRef,
        to: ElementRef,
        stop: &dyn Fn() -> bool,
    ) -> Result<GestureReport, GestureError> {
        if from == to {
            return Err(GestureError::Unavailable);
        }
        let (source, target) = (self.live(from)?, self.live(to)?);
        let place = self.session.place_of(&source, &target);
        let (lease, _) = self.lease_and_observe(DRAG_LEASE)?;
        let start = self.point(&source)?;
        self.hit(&source, start, false)?;
        let end = self.point(&target)?;
        self.hit(&target, end, false)?;
        self.play(
            &lease,
            &input::drag_steps((start.x, start.y), (end.x, end.y)),
            &input::drag_cancel((start.x, start.y)),
            stop,
        )?;
        let observed = wait_for(DRAG_EFFECT_TIMEOUT, stop, || {
            place
                .as_ref()
                .is_some_and(|place| self.session.dropped(place))
        });
        Ok(report(Method::Input, Effect::Dropped, observed))
    }

    fn slides(&mut self, target: ElementRef) -> bool {
        self.live(target)
            .ok()
            .and_then(|element| {
                pattern::<IUIAutomationRangeValuePattern>(&element, UIA_RangeValuePatternId)
                    .ok()
                    .flatten()
            })
            .is_some_and(|range| {
                unsafe { range.CurrentIsReadOnly() }.is_ok_and(|read_only| !read_only.as_bool())
            })
    }

    fn slide(&mut self, target: ElementRef, value: f64) -> Result<GestureReport, GestureError> {
        let element = self.live(target)?;
        let range = pattern::<IUIAutomationRangeValuePattern>(&element, UIA_RangeValuePatternId)
            .map_err(failed)?
            .ok_or(GestureError::Unavailable)?;
        let (read_only, minimum, maximum) = unsafe {
            (
                range.CurrentIsReadOnly().map_err(failed)?.as_bool(),
                range.CurrentMinimum().map_err(failed)?,
                range.CurrentMaximum().map_err(failed)?,
            )
        };
        if read_only || !(minimum..=maximum).contains(&value) {
            return Err(GestureError::Unavailable);
        }
        unsafe { range.SetValue(value) }.map_err(dispatched)?;
        let tolerance = 1e-6 * value.abs().max(1.0);
        let observed = wait_for(EFFECT_TIMEOUT, &|| false, || {
            unsafe { range.CurrentValue() }.is_ok_and(|now| (now - value).abs() <= tolerance)
        });
        Ok(report(Method::RangeValue, Effect::ValueSet, observed))
    }

    fn open_menu(
        &mut self,
        menu: MenuSource,
        stop: &dyn Fn() -> bool,
    ) -> Result<OpenedMenu, GestureError> {
        self.close_menu();
        let opener = self.live(menu.target())?;
        let context = matches!(menu, MenuSource::ContextOf(_));
        let combo = !context && control_type(&opener) == Some(UIA_ComboBoxControlTypeId);
        let list = !context && is_plain_list(&opener);
        let (method, observed, before) = if context {
            self.show_context_menu(&opener, stop)?
        } else if list {
            let before = self.session.observe_before();
            let listed = !self.session.menu_items(Some(&opener), false).is_empty();
            (Method::AlreadyShown, listed, before)
        } else {
            let (method, before) = if let Some(expand) =
                pattern::<IUIAutomationExpandCollapsePattern>(&opener, UIA_ExpandCollapsePatternId)
                    .map_err(failed)?
            {
                let before = self.session.observe_before();
                unsafe { expand.Expand() }.map_err(dispatched)?;
                (Method::ExpandCollapse, before)
            } else {
                let before = self.input_click(&opener, Button::Left, 1, false, stop)?;
                (Method::Input, before)
            };
            let listed = wait_for(EFFECT_TIMEOUT, stop, || {
                !self.session.menu_items(Some(&opener), combo).is_empty()
                    && (!combo || expanded(&opener))
            });
            (method, listed || self.menu_shown(&opener, false), before)
        };
        let items = self
            .session
            .menu_items((!context).then_some(&opener), combo);
        self.menu = Some(OpenMenu {
            opener,
            context,
            combo,
            list,
            before,
        });
        Ok(OpenedMenu {
            items: self.session.adopt_items(items),
            report: report(method, Effect::MenuOpened, observed),
        })
    }

    fn choose(
        &mut self,
        item: ElementRef,
        stop: &dyn Fn() -> bool,
    ) -> Result<GestureReport, GestureError> {
        let Some(menu) = self.menu.as_ref() else {
            return Err(GestureError::StaleTarget);
        };
        let (opener, context, combo, list) =
            (menu.opener.clone(), menu.context, menu.combo, menu.list);
        let element = self.live(item)?;
        let invoke =
            pattern::<IUIAutomationInvokePattern>(&element, UIA_InvokePatternId).map_err(failed)?;
        let select =
            pattern::<IUIAutomationSelectionItemPattern>(&element, UIA_SelectionItemPatternId)
                .map_err(failed)?;
        if invoke.is_none()
            && select.is_none()
            && pattern::<IUIAutomationExpandCollapsePattern>(&element, UIA_ExpandCollapsePatternId)
                .map_err(failed)?
                .is_some()
        {
            // A submenu: opening it is not choosing anything.
            return Err(GestureError::Unavailable);
        }
        if list {
            // A plain list: select the named item itself, never a click on the list.
            let select = select.ok_or(GestureError::Unavailable)?;
            unsafe { select.Select() }.map_err(dispatched)?;
            let observed = wait_for(EFFECT_TIMEOUT, stop, || {
                unsafe { select.CurrentIsSelected() }.is_ok_and(|selected| selected.as_bool())
            });
            self.menu = None;
            return Ok(report(Method::SelectionItem, Effect::ItemChosen, observed));
        }
        let mut led = None;
        let list_item = control_type(&element) == Some(UIA_ListItemControlTypeId);
        let name = unsafe { element.CurrentName() }
            .map(|name| name.to_string())
            .unwrap_or_default();
        let shows_item = || combo_shows(&opener, &name);
        let method = match (invoke, select) {
            (_, Some(select)) if combo => {
                // Selecting a list item through UI Automation can leave a Win32 combo box
                // unaware of the change (no CBN_SELCHANGE), so pick the item the way a
                // user would, and fall back to SelectionItem only when that is refused.
                if !expanded(&opener)
                    && let Ok(Some(expand)) = pattern::<IUIAutomationExpandCollapsePattern>(
                        &opener,
                        UIA_ExpandCollapsePatternId,
                    )
                {
                    let _ = unsafe { expand.Expand() };
                    wait_for(EFFECT_TIMEOUT / 2, stop, || expanded(&opener));
                }
                match self.input_click(&element, Button::Left, 1, true, stop) {
                    Ok(now) => {
                        led = Some(now);
                        Method::Input
                    }
                    Err(GestureError::Unavailable) => {
                        unsafe { select.Select() }.map_err(dispatched)?;
                        if let Ok(Some(expand)) = pattern::<IUIAutomationExpandCollapsePattern>(
                            &opener,
                            UIA_ExpandCollapsePatternId,
                        ) && expanded(&opener)
                        {
                            let _ = unsafe { expand.Collapse() };
                        }
                        Method::SelectionItem
                    }
                    Err(error) => return Err(error),
                }
            }
            (_, Some(select)) if list_item => {
                unsafe { select.Select() }.map_err(dispatched)?;
                Method::SelectionItem
            }
            (Some(invoke), _) => {
                unsafe { invoke.Invoke() }.map_err(dispatched)?;
                Method::Invoke
            }
            (None, Some(select)) => {
                unsafe { select.Select() }.map_err(dispatched)?;
                Method::SelectionItem
            }
            (None, None) => {
                led = Some(self.input_click(&element, Button::Left, 1, true, stop)?);
                Method::Input
            }
        };
        if let (Some(menu), Some(now)) = (self.menu.as_mut(), &led) {
            menu.before.take_foreground(now);
        }
        let Some(OpenMenu { before, .. }) = self.menu.as_ref() else {
            return Err(GestureError::StaleTarget);
        };
        let took_effect = || {
            if combo {
                shows_item() && before.changed_to(&self.session.observe())
            } else {
                before.changed_to(&self.session.observe())
            }
        };
        let observed = wait_for(EFFECT_TIMEOUT, stop, || {
            !self.menu_shown(&opener, context) && took_effect()
        });
        if !observed && self.menu_shown(&opener, context) {
            self.close_menu();
        }
        self.menu = None;
        Ok(report(method, Effect::ItemChosen, observed))
    }

    fn close_menu(&mut self) {
        if let Some(menu) = self.menu.take() {
            self.close(&menu);
        }
    }

    fn is_password(&mut self, field: Field) -> Option<bool> {
        let element = match field {
            Field::Control(target) => self.session.element(target)?,
            Field::Focused => {
                self.receiver = self.focused();
                self.receiver.clone()?
            }
            Field::Receiver => self.receiver.clone()?,
            Field::MenuControl => self
                .menu
                .as_ref()
                .filter(|menu| menu.context)
                .map(|menu| menu.opener.clone())?,
        };
        is_password_field(&element)
    }

    fn bounds(&mut self, element: ElementRef) -> Option<Bounds> {
        self.session.bounds(element, self.menu.is_some())
    }

    fn allow_foreground(&mut self, allowed: bool) {
        self.gesture_foreground = allowed;
    }

    #[allow(private_interfaces)]
    fn foreground_focus(&mut self) -> Option<ForegroundFocus> {
        self.session.foreground_focus()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed gesture pattern call may have acted; a failed check before it sent nothing.
    #[test]
    fn a_failed_pattern_call_may_have_acted_and_a_failed_check_sent_nothing() {
        let timed_out = || windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL);
        assert_eq!(dispatched(timed_out()), GestureError::Interrupted);
        assert_eq!(failed(timed_out()), GestureError::Unavailable);
    }
}
