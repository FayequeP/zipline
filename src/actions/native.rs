use super::{
    SYNTHETIC_INPUT_TAG,
    contract::{Action, ActionError, ActionExecutor, Operation, Receipt, Route},
    input::{self, Held, InputStep, TYPE_GAP, Unplayed},
    is_letter_or_digit,
    messages::{
        MessagedControl, WindowMessage, check_box_toggles_itself, classic_control, window_message,
    },
    receipt_for, spoken_append_needs_separator,
};
use crate::{
    safety::{
        secret_field::{PasswordGuard, PasswordRefused},
        windows::is_password_field,
    },
    uia::{
        contract::UiEvent,
        native::{Session, is_filename_edit},
    },
};
use std::{
    path::PathBuf,
    rc::Rc,
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            E_NOINTERFACE, ERROR_SUCCESS, ERROR_TIMEOUT, GetLastError, HWND, LPARAM, POINT,
            SetLastError, WPARAM,
        },
        UI::{
            Accessibility::*,
            Controls::{BST_CHECKED, BST_UNCHECKED},
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{BSTR, Error, HRESULT, Interface},
};

mod desktop;
mod gesture;
mod protected;
pub use desktop::NativeDesktop;

const LEASE_DURATION: Duration = Duration::from_millis(250);
/// How long a control gets to answer a sent window message before Howl reports that
/// it may have acted anyway.
const MESSAGE_TIMEOUT: u32 = 1_000;
const MAX_SCROLL_LINES: u32 = 32;
const MAX_FALLBACK_TEXT: usize = 2_048;
const MAX_APPEND_DOCUMENT: i32 = 65_536;

fn can_space_after(character: char) -> bool {
    is_letter_or_digit(character) || matches!(character, '.' | '!' | '?' | ',' | ';' | ':')
}

pub struct NativeExecutor {
    session: Rc<Session>,
    menu: Option<gesture::OpenMenu>,
    refused: Option<PasswordRefused>,
    /// Whether gestures may bring the window forward and send input.
    gesture_foreground: bool,
    /// The control that had focus when a gesture last read the focus, for
    /// [`gesture::Field::Receiver`](crate::actions::gesture::Field::Receiver).
    receiver: Option<windows::Win32::UI::Accessibility::IUIAutomationElement>,
}

impl NativeExecutor {
    pub(crate) fn new(session: Rc<Session>) -> Self {
        Self {
            session,
            menu: None,
            refused: None,
            gesture_foreground: true,
            receiver: None,
        }
    }

    /// Why the last action failed when it would have typed into a password field.
    pub fn take_password_refusal(&mut self) -> Option<PasswordRefused> {
        self.refused.take()
    }
}

/// The element dispatch itself, run only after [`PasswordGuard`] let the action through.
struct Dispatch<'a>(&'a NativeExecutor);

impl ActionExecutor for Dispatch<'_> {
    fn execute(&mut self, action: &Action, route: Route) -> Result<Receipt, ActionError> {
        self.0.execute_with(action, route, background)
    }
}

impl ActionExecutor for NativeExecutor {
    fn execute(&mut self, action: &Action, route: Route) -> Result<Receipt, ActionError> {
        self.refused = None;
        if matches!(action.operation, Operation::Explorer(_)) {
            return Err(ActionError::Unavailable);
        }
        if self.session.element(action.target).is_none() {
            return Err(ActionError::StaleTarget);
        }
        let session = self.session.clone();
        let probe = move |target| {
            session
                .element(target)
                .and_then(|element| is_password_field(&element))
        };
        let mut guarded = PasswordGuard::new(Dispatch(self), probe);
        let result = guarded.execute(action, route);
        let refused = guarded.take_refusal();
        self.refused = refused;
        result
    }
}

impl NativeExecutor {
    fn execute_with(
        &self,
        action: &Action,
        route: Route,
        dispatch: impl FnOnce(&IUIAutomationElement, &Operation) -> Result<bool, ActionError>,
    ) -> Result<Receipt, ActionError> {
        let element = self
            .session
            .element(action.target)
            .ok_or(ActionError::StaleTarget)?;
        if !unsafe { element.CurrentIsEnabled() }
            .map_err(action_error)?
            .as_bool()
        {
            return Err(ActionError::Unavailable);
        }
        if let Operation::SetValue(text) | Operation::Append(text) | Operation::AppendSpoken(text) =
            &action.operation
            && text.contains('\0')
        {
            return Err(ActionError::Unavailable);
        }
        if let Operation::Scroll { lines } = action.operation
            && !(1..=MAX_SCROLL_LINES).contains(&lines.unsigned_abs())
        {
            return Err(ActionError::Unavailable);
        }
        let receipt = receipt_for(action);
        let save_button = self.session.save_dialog_button();
        let watch_close = matches!(action.operation, Operation::Invoke | Operation::DoubleClick)
            && save_button.is_some_and(|button| {
                unsafe { element.CurrentNativeWindowHandle() }.ok() == Some(button)
            });
        let filename = matches!(
            action.operation,
            Operation::SetValue(_) | Operation::Append(_) | Operation::AppendSpoken(_)
        ) && save_button.is_some()
            && is_filename_edit(&element);
        let save_path = watch_close
            .then(|| self.session.find_element(is_filename_edit))
            .flatten()
            .and_then(|edit| {
                let value =
                    pattern::<IUIAutomationValuePattern>(&edit, UIA_ValuePatternId).ok()??;
                Some(unsafe { value.CurrentValue() }.ok()?.to_string())
            });
        if watch_close {
            let folder = (!save_path
                .as_ref()
                .is_some_and(|path| std::path::Path::new(path).is_absolute()))
            .then(|| save_dialog_folder(&self.session))
            .flatten();
            self.session.watch_dialog_invoke(
                receipt.expected,
                save_path,
                folder,
                is_notepad_save_dialog(self.session.window),
            );
        }
        let invoke_evidence = if !watch_close
            && matches!(action.operation, Operation::Invoke | Operation::DoubleClick)
        {
            self.session
                .prepare_invoke_evidence(&element, receipt.expected)
        } else if let Operation::SetValue(text) = &action.operation
            && !filename
        {
            self.session
                .prepare_value_evidence(&element, receipt.expected, text)
        } else {
            None
        };
        // UI Automation moves the focus to the element before a pattern call unless told
        // not to, which brings its window to the front. A background-only action must
        // leave the user's focus where it is, so it fails rather than risk that.
        let automation = self
            .session
            .automation
            .cast::<IUIAutomation2>()
            .map_err(action_error)?;
        unsafe { automation.SetAutoSetFocus(route.allows_foreground()) }.map_err(action_error)?;
        let typing = matches!(
            action.operation,
            Operation::SetValue(_) | Operation::Append(_) | Operation::AppendSpoken(_)
        );
        let dispatched = if filename || (route == Route::Drive && typing) {
            Ok(false)
        } else {
            dispatch(&element, &action.operation)
        };
        let acted = match dispatched {
            Ok(true) => true,
            Ok(false) if !filename && !(route == Route::Drive && typing) => {
                self.message(&element, &action.operation)?
            }
            Ok(false) => false,
            Err(error) => return Err(error),
        };
        if acted {
            if let Some(evidence) = invoke_evidence {
                self.session.watch_invoke(evidence);
            }
        } else if route.allows_foreground() {
            self.foreground(
                &element,
                &action.operation,
                receipt.expected,
                route == Route::Drive,
            )?;
        } else {
            return Err(ActionError::NeedsForeground);
        }
        Ok(receipt)
    }
}

fn save_dialog_folder(session: &Session) -> Option<PathBuf> {
    let mut folder = None;
    session.find_element(|element| {
        if unsafe { element.CurrentControlType() }.ok() != Some(UIA_ToolBarControlTypeId) {
            return false;
        }
        folder = unsafe { element.CurrentName() }.ok().and_then(|name| {
            let path = PathBuf::from(name.to_string().strip_prefix("Address: ")?);
            path.is_absolute().then_some(path)
        });
        folder.is_some()
    });
    folder
}

/// The window class name of `handle`, as `GetClassNameW` reports it.
fn class_name(handle: HWND) -> String {
    let mut class = [0; 64];
    let len = unsafe { GetClassNameW(handle, &mut class) };
    String::from_utf16_lossy(&class[..len.max(0) as usize])
}

/// The style bits of `handle` (`GWL_STYLE`).
fn control_style(handle: HWND) -> u32 {
    unsafe { GetWindowLongW(handle, GWL_STYLE) as u32 }
}

fn is_notepad_save_dialog(dialog: HWND) -> bool {
    let Ok(owner) = (unsafe { GetWindow(dialog, GW_OWNER) }) else {
        return false;
    };
    class_name(owner).eq_ignore_ascii_case("Notepad")
}

/// A UI Automation call that acts, failed or timed out: the app may have acted on it
/// before it answered.
fn dispatch_failed(_: Error) -> ActionError {
    ActionError::Interrupted
}

fn action_error(error: Error) -> ActionError {
    if error.code() == HRESULT(UIA_E_ELEMENTNOTAVAILABLE as i32) {
        ActionError::StaleTarget
    } else {
        ActionError::Unavailable
    }
}

fn pattern<T: Interface>(
    element: &IUIAutomationElement,
    id: UIA_PATTERN_ID,
) -> windows::core::Result<Option<T>> {
    match unsafe { element.GetCurrentPatternAs(id) } {
        Ok(pattern) => Ok(Some(pattern)),
        Err(error) if no_pattern(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether a failed pattern lookup is "the element has no such pattern" rather than
/// a real error.
fn no_pattern(error: &Error) -> bool {
    error.code().is_ok()
        || error.code() == E_NOINTERFACE
        || error.code() == HRESULT(UIA_E_NOTSUPPORTED as i32)
        || error.code() == windows::Win32::Foundation::E_POINTER
}

/// Whether UI Automation offers a pattern that this message would bypass: any of
/// Invoke, Toggle or Value except the one the operation itself would have used, which
/// dispatch already tried and found none of. A message is the fallback below the
/// patterns, never a way around one.
fn bypasses_pattern(
    element: &IUIAutomationElement,
    operation: &Operation,
) -> Result<bool, ActionError> {
    let own = match operation {
        Operation::Invoke => UIA_InvokePatternId,
        Operation::Toggle => UIA_TogglePatternId,
        Operation::SetValue(_) => UIA_ValuePatternId,
        _ => return Ok(false),
    };
    for id in [UIA_InvokePatternId, UIA_TogglePatternId, UIA_ValuePatternId] {
        if id == own {
            continue;
        }
        match unsafe { element.GetCurrentPattern(id) } {
            Ok(_) => return Ok(true),
            Err(error) if no_pattern(&error) => {}
            Err(error) => return Err(action_error(error)),
        }
    }
    Ok(false)
}

/// Act on `element` through its UI Automation pattern; `Ok(false)` when it has none. A
/// failed check before the pattern's call sent nothing, as [`action_error`] says; a
/// failed call is [`dispatch_failed`].
fn background(element: &IUIAutomationElement, operation: &Operation) -> Result<bool, ActionError> {
    match operation {
        Operation::Explorer(_) => return Ok(false),
        // Focus needs the keyboard focus, which only the foreground path may take.
        Operation::Focus => return Ok(false),
        // A list, tree or data item's default action is what a double click does;
        // anywhere else the two clicks need the pointer.
        Operation::DoubleClick => {
            let control = unsafe { element.CurrentControlType() }.map_err(action_error)?;
            if control != UIA_ListItemControlTypeId
                && control != UIA_TreeItemControlTypeId
                && control != UIA_DataItemControlTypeId
            {
                return Ok(false);
            }
            let Some(pattern) = pattern::<IUIAutomationInvokePattern>(element, UIA_InvokePatternId)
                .map_err(action_error)?
            else {
                return Ok(false);
            };
            unsafe { pattern.Invoke() }.map_err(dispatch_failed)?;
        }
        Operation::Invoke => {
            let Some(pattern) = pattern::<IUIAutomationInvokePattern>(element, UIA_InvokePatternId)
                .map_err(action_error)?
            else {
                return Ok(false);
            };
            unsafe { pattern.Invoke() }.map_err(dispatch_failed)?;
        }
        Operation::SetValue(text) => {
            let Some(pattern) = pattern::<IUIAutomationValuePattern>(element, UIA_ValuePatternId)
                .map_err(action_error)?
            else {
                return Ok(false);
            };
            unsafe { pattern.SetValue(&BSTR::from(text.as_str())) }.map_err(dispatch_failed)?;
        }
        Operation::Append(text) | Operation::AppendSpoken(text) => {
            let control = unsafe { element.CurrentControlType() }.map_err(action_error)?;
            if (control != UIA_EditControlTypeId && control != UIA_DocumentControlTypeId)
                || unsafe { element.CurrentIsPassword() }
                    .map_err(action_error)?
                    .as_bool()
            {
                return Ok(false);
            }
            let Some(pattern) = pattern::<IUIAutomationValuePattern>(element, UIA_ValuePatternId)
                .map_err(action_error)?
            else {
                return Ok(false);
            };
            if unsafe { pattern.CurrentIsReadOnly() }
                .map_err(action_error)?
                .as_bool()
            {
                return Ok(false);
            }
            let mut value = unsafe { pattern.CurrentValue() }
                .map_err(action_error)?
                .to_string();
            if matches!(operation, Operation::AppendSpoken(_))
                && value.ends_with(can_space_after)
                && spoken_append_needs_separator(text)
            {
                value.push(' ');
            }
            value.push_str(text);
            unsafe { pattern.SetValue(&BSTR::from(value.as_str())) }.map_err(dispatch_failed)?;
        }
        Operation::Toggle => {
            let Some(pattern) = pattern::<IUIAutomationTogglePattern>(element, UIA_TogglePatternId)
                .map_err(action_error)?
            else {
                return Ok(false);
            };
            unsafe { pattern.Toggle() }.map_err(dispatch_failed)?;
        }
        Operation::Select => {
            let Some(pattern) =
                pattern::<IUIAutomationSelectionItemPattern>(element, UIA_SelectionItemPatternId)
                    .map_err(action_error)?
            else {
                return Ok(false);
            };
            unsafe { pattern.Select() }.map_err(dispatch_failed)?;
        }
        Operation::Scroll { lines } => {
            let Some(pattern) = pattern::<IUIAutomationScrollPattern>(element, UIA_ScrollPatternId)
                .map_err(action_error)?
            else {
                return Ok(false);
            };
            let amount = if *lines > 0 {
                ScrollAmount_SmallIncrement
            } else {
                ScrollAmount_SmallDecrement
            };
            for _ in 0..lines.unsigned_abs() {
                unsafe { pattern.Scroll(ScrollAmount_NoAmount, amount) }
                    .map_err(dispatch_failed)?;
            }
        }
    }
    Ok(true)
}

/// Whether `handle` is a control of the target window: a child of it whose owning
/// process is the target's, described by an element of that same process. A top-level
/// window, a child of another window, or a control of another process never is.
fn is_target_control(
    window: HWND,
    target_process: Option<u32>,
    element_process: Option<u32>,
    handle: HWND,
) -> bool {
    if handle.is_invalid() || handle == window || !unsafe { IsChild(window, handle) }.as_bool() {
        return false;
    }
    let mut owner = 0;
    let thread = unsafe { GetWindowThreadProcessId(handle, Some(&mut owner)) };
    thread != 0 && target_process == Some(owner) && element_process == Some(owner)
}

/// Sends one window message to a control of `target`. `Ok(false)` when the control's
/// class or style cannot carry it, when a click would notify a window that is not
/// the target's, and for a check box that did not change. [`ActionError::Interrupted`]
/// is a sent message that timed out, since the control may still act on it.
fn send_control_message(
    target: HWND,
    handle: HWND,
    message: &WindowMessage,
) -> Result<bool, ActionError> {
    let Some(control) = classic_control(&class_name(handle), control_style(handle)) else {
        return Ok(false);
    };
    match message {
        WindowMessage::Click => click_control(target, handle, control),
        WindowMessage::SetText(_) if control != MessagedControl::Edit => Ok(false),
        WindowMessage::SetText(text) => set_control_text(handle, text),
    }
}

/// The parent a click notification may go to: the target window or a descendant of
/// it, in the target's process. A window hierarchy can cross processes, so the
/// recipient is checked and not only the control.
fn notification_parent(target: HWND, handle: HWND) -> Option<HWND> {
    let parent = unsafe { GetParent(handle) }.ok()?;
    let mut target_process = 0;
    let mut parent_process = 0;
    unsafe { GetWindowThreadProcessId(target, Some(&mut target_process)) };
    unsafe { GetWindowThreadProcessId(parent, Some(&mut parent_process)) };
    (target_process != 0
        && parent_process == target_process
        && (parent == target || unsafe { IsChild(target, parent) }.as_bool()))
    .then_some(parent)
}

/// Notifies `parent` of a click on `handle` the way the control itself would after a
/// real click.
fn notify_click(parent: HWND, handle: HWND) -> bool {
    let id = unsafe { GetDlgCtrlID(handle) };
    let command = WPARAM(((BN_CLICKED as usize) << 16) | (id as usize & 0xffff));
    unsafe { PostMessageW(Some(parent), WM_COMMAND, command, LPARAM(handle.0 as isize)) }.is_ok()
}

/// Notifies a control's parent the way the control would after a click, instead of
/// `BM_CLICK`: `BM_CLICK` delivers a simulated mouse press, which moves the keyboard
/// focus in the target window. A check box that toggles itself is set to its toggled
/// state first; a manual one is changed by its app when it handles the notification.
/// A check box whose state did not change is not reported as acted on.
fn click_control(
    target: HWND,
    handle: HWND,
    control: MessagedControl,
) -> Result<bool, ActionError> {
    let Some(parent) = notification_parent(target, handle) else {
        return Ok(false);
    };
    if control != MessagedControl::CheckBox {
        return Ok(notify_click(parent, handle));
    }
    let before = send_bounded(handle, BM_GETCHECK, WPARAM(0), LPARAM(0))?;
    if check_box_toggles_itself(control_style(handle)) {
        let next = if before == BST_CHECKED.0 as usize {
            BST_UNCHECKED
        } else {
            BST_CHECKED
        };
        send_bounded(handle, BM_SETCHECK, WPARAM(next.0 as usize), LPARAM(0))?;
    }
    if !notify_click(parent, handle) {
        return Ok(false);
    }
    if check_state_changed(handle, before)? {
        return Ok(true);
    }
    // The app has the notification and may still change the box: saying "not acted"
    // would let another route click it a second time, and saying "nothing sent" would
    // be false.
    Err(ActionError::Interrupted)
}

/// Waits at most [`MESSAGE_TIMEOUT`] for the check state to leave `before`: an app
/// changes a manual check box only after it handles the notification.
fn check_state_changed(handle: HWND, before: usize) -> Result<bool, ActionError> {
    let deadline = Instant::now() + Duration::from_millis(MESSAGE_TIMEOUT.into());
    loop {
        if send_bounded(handle, BM_GETCHECK, WPARAM(0), LPARAM(0))? != before {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Sends `message` to `handle` and waits at most [`MESSAGE_TIMEOUT`] for it to be
/// handled, returning the control's answer. A timeout is
/// [`ActionError::Interrupted`]: the control may still act on the message.
fn send_bounded(
    handle: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Result<usize, ActionError> {
    let mut result = 0;
    unsafe { SetLastError(ERROR_SUCCESS) };
    let sent = unsafe {
        SendMessageTimeoutW(
            handle,
            message,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            MESSAGE_TIMEOUT,
            Some(&mut result),
        )
    };
    if sent.0 == 0 {
        return if unsafe { GetLastError() } == ERROR_TIMEOUT {
            Err(ActionError::Interrupted)
        } else {
            Ok(0)
        };
    }
    Ok(result)
}

/// `WM_SETTEXT` is sent, not posted: the system copies the string into the target
/// process only for the SendMessage family. It sets the control's text without
/// activating its window or taking focus. A password or read-only edit is never
/// written, even when the caller's own check did not see it.
fn set_control_text(handle: HWND, text: &str) -> Result<bool, ActionError> {
    if control_style(handle) & (ES_PASSWORD | ES_READONLY) as u32 != 0 {
        return Ok(false);
    }
    let mut value: Vec<u16> = text.encode_utf16().collect();
    value.push(0);
    let result = send_bounded(
        handle,
        WM_SETTEXT,
        WPARAM(0),
        LPARAM(value.as_ptr() as isize),
    )?;
    Ok(result != 0)
}

impl NativeExecutor {
    /// Sends a window message to a classic control of the target window when UI
    /// Automation offers no pattern for the operation. The native window class and
    /// style decide, never the element's reported control type. The pointer never
    /// moves and focus is never taken. `Ok(false)` when a pattern exists, no message
    /// applies, or the control is not the target's.
    fn message(
        &self,
        element: &IUIAutomationElement,
        operation: &Operation,
    ) -> Result<bool, ActionError> {
        let handle = unsafe { element.CurrentNativeWindowHandle() }.map_err(action_error)?;
        let element_process = unsafe { element.CurrentProcessId() }
            .ok()
            .and_then(|process| u32::try_from(process).ok());
        if !is_target_control(
            self.session.window,
            self.session.process_id(),
            element_process,
            handle,
        ) {
            return Ok(false);
        }
        if bypasses_pattern(element, operation)? {
            return Ok(false);
        }
        let Some(control) = classic_control(&class_name(handle), control_style(handle)) else {
            return Ok(false);
        };
        let Some(message) = window_message(control, operation) else {
            return Ok(false);
        };
        send_control_message(self.session.window, handle, &message)
    }

    fn foreground(
        &self,
        element: &IUIAutomationElement,
        operation: &Operation,
        expected: UiEvent,
        drive: bool,
    ) -> Result<(), ActionError> {
        if unsafe { element.CurrentIsOffscreen() }
            .map_err(action_error)?
            .as_bool()
        {
            return Err(ActionError::Unavailable);
        }
        if matches!(operation, Operation::Focus) {
            let mut lease = self.focus(element)?;
            // The focus is the point of the action, so the window stays in front.
            lease.restore = false;
            return Ok(());
        }
        if let Operation::SetValue(text) | Operation::Append(text) | Operation::AppendSpoken(text) =
            operation
        {
            let append = !matches!(operation, Operation::SetValue(_));
            let control = unsafe { element.CurrentControlType() }.map_err(action_error)?;
            if (control != UIA_EditControlTypeId
                && control != UIA_DocumentControlTypeId
                && control != UIA_ComboBoxControlTypeId)
                || unsafe { element.CurrentIsPassword() }
                    .map_err(action_error)?
                    .as_bool()
                || text.encode_utf16().count() > MAX_FALLBACK_TEXT
            {
                return Err(ActionError::Unavailable);
            }
            let (key_code, mut expected_text) = if append {
                let current = if let Some(value) =
                    pattern::<IUIAutomationValuePattern>(element, UIA_ValuePatternId)
                        .map_err(action_error)?
                {
                    if unsafe { value.CurrentIsReadOnly() }
                        .map_err(action_error)?
                        .as_bool()
                    {
                        return Err(ActionError::Unavailable);
                    }
                    unsafe { value.CurrentValue() }.map_err(action_error)?
                } else {
                    let document = pattern::<IUIAutomationTextPattern>(element, UIA_TextPatternId)
                        .map_err(action_error)?
                        .ok_or(ActionError::Unavailable)?;
                    let range = unsafe { document.DocumentRange() }.map_err(action_error)?;
                    unsafe { range.GetText(MAX_APPEND_DOCUMENT + 1) }.map_err(action_error)?
                };
                if current.len() > MAX_APPEND_DOCUMENT as usize {
                    return Err(ActionError::Unavailable);
                }
                (VK_END, current.to_vec())
            } else {
                (VK_A, Vec::new())
            };
            let insert_space = matches!(operation, Operation::AppendSpoken(_))
                && char::decode_utf16(
                    expected_text[expected_text.len().saturating_sub(2)..]
                        .iter()
                        .copied(),
                )
                .last()
                .is_some_and(|result| result.is_ok_and(can_space_after))
                && spoken_append_needs_separator(text);
            let typed: String = insert_space
                .then_some(' ')
                .into_iter()
                .chain(text.chars())
                .collect();
            if drive {
                expected_text.extend(typed.encode_utf16());
                let mut steps = vec![
                    InputStep::Press(Held::Key(VK_CONTROL.0)),
                    InputStep::Press(Held::Key(key_code.0)),
                    InputStep::Release(Held::Key(key_code.0)),
                    InputStep::Release(Held::Key(VK_CONTROL.0)),
                ];
                if !append && text.is_empty() {
                    steps.extend([
                        InputStep::Press(Held::Key(VK_BACK.0)),
                        InputStep::Release(Held::Key(VK_BACK.0)),
                    ]);
                }
                steps.push(InputStep::Pause(TYPE_GAP));
                steps.extend(input::typing_steps(&typed).ok_or(ActionError::Unavailable)?);
                let lease = self.focus(element)?;
                return lease.drive(&self.session, expected, expected_text, &steps);
            }
            let utf16 = typed.encode_utf16();
            let mut inputs = vec![
                key(VK_CONTROL, 0, KEYBD_EVENT_FLAGS(0)),
                key(key_code, 0, KEYBD_EVENT_FLAGS(0)),
                key(key_code, 0, KEYEVENTF_KEYUP),
                key(VK_CONTROL, 0, KEYEVENTF_KEYUP),
            ];
            if !append && text.is_empty() {
                inputs.extend([
                    key(VK_BACK, 0, KEYBD_EVENT_FLAGS(0)),
                    key(VK_BACK, 0, KEYEVENTF_KEYUP),
                ]);
            }
            for unit in utf16 {
                expected_text.push(unit);
                inputs.extend([
                    key(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE),
                    key(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
                ]);
            }
            let lease = self.focus(element)?;
            return lease.send_and_wait(&self.session, expected, Some(expected_text), &inputs);
        }

        let mut point = POINT::default();
        let lease = ForegroundLease::acquire(self.session.window)?;
        if !unsafe { element.GetClickablePoint(&mut point) }
            .map_err(action_error)?
            .as_bool()
            || unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) } != lease.window
        {
            return Err(ActionError::Unavailable);
        }
        let hit =
            unsafe { self.session.automation.ElementFromPoint(point) }.map_err(action_error)?;
        if !unsafe { self.session.automation.CompareElements(element, &hit) }
            .map_err(action_error)?
            .as_bool()
        {
            return Err(ActionError::Unavailable);
        }
        let (x, y) = absolute_point(point)?;
        let move_mouse = mouse(
            x,
            y,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        );
        if let Operation::Scroll { lines } = operation {
            lease.send_and_wait(
                &self.session,
                expected,
                None,
                &[
                    move_mouse,
                    mouse(0, 0, (-120 * lines) as u32, MOUSEEVENTF_WHEEL),
                ],
            )
        } else {
            let mut inputs = vec![move_mouse];
            let clicks = if matches!(operation, Operation::DoubleClick) {
                2
            } else {
                1
            };
            for _ in 0..clicks {
                inputs.push(mouse(0, 0, 0, MOUSEEVENTF_LEFTDOWN));
                inputs.push(mouse(0, 0, 0, MOUSEEVENTF_LEFTUP));
            }
            lease.send_and_wait(&self.session, expected, None, &inputs)
        }
    }
}

impl NativeExecutor {
    /// Bring the window forward and focus `element` in it.
    fn focus(&self, element: &IUIAutomationElement) -> Result<ForegroundLease, ActionError> {
        let lease = ForegroundLease::acquire(self.session.window)?;
        unsafe { element.SetFocus() }.map_err(action_error)?;
        let focused =
            unsafe { self.session.automation.GetFocusedElement() }.map_err(action_error)?;
        if !unsafe { self.session.automation.CompareElements(element, &focused) }
            .map_err(action_error)?
            .as_bool()
        {
            return Err(ActionError::Unavailable);
        }
        Ok(lease)
    }
}

struct ForegroundLease {
    window: HWND,
    previous: HWND,
    start: Instant,
    duration: Duration,
    restore: bool,
}

impl ForegroundLease {
    fn acquire(window: HWND) -> Result<Self, ActionError> {
        Self::acquire_for(window, LEASE_DURATION)
    }

    fn acquire_for(window: HWND, duration: Duration) -> Result<Self, ActionError> {
        let start = Instant::now();
        let previous = unsafe { GetForegroundWindow() };
        if unsafe { IsIconic(window) }.as_bool() {
            return Err(ActionError::Unavailable);
        }
        let lease = Self {
            window,
            previous,
            start,
            duration,
            restore: true,
        };
        if previous != window {
            unsafe { SetForegroundWindow(window) }
                .ok()
                .map_err(action_error)?;
            while unsafe { GetForegroundWindow() } != window && start.elapsed() < duration {
                thread::sleep(Duration::from_millis(5));
            }
        }
        lease.check()?;
        Ok(lease)
    }

    fn check(&self) -> Result<(), ActionError> {
        if self.start.elapsed() >= self.duration || unsafe { GetForegroundWindow() } != self.window
        {
            return Err(ActionError::Unavailable);
        }
        Ok(())
    }

    fn send_and_wait(
        mut self,
        session: &Session,
        expected: UiEvent,
        value: Option<Vec<u16>>,
        inputs: &[INPUT],
    ) -> Result<(), ActionError> {
        if user_input_held() {
            return Err(ActionError::Unavailable);
        }
        self.check()?;
        let evidence = session.watch_input(expected, value);
        if let Err(error) = self.check() {
            session.stop_watching_input();
            return Err(error);
        }
        let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
        if sent != 0 {
            // Queued input cannot be recalled. Without evidence, don't direct it at another window.
            self.restore = sent as usize == inputs.len()
                && evidence
                    .recv_timeout(self.duration.saturating_sub(self.start.elapsed()))
                    .is_ok();
        }
        session.stop_watching_input();
        ActionError::from_sent(sent as usize, inputs.len())
    }
}

impl ForegroundLease {
    /// Play `steps` in the leased window with [`input::drive`]: they stop before any key
    /// once the window leaves the front or the user stops or pauses the command, and the
    /// keys Howl holds are let go.
    fn drive(
        mut self,
        session: &Session,
        expected: UiEvent,
        value: Vec<u16>,
        steps: &[InputStep],
    ) -> Result<(), ActionError> {
        self.check()?;
        let window = self.window;
        let typed = steps
            .iter()
            .filter(|step| matches!(step, InputStep::Type(_)));
        let deadline = Instant::now() + TYPE_GAP * 4 * (typed.count() as u32 + 1) + LEASE_DURATION;
        let evidence = session.watch_input(expected, Some(value));
        let played = input::drive(
            &mut gesture::Sink { window },
            steps,
            &|| unsafe { GetForegroundWindow() } == window,
            &|| !user_input_held(),
            deadline,
        );
        self.restore = played.is_ok() && evidence.recv_timeout(LEASE_DURATION).is_ok();
        session.stop_watching_input();
        played.map_err(|Unplayed { sent, .. }| match sent {
            true => ActionError::Interrupted,
            false => ActionError::Unavailable,
        })
    }
}

impl Drop for ForegroundLease {
    fn drop(&mut self) {
        if self.restore
            && !self.previous.is_invalid()
            && self.previous != self.window
            && unsafe { GetForegroundWindow() } == self.window
        {
            unsafe {
                let _ = SetForegroundWindow(self.previous);
            }
        }
    }
}

/// The user is holding a modifier key or mouse button, so synthesized input would combine
/// with theirs.
fn user_input_held() -> bool {
    [
        VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN, VK_LBUTTON, VK_RBUTTON, VK_MBUTTON,
    ]
    .iter()
    .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0)
}

fn absolute_point(point: POINT) -> Result<(i32, i32), ActionError> {
    let convert = |point, origin, size| {
        let coordinate = i64::from(point) - i64::from(unsafe { GetSystemMetrics(origin) });
        let size = i64::from(unsafe { GetSystemMetrics(size) });
        if !(0..size).contains(&coordinate) {
            return Err(ActionError::Unavailable);
        }
        Ok(((coordinate * 65_536 + size - 1) / size).min(65_535) as i32)
    };
    Ok((
        convert(point.x, SM_XVIRTUALSCREEN, SM_CXVIRTUALSCREEN)?,
        convert(point.y, SM_YVIRTUALSCREEN, SM_CYVIRTUALSCREEN)?,
    ))
}

fn mouse(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                dwExtraInfo: SYNTHETIC_INPUT_TAG,
                ..Default::default()
            },
        },
    }
}

fn key(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                dwExtraInfo: SYNTHETIC_INPUT_TAG,
                ..Default::default()
            },
        },
    }
}

#[cfg(test)]
mod tests;
