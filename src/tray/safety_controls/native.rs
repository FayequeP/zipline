//! The safety controls on a Windows desktop: a small Stop bar that takes clicks without
//! taking focus, with Go and Skip for a step shown in preview, low-level input hooks that
//! pause a command when the user touches the mouse or keyboard, release of any key or
//! button Howl left held, a confirmation box that cancels itself when nobody answers,
//! and a background job's question, which opens without taking the focus.
//!
//! The overlay's outline and label let clicks through to the app underneath, so they
//! cannot hold a button. The Stop bar is its own topmost, non-activating tool window in
//! the corner of the work area above the tray: always in the same place, reachable with
//! one click, and clicking it never moves focus away from the app Howl is driving.

use super::{
    Held, HeldInputs, Input, InputWatch, MouseButton, PAUSED_TEXT, PREVIEW_TEXT, PauseLatch,
    StopCheck, TaskControls, VK_ESCAPE, ask_timed, bar_origin, confirm_caption, confirm_note,
    from_pen_or_touch, howl_input, seconds_left,
};
use crate::activity_log::Answer;
use howlpc::actions::{SYNTHETIC_INPUT_TAG, is_synthetic_input};
use std::{
    mem::size_of,
    path::Path,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_WINDOW, CreateFontW, DEFAULT_CHARSET,
            DEFAULT_PITCH, DT_CALCRECT, DT_NOPREFIX, DT_WORDBREAK, DeleteObject, DrawTextW,
            FW_NORMAL, FW_SEMIBOLD, GetDC, GetSysColorBrush, HFONT, OUT_DEFAULT_PRECIS, ReleaseDC,
            SelectObject,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
        },
        UI::{
            HiDpi::GetDpiForSystem,
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS,
                KEYBDINPUT, KEYEVENTF_KEYUP, MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTUP,
                MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
                VK_CONTROL, VK_LBUTTON, VK_LCONTROL, VK_LMENU, VK_MBUTTON, VK_MENU, VK_RBUTTON,
                VK_RCONTROL, VK_RMENU, VK_SPACE,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, PCWSTR, w},
};

/// Posted to the owner window when the user touched the mouse or keyboard.
pub const PAUSE_EVENT: u32 = WM_APP + 9;
/// Posted to the owner window when the user chose Continue on the Stop bar.
pub const RESUME_EVENT: u32 = WM_APP + 10;
/// Posted to the owner window when the user chose Go or Skip for a step in preview.
const GO_EVENT: u32 = WM_APP + 11;
const SKIP_EVENT: u32 = WM_APP + 12;
/// Posted to the owner window when typing in front ended early and paused the command.
const INTERRUPTED_EVENT: u32 = WM_APP + 13;
/// Posted to the owner window when typing in front starts or ends.
const DRIVE_EVENT: u32 = WM_APP + 14;

const BAR_CLASS: PCWSTR = w!("HowlPCSafetyBar");
const CONTINUE_ID: usize = 1;
const STOP_ID: usize = 2;
const GO_ID: usize = 3;
const SKIP_ID: usize = 4;
/// The bar's size and margin at 96 DPI.
const BAR_SIZE: (i32, i32) = (440, 40);
const BAR_MARGIN: i32 = 12;
const SS_CENTERIMAGE: u32 = 0x0200;
const SS_ENDELLIPSIS: u32 = 0x4000;
const CONFIRM_TICK_MS: u32 = 250;

static OWNER: AtomicIsize = AtomicIsize::new(0);
static STOP_MESSAGE: AtomicU32 = AtomicU32::new(0);
static WATCH: Mutex<Option<InputWatch>> = Mutex::new(None);
static HELD: Mutex<HeldInputs> = Mutex::new(HeldInputs(Vec::new()));
/// A pause was posted and not yet answered, so the hooks post no more.
static PAUSE_POSTED: AtomicBool = AtomicBool::new(false);
/// A confirmation box is open: the command waits for the user's answer, so moving the
/// pointer to the box and answering it is not a touch. A click or key elsewhere still is.
static ASKING: AtomicBool = AtomicBool::new(false);
static CLOCK: OnceLock<Instant> = OnceLock::new();
static CONFIRMING: Mutex<Option<Confirming>> = Mutex::new(None);
static CONTROLS: Mutex<Option<Arc<TaskControls>>> = Mutex::new(None);
/// Stop, pause and Continue that took effect and still need the tray to show them.
static PENDING: AtomicU8 = AtomicU8::new(0);
static BAR_LABEL: AtomicIsize = AtomicIsize::new(0);
static BAR_RESUME: AtomicIsize = AtomicIsize::new(0);
static BAR_GO: AtomicIsize = AtomicIsize::new(0);
static BAR_SKIP: AtomicIsize = AtomicIsize::new(0);
const PENDING_STOP: u8 = 1;
const PENDING_PAUSE: u8 = 2;
const PENDING_RESUME: u8 = 4;

/// What took effect since the tray last looked, for it to show and log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pending {
    pub stop: bool,
    pub pause: bool,
    pub resume: bool,
}

pub fn take_pending() -> Pending {
    let bits = PENDING.swap(0, Ordering::SeqCst);
    Pending {
        stop: bits & PENDING_STOP != 0,
        pause: bits & PENDING_PAUSE != 0,
        resume: bits & PENDING_RESUME != 0,
    }
}

fn controls() -> Option<Arc<TaskControls>> {
    CONTROLS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Call from the owner window's procedure. Stop, pause and Continue take effect here, in
/// whichever message loop dispatches them: the tray's own, a menu's or a message box's.
/// Returns true for a message it handled; the tray then shows the change through
/// [`take_pending`] once its own loop runs again.
pub fn handle_message(message: u32) -> bool {
    let Some(controls) = controls() else {
        return false;
    };
    let stop = STOP_MESSAGE.load(Ordering::SeqCst);
    if message == stop && stop != 0 {
        controls.request_stop();
        controls.note_asking_stop();
        release_held();
        PENDING.fetch_or(PENDING_STOP, Ordering::SeqCst);
    } else if message == PAUSE_EVENT {
        if controls.pause.touched() || controls.pause.is_paused() {
            release_held();
            set_bar_paused(true);
            PENDING.fetch_or(PENDING_PAUSE, Ordering::SeqCst);
        } else {
            PAUSE_POSTED.store(false, Ordering::SeqCst);
        }
    } else if message == INTERRUPTED_EVENT {
        if controls.pause.is_paused() {
            set_bar_paused(true);
            PENDING.fetch_or(PENDING_PAUSE, Ordering::SeqCst);
        }
    } else if message == DRIVE_EVENT {
        if !controls.pause.is_paused() && !controls.step.is_waiting() {
            set_bar_previewing(false);
        }
    } else if message == RESUME_EVENT {
        if controls.pause.resume() {
            *WATCH.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(InputWatch::after_continue(now_ms(), cursor()));
            PAUSE_POSTED.store(false, Ordering::SeqCst);
            set_bar_paused(false);
            PENDING.fetch_or(PENDING_RESUME, Ordering::SeqCst);
        }
    } else if message == GO_EVENT || message == SKIP_EVENT {
        if controls.step.answer(message == GO_EVENT) {
            // The hand that clicked settles before the step's outline can pause it.
            *WATCH.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(InputWatch::after_continue(now_ms(), cursor()));
            set_bar_previewing(false);
        }
    } else {
        return false;
    }
    true
}

/// Continue as the bar's button does, from anywhere: the owner window's loop resumes
/// the pause, shows it, and lets the next touch pause again. False when there is no
/// window to take it, so the caller can resume directly.
pub fn continue_command() -> bool {
    let owner = OWNER.load(Ordering::SeqCst);
    if owner == 0 {
        return false;
    }
    unsafe {
        PostMessageW(
            Some(HWND(owner as *mut _)),
            RESUME_EVENT,
            WPARAM(0),
            LPARAM(0),
        )
        .is_ok()
    }
}

fn set_bar_paused(paused: bool) {
    let label = BAR_LABEL.load(Ordering::SeqCst);
    let resume = BAR_RESUME.load(Ordering::SeqCst);
    if label == 0 || resume == 0 {
        return;
    }
    unsafe {
        let text: Vec<u16> = if paused { PAUSED_TEXT } else { working_text() }
            .encode_utf16()
            .chain([0])
            .collect();
        let _ = SetWindowTextW(HWND(label as *mut _), PCWSTR(text.as_ptr()));
        let _ = ShowWindow(
            HWND(resume as *mut _),
            if paused { SW_SHOWNA } else { SW_HIDE },
        );
    }
}

/// Show or hide Go and Skip, and the label that goes with them.
fn set_bar_previewing(previewing: bool) {
    let [label, go, skip] =
        [&BAR_LABEL, &BAR_GO, &BAR_SKIP].map(|handle| handle.load(Ordering::SeqCst));
    if label == 0 || go == 0 || skip == 0 {
        return;
    }
    unsafe {
        let text: Vec<u16> = if previewing {
            PREVIEW_TEXT
        } else {
            working_text()
        }
        .encode_utf16()
        .chain([0])
        .collect();
        let label = HWND(label as *mut _);
        let _ = SetWindowTextW(label, PCWSTR(text.as_ptr()));
        let dpi = GetDpiForSystem() as i32;
        let width = if previewing {
            LABEL_WIDTH_PREVIEWING
        } else {
            LABEL_WIDTH
        };
        let _ = SetWindowPos(
            label,
            None,
            0,
            0,
            (width * dpi + 48) / 96,
            (LABEL_HEIGHT * dpi + 48) / 96,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let shown = if previewing { SW_SHOWNA } else { SW_HIDE };
        let _ = ShowWindow(HWND(go as *mut _), shown);
        let _ = ShowWindow(HWND(skip as *mut _), shown);
    }
}

fn now_ms() -> u32 {
    CLOCK.get_or_init(Instant::now).elapsed().as_millis() as u32
}

fn cursor() -> Option<(i32, i32)> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }
        .ok()
        .map(|()| (point.x, point.y))
}

/// Howl is typing in front now.
static DRIVING: AtomicBool = AtomicBool::new(false);

/// What typing in front checks between keys: the running request's Stop and pause.
struct TrayDrive(Arc<TaskControls>);

impl howlpc::actions::input::DriveControl for TrayDrive {
    fn halted(&self) -> bool {
        self.0.drive_halted()
    }

    fn driving(&self, on: bool) {
        DRIVING.store(on, Ordering::SeqCst);
        post_to_owner(DRIVE_EVENT);
    }

    fn interrupted(&self) {
        if self.0.drive_interrupted() {
            post_to_owner(INTERRUPTED_EVENT);
        }
    }
}

fn post_to_owner(message: u32) {
    let owner = OWNER.load(Ordering::SeqCst);
    if owner != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(owner as *mut _)), message, WPARAM(0), LPARAM(0));
        }
    }
}

fn working_text() -> &'static str {
    super::working_text(DRIVING.load(Ordering::SeqCst))
}

/// The Stop bar and the input hooks, owned by the tray's window thread.
pub struct SafetyControls {
    owner: HWND,
    bar: Option<Bar>,
    hooks: Option<Hooks>,
    /// Whether the bar shows, and then whether it shows Continue and Go and Skip.
    shown: Option<(bool, bool)>,
}

impl SafetyControls {
    /// `stop_message` is what the Stop button posts to `owner`: the same message the
    /// double-Esc stop key posts, so both stop a command the same way. The owner's window
    /// procedure passes its messages to [`handle_message`].
    pub fn new(owner: HWND, stop_message: u32, controls: Arc<TaskControls>) -> Self {
        OWNER.store(owner.0 as isize, Ordering::SeqCst);
        STOP_MESSAGE.store(stop_message, Ordering::SeqCst);
        howlpc::actions::input::set_drive_control(Some(Arc::new(TrayDrive(controls.clone()))));
        *CONTROLS.lock().unwrap_or_else(PoisonError::into_inner) = Some(controls);
        Self {
            owner,
            bar: None,
            hooks: None,
            shown: None,
        }
    }

    /// Ask a saved-task replay's step question with [`confirm_timed`]. The replay is still
    /// working while the box is open, so the pause latch stays armed and a pause from
    /// before the question still holds the step after it, until Continue or Stop.
    pub unsafe fn confirm_replay_step(
        &mut self,
        question: &str,
        limit: Duration,
        pause: &PauseLatch,
        stop: &StopCheck,
        settle: impl FnOnce(),
    ) -> Answer {
        self.sync(true, true, pause);
        unsafe { confirm_timed(self.owner, question, limit, stop, settle) }
    }

    /// Match the controls to the command: the bar shows while a command listens or runs,
    /// and touching the mouse or keyboard pauses it only while it acts.
    pub fn sync(&mut self, active: bool, working: bool, pause: &PauseLatch) {
        if working {
            pause.arm();
            if self.hooks.is_none() {
                self.hooks = Hooks::install(InputWatch::new(now_ms(), cursor()));
            }
        } else {
            pause.disarm();
            self.hooks = None;
            if let Some(controls) = controls() {
                controls.dispatch.clear();
            }
        }
        let previewing = controls().is_some_and(|controls| controls.step.is_waiting());
        let wanted = active.then(|| (pause.is_paused(), previewing));
        // Each step shown in preview shows Go and Skip again, even after the last step's
        // answer hid them.
        if wanted == self.shown && !previewing {
            return;
        }
        self.shown = wanted;
        match wanted {
            Some((paused, previewing)) => {
                if self.bar.is_none() {
                    self.bar = unsafe { Bar::create(self.owner) };
                }
                if let Some(bar) = &self.bar {
                    unsafe { bar.show(paused, previewing) };
                }
            }
            None => {
                if let Some(bar) = &self.bar {
                    unsafe { bar.hide() };
                }
            }
        }
    }

    /// Where the Stop bar is on screen while it shows, so a menu can open clear of it.
    pub fn bar_rect(&self) -> Option<RECT> {
        let bar = self.bar.as_ref().filter(|_| self.shown.is_some())?;
        let mut rect = RECT::default();
        unsafe { GetWindowRect(bar.window, &mut rect) }
            .ok()
            .map(|()| rect)
    }

    /// The command is being stopped: let go of anything Howl still holds.
    pub fn stopping(&mut self) {
        release_held();
    }
}

impl Drop for SafetyControls {
    fn drop(&mut self) {
        self.hooks = None;
        self.bar = None;
        howlpc::actions::input::set_drive_control(None);
        OWNER.store(0, Ordering::SeqCst);
        SHORTCUT_DOWN.store(0, Ordering::SeqCst);
        CONTROLS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

struct Hooks {
    mouse: Option<HHOOK>,
    keyboard: Option<HHOOK>,
}

impl Hooks {
    fn install(watch: InputWatch) -> Option<Self> {
        *WATCH.lock().unwrap_or_else(PoisonError::into_inner) = Some(watch);
        *HELD.lock().unwrap_or_else(PoisonError::into_inner) = HeldInputs::default();
        PAUSE_POSTED.store(false, Ordering::SeqCst);
        unsafe {
            let instance = GetModuleHandleW(None)
                .ok()
                .map(|module| HINSTANCE(module.0));
            let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), instance, 0).ok();
            let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), instance, 0).ok();
            (mouse.is_some() || keyboard.is_some()).then_some(Self { mouse, keyboard })
        }
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        unsafe {
            for hook in [self.mouse, self.keyboard].into_iter().flatten() {
                let _ = UnhookWindowsHookEx(hook);
            }
        }
        *WATCH.lock().unwrap_or_else(PoisonError::into_inner) = None;
        // The command ended: nothing Howl pressed may stay down.
        release_held();
    }
}

/// `tagged`: the event carries the action layer's tag, so Howl sent it. `injected`:
/// software sent it rather than a mouse or keyboard. `to_howl`: a click or key that went
/// to one of Howl's own windows (see [`aimed_at_howl`]).
fn observe(
    input: Option<Input>,
    held: Option<(Held, bool)>,
    tagged: bool,
    injected: bool,
    to_howl: bool,
) {
    if let Some((key, down)) = held {
        if let Held::Key(key) = key {
            shortcut_key(u16::try_from(key).unwrap_or_default(), down);
        }
        // Only keys and buttons Howl itself pressed are ever released by Howl.
        HELD.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .observe(key, down, tagged);
    }
    let Some(input) = input else {
        return;
    };
    if ASKING.load(Ordering::SeqCst) && (to_howl || matches!(input, Input::MouseMove { .. })) {
        return;
    }
    // A step shown in preview runs nothing until Go, so the user may look around and
    // reach for Go meanwhile without pausing it.
    if controls().is_some_and(|controls| controls.step.is_waiting()) {
        return;
    }
    let ours = to_howl
        || howl_input(tagged, injected, || {
            controls().is_some_and(|controls| controls.dispatch.covers(Instant::now()))
        })
        || howl_shortcut(input);
    let touched = WATCH
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
        .is_some_and(|watch| watch.touched(input, now_ms(), ours));
    // While Howl types in front, the user's Esc pauses the command too; Esc twice stops it.
    let touched =
        touched || (!ours && input == Input::KeyDown(VK_ESCAPE) && DRIVING.load(Ordering::SeqCst));
    if touched {
        post_pause();
    }
}

const SHORTCUT_CTRL: u32 = 1;
const SHORTCUT_ALT: u32 = 2;

/// The talk shortcut's Ctrl and Alt, as the hook has seen them go down and up. The hook
/// learns of a keydown before Windows updates that key's async state, so Space's own
/// press cannot be read there; the keys pressed before it can.
static SHORTCUT_DOWN: AtomicU32 = AtomicU32::new(0);

fn shortcut_bit(key: u16) -> u32 {
    match key {
        k if k == VK_CONTROL.0 || k == VK_LCONTROL.0 || k == VK_RCONTROL.0 => SHORTCUT_CTRL,
        k if k == VK_MENU.0 || k == VK_LMENU.0 || k == VK_RMENU.0 => SHORTCUT_ALT,
        _ => 0,
    }
}

/// Keep track of the talk shortcut's modifiers as the hook sees each key.
fn shortcut_key(key: u16, down: bool) {
    let bit = shortcut_bit(key);
    if bit == 0 {
        return;
    }
    if down {
        SHORTCUT_DOWN.fetch_or(bit, Ordering::SeqCst);
    } else {
        SHORTCUT_DOWN.fetch_and(!bit, Ordering::SeqCst);
    }
}

fn shortcut_held() -> bool {
    let tracked = SHORTCUT_DOWN.load(Ordering::SeqCst);
    let down = |modifier: u16, bit: u32| {
        tracked & bit != 0 || unsafe { GetAsyncKeyState(modifier.into()) }.is_negative()
    };
    down(VK_CONTROL.0, SHORTCUT_CTRL) && down(VK_MENU.0, SHORTCUT_ALT)
}

/// Whether `input` is a key of Howl's talk shortcut (Ctrl+Alt+Space), which the user
/// presses to give a command or a correction, never to take a running one back. A
/// modifier alone is no reach for the controls either.
fn howl_shortcut(input: Input) -> bool {
    let Input::KeyDown(key) = input else {
        return false;
    };
    let key = u16::try_from(key).unwrap_or_default();
    let modifiers = [
        VK_CONTROL,
        VK_MENU,
        VK_LCONTROL,
        VK_RCONTROL,
        VK_LMENU,
        VK_RMENU,
    ];
    if modifiers.iter().any(|modifier| modifier.0 == key) {
        return true;
    }
    // Space is the key being reported, so it is down; Ctrl and Alt were pressed
    // before it.
    key == VK_SPACE.0 && shortcut_held()
}

/// Pause the command as for any touch: the latch at once, so typing in front halts
/// before its next key, and the bar once the owner window runs the posted message.
fn post_pause() {
    if let Some(controls) = controls() {
        controls.pause.touched();
    }
    if PAUSE_POSTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let owner = OWNER.load(Ordering::SeqCst);
    if owner != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(owner as *mut _)),
                PAUSE_EVENT,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// See [`InputWatch::moved_off`]. When the pointer moved off, the command pauses as
/// for any touch.
pub fn pointer_moved_off() -> bool {
    let moved_off = WATCH
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_some_and(InputWatch::moved_off);
    if moved_off {
        post_pause();
    }
    moved_off
}

/// Sees every mouse event and always passes it on.
unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let event = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            // The action layer's tag marks Howl's own input. Other injected input, such
            // as the On-Screen Keyboard or a remote-desktop tool, is the user's unless it
            // arrives while Howl dispatches its own action. Touch and pen taps arrive
            // injected too, but they are the user's hand like a mouse.
            let tagged = is_synthetic_input(event.dwExtraInfo);
            let injected =
                event.flags & LLMHF_INJECTED != 0 && !from_pen_or_touch(event.dwExtraInfo);
            let button = |button, down| Some((Held::Button(button), down));
            let (input, held) = match wparam.0 as u32 {
                WM_MOUSEMOVE => (
                    Some(Input::MouseMove {
                        x: event.pt.x,
                        y: event.pt.y,
                    }),
                    None,
                ),
                WM_LBUTTONDOWN => (Some(Input::MouseButton), button(MouseButton::Left, true)),
                WM_RBUTTONDOWN => (Some(Input::MouseButton), button(MouseButton::Right, true)),
                WM_MBUTTONDOWN => (Some(Input::MouseButton), button(MouseButton::Middle, true)),
                WM_XBUTTONDOWN => (Some(Input::MouseButton), None),
                WM_LBUTTONUP => (None, button(MouseButton::Left, false)),
                WM_RBUTTONUP => (None, button(MouseButton::Right, false)),
                WM_MBUTTONUP => (None, button(MouseButton::Middle, false)),
                WM_MOUSEWHEEL | WM_MOUSEHWHEEL => (Some(Input::Wheel), None),
                _ => (None, None),
            };
            let to_howl = aimed_at_howl(input, || WindowFromPoint(event.pt));
            observe(input, held, tagged, injected, to_howl);
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

/// Sees every key and always passes it on, so the app in front still gets it.
unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let key = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let tagged = is_synthetic_input(key.dwExtraInfo);
            let injected = key.flags.contains(LLKHF_INJECTED);
            match wparam.0 as u32 {
                WM_KEYDOWN | WM_SYSKEYDOWN => observe(
                    Some(Input::KeyDown(key.vkCode)),
                    Some((Held::Key(key.vkCode), true)),
                    tagged,
                    injected,
                    howl_window(GetForegroundWindow()),
                ),
                WM_KEYUP | WM_SYSKEYUP => observe(
                    None,
                    Some((Held::Key(key.vkCode), false)),
                    tagged,
                    injected,
                    false,
                ),
                _ => {}
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

/// Whether a mouse event went to one of Howl's own windows: only a button press goes to
/// the window under the pointer. A wheel goes where Windows routes it, often the focused
/// app, so it never counts as Howl's.
fn aimed_at_howl(input: Option<Input>, window_at_pointer: impl FnOnce() -> HWND) -> bool {
    input == Some(Input::MouseButton) && howl_window(window_at_pointer())
}

/// Whether `window` belongs to one of Howl's own windows that take input: a confirmation
/// box, the Stop bar or the command box. The click-through outline and label do not
/// count: a click on them lands in the app underneath.
fn howl_window(window: HWND) -> bool {
    unsafe {
        let root = GetAncestor(window, GA_ROOT);
        if root.is_invalid() {
            return false;
        }
        let mut process = 0u32;
        GetWindowThreadProcessId(root, Some(&mut process));
        process == GetCurrentProcessId()
            && GetWindowLongW(root, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 == 0
    }
}

/// Let go of every key and button Howl's own input pressed and that is still down.
/// Release what Howl's input still holds. While a gesture is playing its input, it
/// owns what it holds: it sees the stop or pause itself, cancels (a drag sends Escape
/// and returns to its start) and releases, so releasing here would drop at the pointer.
fn release_held() {
    if howlpc::actions::input::playing() {
        return;
    }
    let held = HELD.lock().unwrap_or_else(PoisonError::into_inner).take();
    let inputs: Vec<INPUT> = held
        .into_iter()
        .filter_map(|held| {
            let virtual_key = match held {
                Held::Key(key) => key as u16,
                Held::Button(MouseButton::Left) => VK_LBUTTON.0,
                Held::Button(MouseButton::Right) => VK_RBUTTON.0,
                Held::Button(MouseButton::Middle) => VK_MBUTTON.0,
            };
            if unsafe { GetAsyncKeyState(i32::from(virtual_key)) } >= 0 {
                return None;
            }
            Some(match held {
                Held::Key(_) => key_up(virtual_key),
                Held::Button(button) => mouse_up(match button {
                    MouseButton::Left => MOUSEEVENTF_LEFTUP,
                    MouseButton::Right => MOUSEEVENTF_RIGHTUP,
                    MouseButton::Middle => MOUSEEVENTF_MIDDLEUP,
                }),
            })
        })
        .collect();
    if !inputs.is_empty() {
        unsafe {
            SendInput(&inputs, size_of::<INPUT>() as i32);
        }
    }
}

fn key_up(virtual_key: u16) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(virtual_key),
                wScan: 0,
                dwFlags: KEYBD_EVENT_FLAGS(KEYEVENTF_KEYUP.0),
                time: 0,
                dwExtraInfo: SYNTHETIC_INPUT_TAG,
            },
        },
    }
}

fn mouse_up(flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: SYNTHETIC_INPUT_TAG,
            },
        },
    }
}

/// The Stop bar: a line of text, Continue (only while paused), Go and Skip (only while a
/// step shown in preview waits) and Stop, which keeps its place so a pause that starts
/// while the pointer travels to it cannot move it away.
struct Bar {
    window: HWND,
    label: HWND,
    resume: HWND,
    font: HFONT,
}

/// The label's size at 96 DPI, narrower while Go and Skip show beside it.
const LABEL_WIDTH: i32 = 284;
const LABEL_WIDTH_PREVIEWING: i32 = 162;
const LABEL_HEIGHT: i32 = 38;

impl Bar {
    unsafe fn create(owner: HWND) -> Option<Self> {
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None).ok()?.0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(bar_proc),
                hInstance: instance,
                hCursor: LoadCursorW(None, IDC_ARROW).ok()?,
                hbrBackground: GetSysColorBrush(COLOR_WINDOW),
                lpszClassName: BAR_CLASS,
                ..Default::default()
            };
            // A second registration fails harmlessly when the bar is created again.
            RegisterClassW(&class);
            let dpi = GetDpiForSystem() as i32;
            let scale = |value: i32| (value * dpi + 48) / 96;
            let window = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                BAR_CLASS,
                w!("Howl · Stop"),
                WS_POPUP | WS_BORDER,
                0,
                0,
                scale(BAR_SIZE.0),
                scale(BAR_SIZE.1),
                Some(owner),
                None,
                Some(instance),
                None,
            )
            .ok()?;
            let font = CreateFontW(
                -scale(14),
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                DEFAULT_PITCH.0.into(),
                w!("Segoe UI"),
            );
            let child = |class: PCWSTR, text: PCWSTR, style: u32, rect: [i32; 4], id: usize| {
                let [x, y, width, height] = rect.map(scale);
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class,
                    text,
                    WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                    x,
                    y,
                    width,
                    height,
                    Some(window),
                    Some(HMENU(id as *mut _)),
                    Some(instance),
                    None,
                )
                .ok()?;
                SendMessageW(
                    hwnd,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
                Some(hwnd)
            };
            let label = child(
                w!("STATIC"),
                PCWSTR::null(),
                SS_CENTERIMAGE | SS_ENDELLIPSIS,
                [12, 0, LABEL_WIDTH, LABEL_HEIGHT],
                0,
            )?;
            let go = child(
                w!("BUTTON"),
                w!("&Go"),
                BS_PUSHBUTTON as u32,
                [180, 6, 56, 28],
                GO_ID,
            )?;
            let skip = child(
                w!("BUTTON"),
                w!("S&kip"),
                BS_PUSHBUTTON as u32,
                [242, 6, 56, 28],
                SKIP_ID,
            )?;
            let resume = child(
                w!("BUTTON"),
                w!("&Continue"),
                BS_PUSHBUTTON as u32,
                [302, 6, 68, 28],
                CONTINUE_ID,
            )?;
            let stop = child(
                w!("BUTTON"),
                w!("&Stop"),
                BS_PUSHBUTTON as u32,
                [376, 6, 56, 28],
                STOP_ID,
            )?;
            let bold = CreateFontW(
                -scale(14),
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                DEFAULT_PITCH.0.into(),
                w!("Segoe UI"),
            );
            SendMessageW(
                stop,
                WM_SETFONT,
                Some(WPARAM(bold.0 as usize)),
                Some(LPARAM(1)),
            );
            BOLD.store(bold.0 as isize, Ordering::SeqCst);
            BAR_LABEL.store(label.0 as isize, Ordering::SeqCst);
            BAR_RESUME.store(resume.0 as isize, Ordering::SeqCst);
            BAR_GO.store(go.0 as isize, Ordering::SeqCst);
            BAR_SKIP.store(skip.0 as isize, Ordering::SeqCst);
            Some(Self {
                window,
                label,
                resume,
                font,
            })
        }
    }

    /// Show the bar; Continue while `paused`, else Go and Skip while `previewing`.
    unsafe fn show(&self, paused: bool, previewing: bool) {
        unsafe {
            set_bar_previewing(previewing && !paused);
            if paused {
                let text: Vec<u16> = PAUSED_TEXT.encode_utf16().chain([0]).collect();
                let _ = SetWindowTextW(self.label, PCWSTR(text.as_ptr()));
            }
            let _ = ShowWindow(self.resume, if paused { SW_SHOWNA } else { SW_HIDE });
            let mut work = RECT::default();
            let _ = SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some((&mut work as *mut RECT).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );
            let dpi = GetDpiForSystem() as i32;
            let scale = |value: i32| (value * dpi + 48) / 96;
            let size = (scale(BAR_SIZE.0), scale(BAR_SIZE.1));
            let (x, y) = bar_origin(
                [work.left, work.top, work.right, work.bottom],
                size,
                scale(BAR_MARGIN),
            );
            let _ = SetWindowPos(
                self.window,
                Some(HWND_TOPMOST),
                x,
                y,
                size.0,
                size.1,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    unsafe fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.window, SW_HIDE);
        }
    }
}

static BOLD: AtomicIsize = AtomicIsize::new(0);

impl Drop for Bar {
    fn drop(&mut self) {
        unsafe {
            BAR_LABEL.store(0, Ordering::SeqCst);
            BAR_RESUME.store(0, Ordering::SeqCst);
            BAR_GO.store(0, Ordering::SeqCst);
            BAR_SKIP.store(0, Ordering::SeqCst);
            let _ = DestroyWindow(self.window);
            let _ = DeleteObject(self.font.into());
            let bold = BOLD.swap(0, Ordering::SeqCst);
            if bold != 0 {
                let _ = DeleteObject(HFONT(bold as *mut _).into());
            }
        }
    }
}

unsafe extern "system" fn bar_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match message {
            // A click on the bar must not take focus from the app Howl is driving.
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_COMMAND => {
                let posted = match wparam.0 & 0xffff {
                    STOP_ID => STOP_MESSAGE.load(Ordering::SeqCst),
                    CONTINUE_ID => RESUME_EVENT,
                    GO_ID => GO_EVENT,
                    SKIP_ID => SKIP_EVENT,
                    _ => 0,
                };
                let owner = OWNER.load(Ordering::SeqCst);
                if posted != 0 && owner != 0 {
                    let _ = PostMessageW(Some(HWND(owner as *mut _)), posted, WPARAM(0), LPARAM(0));
                }
                LRESULT(0)
            }
            // Alt+F4 must not remove the only clickable Stop.
            WM_CLOSE => LRESULT(0),
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

struct Confirming {
    owner: isize,
    started: Instant,
    limit: Duration,
    timer: usize,
    stop: StopCheck,
    /// The button id the timer sends to close the box: Cancel, or No.
    close: usize,
}

/// Show a timed box whose caption counts down, and return whether its first button was
/// clicked and how long it was open. When `limit` passes with no answer, or `stop` is
/// stopped, the timer presses the button `close` itself.
unsafe fn timed_box(
    owner: HWND,
    question: &str,
    limit: Duration,
    stop: &StopCheck,
    style: MESSAGEBOX_STYLE,
    close: usize,
    first: MESSAGEBOX_RESULT,
) -> (bool, Duration) {
    unsafe {
        let text: Vec<u16> = format!("{question}\r\n\r\n{}", confirm_note(limit))
            .encode_utf16()
            .chain([0])
            .collect();
        let caption: Vec<u16> = confirm_caption(seconds_left(Duration::ZERO, limit))
            .encode_utf16()
            .chain([0])
            .collect();
        let started = Instant::now();
        ASKING.store(true, Ordering::SeqCst);
        let timer = SetTimer(None, 0, CONFIRM_TICK_MS, Some(confirm_tick));
        *CONFIRMING.lock().unwrap_or_else(PoisonError::into_inner) = Some(Confirming {
            owner: owner.0 as isize,
            started,
            limit,
            timer,
            stop: stop.clone(),
            close,
        });
        let result = MessageBoxW(
            Some(owner),
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            style,
        );
        let waited = started.elapsed();
        CONFIRMING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if timer != 0 {
            let _ = KillTimer(None, timer);
        }
        end_asking();
        (result == first, waited)
    }
}

/// Ask with OK and Cancel, Cancel the default. The caption counts down; when `limit`
/// passes with no answer, or the request `stop` follows is stopped, the box presses
/// Cancel itself. Only OK clicked in time, before any Stop, approves; a stopped request
/// opens no box. `settle` runs after a close without OK, as in [`ask_timed`].
pub unsafe fn confirm_timed(
    owner: HWND,
    question: &str,
    limit: Duration,
    stop: &StopCheck,
    settle: impl FnOnce(),
) -> Answer {
    let show = || unsafe {
        timed_box(
            owner,
            question,
            limit,
            stop,
            MB_OKCANCEL | MB_DEFBUTTON2 | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST,
            IDCANCEL.0 as usize,
            IDOK,
        )
    };
    ask_timed(stop, limit, show, settle)
}

/// Ask with Yes and No, No the default, and the same countdown and stop check as
/// [`confirm_timed`]: when `stop` is stopped while the box is open, it presses No.
/// True only for Yes clicked in time, before any Stop.
pub unsafe fn confirm_yes_no(
    owner: HWND,
    question: &str,
    limit: Duration,
    stop: &StopCheck,
) -> bool {
    let show = || unsafe {
        timed_box(
            owner,
            question,
            limit,
            stop,
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST,
            IDNO.0 as usize,
            IDYES,
        )
    };
    ask_timed(stop, limit, show, || {}) == Answer::Approved
}

/// The box closed: pointer travel to and from it is not a touch, so measure the next
/// move from where the pointer is now. No new settling time starts.
fn end_asking() {
    if let Some(watch) = WATCH
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
    {
        watch.reanchor(cursor());
    }
    ASKING.store(false, Ordering::SeqCst);
}

unsafe extern "system" fn confirm_tick(_: HWND, _: u32, _: usize, _: u32) {
    unsafe {
        let (owner, left, timer, stopped, close) = {
            let confirming = CONFIRMING.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(confirming) = confirming.as_ref() else {
                return;
            };
            (
                confirming.owner,
                seconds_left(confirming.started.elapsed(), confirming.limit),
                confirming.timer,
                confirming.stop.stopped(),
                confirming.close,
            )
        };
        let Some(dialog) = find_box(owner) else {
            return;
        };
        if left == 0 || stopped {
            let _ = KillTimer(None, timer);
            let _ = PostMessageW(Some(dialog), WM_COMMAND, WPARAM(close), LPARAM(0));
        } else {
            let caption: Vec<u16> = confirm_caption(left).encode_utf16().chain([0]).collect();
            let _ = SetWindowTextW(dialog, PCWSTR(caption.as_ptr()));
        }
    }
}

/// The message box on this thread owned by `owner`.
unsafe fn find_box(owner: isize) -> Option<HWND> {
    struct Search {
        owner: isize,
        found: Option<HWND>,
    }
    unsafe extern "system" fn visit(hwnd: HWND, param: LPARAM) -> BOOL {
        unsafe {
            let search = &mut *(param.0 as *mut Search);
            let mut class = [0u16; 16];
            let length = GetClassNameW(hwnd, &mut class).max(0) as usize;
            let owned =
                GetWindow(hwnd, GW_OWNER).is_ok_and(|parent| parent.0 as isize == search.owner);
            if owned && String::from_utf16_lossy(&class[..length]) == "#32770" {
                search.found = Some(hwnd);
                return BOOL(0);
            }
            BOOL(1)
        }
    }
    let mut search = Search { owner, found: None };
    unsafe {
        let _ = EnumThreadWindows(
            GetCurrentThreadId(),
            Some(visit),
            LPARAM(&mut search as *mut Search as isize),
        );
    }
    search.found
}

const QUESTION_CLASS: PCWSTR = w!("HowlPCJobQuestion");
/// The question window's width and spacing at 96 DPI.
const QUESTION_WIDTH: i32 = 380;
const QUESTION_PAD: i32 = 12;
const QUESTION_BUTTON: (i32, i32) = (80, 28);
const SS_NOPREFIX: u32 = 0x0080;

/// The open job question on this thread: the question runs its own loop on its own
/// thread, so each thread has at most one.
struct Questioning {
    started: Instant,
    limit: Duration,
    stop: StopCheck,
    clicked_ok: bool,
}

thread_local! {
    static QUESTION: std::cell::RefCell<Option<Questioning>> =
        const { std::cell::RefCell::new(None) };
}

/// Ask a background job's question with OK and Cancel, Cancel the default, in a
/// small window that never takes the focus: the user keeps typing where they are, and a
/// click on it does not activate it, like the Stop bar. The caption counts down; when
/// `limit` passes with no answer, or the job `stop` follows is stopped, it closes as no.
/// Only OK clicked in time, before any Stop, approves, and a window that cannot open is
/// a no. It runs its own message loop on the calling thread, so call it off the tray's
/// loop, which then keeps running while the question waits.
pub fn ask_without_focus(question: &str, limit: Duration, stop: &StopCheck) -> Answer {
    ask_timed(
        stop,
        limit,
        || unsafe { show_question(question, limit, stop) },
        || {},
    )
}

unsafe fn show_question(question: &str, limit: Duration, stop: &StopCheck) -> (bool, Duration) {
    let started = Instant::now();
    QUESTION.with(|open| {
        *open.borrow_mut() = Some(Questioning {
            started,
            limit,
            stop: stop.clone(),
            clicked_ok: false,
        })
    });
    unsafe {
        if let Some((window, font)) = create_question(question, limit) {
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            if IsWindow(Some(window)).as_bool() {
                let _ = DestroyWindow(window);
            }
            let _ = DeleteObject(font.into());
        }
    }
    let clicked_ok = QUESTION.with(|open| {
        open.borrow_mut()
            .take()
            .is_some_and(|question| question.clicked_ok)
    });
    (clicked_ok, started.elapsed())
}

/// The question window, shown without activation above the Stop bar's corner.
unsafe fn create_question(question: &str, limit: Duration) -> Option<(HWND, HFONT)> {
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None).ok()?.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(question_proc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW).ok()?,
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: QUESTION_CLASS,
            ..Default::default()
        };
        // A second registration fails harmlessly when another question opens.
        RegisterClassW(&class);
        let dpi = GetDpiForSystem() as i32;
        let scale = |value: i32| (value * dpi + 48) / 96;
        let font = CreateFontW(
            -scale(14),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0.into(),
            w!("Segoe UI"),
        );
        let mut text: Vec<u16> = format!("{question}\r\n\r\n{}", confirm_note(limit))
            .encode_utf16()
            .collect();
        let text_width = scale(QUESTION_WIDTH - 2 * QUESTION_PAD);
        let mut measured = RECT {
            right: text_width,
            ..Default::default()
        };
        let screen = GetDC(None);
        let previous = SelectObject(screen, font.into());
        DrawTextW(
            screen,
            &mut text,
            &mut measured,
            DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX,
        );
        SelectObject(screen, previous);
        ReleaseDC(None, screen);
        text.push(0);
        let text_height = measured.bottom.max(scale(20));
        let pad = scale(QUESTION_PAD);
        let (button_width, button_height) = (scale(QUESTION_BUTTON.0), scale(QUESTION_BUTTON.1));
        let client = (
            scale(QUESTION_WIDTH),
            pad + text_height + pad + button_height + pad,
        );
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
        let ex_style = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let mut frame = RECT {
            right: client.0,
            bottom: client.1,
            ..Default::default()
        };
        let _ = AdjustWindowRectEx(&mut frame, style, false, ex_style);
        let size = (frame.right - frame.left, frame.bottom - frame.top);
        let caption: Vec<u16> = confirm_caption(seconds_left(Duration::ZERO, limit))
            .encode_utf16()
            .chain([0])
            .collect();
        let window = CreateWindowExW(
            ex_style,
            QUESTION_CLASS,
            PCWSTR(caption.as_ptr()),
            style,
            0,
            0,
            size.0,
            size.1,
            None,
            None,
            Some(instance),
            None,
        );
        let Ok(window) = window else {
            let _ = DeleteObject(font.into());
            return None;
        };
        let child = |class: PCWSTR, text: PCWSTR, style: u32, rect: [i32; 4], id: i32| {
            let [x, y, width, height] = rect;
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                text,
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(style),
                x,
                y,
                width,
                height,
                Some(window),
                Some(HMENU(id as isize as *mut _)),
                Some(instance),
                None,
            )
            .ok()?;
            SendMessageW(
                hwnd,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );
            Some(hwnd)
        };
        let buttons_y = pad + text_height + pad;
        let cancel_x = client.0 - pad - button_width;
        let built = child(
            w!("STATIC"),
            PCWSTR(text.as_ptr()),
            SS_NOPREFIX,
            [pad, pad, text_width, text_height],
            0,
        )
        .and(child(
            w!("BUTTON"),
            w!("Cancel"),
            BS_DEFPUSHBUTTON as u32,
            [cancel_x, buttons_y, button_width, button_height],
            IDCANCEL.0,
        ))
        .and(child(
            w!("BUTTON"),
            w!("OK"),
            BS_PUSHBUTTON as u32,
            [
                cancel_x - scale(8) - button_width,
                buttons_y,
                button_width,
                button_height,
            ],
            IDOK.0,
        ));
        if built.is_none() || SetTimer(Some(window), 1, CONFIRM_TICK_MS, None) == 0 {
            let _ = DestroyWindow(window);
            let _ = DeleteObject(font.into());
            return None;
        }
        let mut work = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&mut work as *mut RECT).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        // Above the Stop bar's place, so the two never cover each other.
        let above_bar = work.bottom - scale(BAR_SIZE.1 + BAR_MARGIN);
        let (x, y) = bar_origin(
            [work.left, work.top, work.right, above_bar],
            size,
            scale(BAR_MARGIN),
        );
        let _ = SetWindowPos(
            window,
            Some(HWND_TOP),
            x,
            y,
            size.0,
            size.1,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        Some((window, font))
    }
}

unsafe extern "system" fn question_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match message {
            // A click on the question must not take focus from where the user works.
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_COMMAND => {
                let id = (wparam.0 & 0xffff) as i32;
                if id == IDOK.0 || id == IDCANCEL.0 {
                    QUESTION.with(|open| {
                        if let Some(question) = open.borrow_mut().as_mut() {
                            question.clicked_ok = id == IDOK.0;
                        }
                    });
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_TIMER => {
                let state = QUESTION.with(|open| {
                    open.borrow().as_ref().map(|question| {
                        (
                            seconds_left(question.started.elapsed(), question.limit),
                            question.stop.stopped(),
                        )
                    })
                });
                match state {
                    Some((left, false)) if left > 0 => {
                        let caption: Vec<u16> =
                            confirm_caption(left).encode_utf16().chain([0]).collect();
                        let _ = SetWindowTextW(hwnd, PCWSTR(caption.as_ptr()));
                    }
                    _ => {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                LRESULT(0)
            }
            // The close button is a Cancel.
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), 1);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

/// Ask before clearing the log: it is the user's record and cannot be brought back.
pub unsafe fn confirm_clear(owner: HWND) -> bool {
    unsafe {
        MessageBoxW(
            Some(owner),
            w!(
                "Clear the activity log? Every entry is removed from this PC and cannot be brought back."
            ),
            w!("Howl · Clear activity log"),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION | MB_SETFOREGROUND,
        ) == IDYES
    }
}

/// Open the log in Notepad, which shows plain text and is on every Windows PC.
pub fn open_log(path: &Path) -> std::io::Result<()> {
    std::process::Command::new("notepad.exe")
        .arg(path)
        .spawn()
        .map(drop)
}

/// Drives the input hooks' watch as the hooks do, for tests elsewhere in the tray.
#[cfg(test)]
pub(crate) mod hook_probe {
    use super::*;

    /// Tests that share the controls, the hooks' watch and the box's state.
    pub(crate) static SERIAL: Mutex<()> = Mutex::new(());

    /// Start watching, as the hooks do when a command starts acting.
    pub(crate) fn watch() {
        *WATCH.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(InputWatch::new(now_ms().wrapping_sub(60_000), Some((0, 0))));
        PAUSE_POSTED.store(false, Ordering::SeqCst);
    }

    /// A pointer move the mouse hook sees, from Howl's own input (`tagged`) or not.
    pub(crate) fn pointer_at((x, y): (i32, i32), tagged: bool) {
        observe(Some(Input::MouseMove { x, y }), None, tagged, false, false);
    }

    pub(crate) fn stop_watching() {
        *WATCH.lock().unwrap_or_else(PoisonError::into_inner) = None;
        PAUSE_POSTED.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::hook_probe::SERIAL;
    use super::*;
    use crate::{
        activity_log::ActivityLog,
        safety_controls::{DRIVING_TEXT, WORKING_TEXT},
    };
    use howlpc::actions::input::{Held as InputHeld, InputSink, InputStep, drive, typing_steps};
    use std::cell::RefCell;
    use windows::Win32::Graphics::Gdi::HBRUSH;

    const TEST_STOP: u32 = WM_APP + 40;
    static TEST_WINDOW: AtomicIsize = AtomicIsize::new(0);
    static STEP: AtomicU32 = AtomicU32::new(0);
    static SEEN_PAUSED: AtomicBool = AtomicBool::new(false);
    static SEEN_RESUMED: AtomicBool = AtomicBool::new(false);
    static SEEN_STOPPED: AtomicBool = AtomicBool::new(false);

    unsafe extern "system" fn test_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if handle_message(message) {
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    /// Runs inside the message box's own loop: pause, Continue and Stop are posted to the
    /// owner window there, and each must take effect before the box closes.
    unsafe extern "system" fn tick(_: HWND, _: u32, _: usize, _: u32) {
        let window = HWND(TEST_WINDOW.load(Ordering::SeqCst) as *mut _);
        let post = |message| unsafe {
            let _ = PostMessageW(Some(window), message, WPARAM(0), LPARAM(0));
        };
        let controls = controls().expect("registered");
        match STEP.fetch_add(1, Ordering::SeqCst) {
            0 => post(PAUSE_EVENT),
            1 => {
                SEEN_PAUSED.store(controls.pause.is_paused(), Ordering::SeqCst);
                post(RESUME_EVENT);
            }
            2 => {
                SEEN_RESUMED.store(!controls.pause.is_paused(), Ordering::SeqCst);
                post(TEST_STOP);
            }
            3 => SEEN_STOPPED.store(controls.is_stopped(7), Ordering::SeqCst),
            _ => {
                if let Some(dialog) = unsafe { find_box(window.0 as isize) } {
                    post_cancel(dialog);
                }
            }
        }
    }

    fn post_cancel(dialog: HWND) {
        unsafe {
            let _ = PostMessageW(
                Some(dialog),
                WM_COMMAND,
                WPARAM(IDCANCEL.0 as usize),
                LPARAM(0),
            );
        }
    }

    #[test]
    fn stop_pause_and_continue_take_effect_while_a_message_box_is_open() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None).unwrap().0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(test_proc),
                hInstance: instance,
                hbrBackground: HBRUSH::default(),
                lpszClassName: w!("HowlPCSafetyControlsTest"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("HowlPCSafetyControlsTest"),
                w!("Howl safety controls test"),
                WS_OVERLAPPED,
                0,
                0,
                10,
                10,
                None,
                None,
                Some(instance),
                None,
            )
            .unwrap();
            TEST_WINDOW.store(window.0 as isize, Ordering::SeqCst);
            let controls = Arc::new(TaskControls::new(ActivityLog::new(None)));
            controls.active.store(7, Ordering::SeqCst);
            let safety = SafetyControls::new(window, TEST_STOP, controls.clone());
            controls.pause.arm();
            take_pending();
            let timer = SetTimer(None, 0, 60, Some(tick));
            assert_ne!(timer, 0);
            let started = Instant::now();
            MessageBoxW(
                Some(window),
                w!("Closes itself."),
                w!("Howl safety controls test"),
                MB_OKCANCEL,
            );
            let _ = KillTimer(None, timer);
            assert!(
                started.elapsed() >= Duration::from_millis(200),
                "the box opened"
            );
            assert!(
                SEEN_PAUSED.load(Ordering::SeqCst),
                "pause landed in the box's loop"
            );
            assert!(
                SEEN_RESUMED.load(Ordering::SeqCst),
                "Continue landed in the box's loop"
            );
            assert!(
                SEEN_STOPPED.load(Ordering::SeqCst),
                "Stop landed in the box's loop"
            );
            assert_eq!(
                take_pending(),
                Pending {
                    stop: true,
                    pause: true,
                    resume: true
                }
            );
            drop(safety);
            let _ = DestroyWindow(window);
        }
    }

    unsafe fn test_window(ex_style: WINDOW_EX_STYLE) -> HWND {
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None).unwrap().0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(test_proc),
                hInstance: instance,
                hbrBackground: HBRUSH::default(),
                lpszClassName: w!("HowlPCSafetyControlsTest"),
                ..Default::default()
            };
            RegisterClassW(&class);
            CreateWindowExW(
                ex_style,
                w!("HowlPCSafetyControlsTest"),
                w!("Howl safety controls test"),
                WS_OVERLAPPED,
                0,
                0,
                10,
                10,
                None,
                None,
                Some(instance),
                None,
            )
            .unwrap()
        }
    }

    /// Runs the window's posted messages, as the tray's loop does between keys.
    fn pump() {
        unsafe {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    fn bar_text() -> String {
        let label = HWND(BAR_LABEL.load(Ordering::SeqCst) as *mut _);
        let mut text = [0; 128];
        let count = unsafe { GetWindowTextW(label, &mut text) };
        String::from_utf16_lossy(&text[..count.max(0) as usize])
    }

    /// Records the keys typing in front sent and runs `between` after each character, as
    /// the user's hand or the tray's loop would act while Howl types.
    struct Keys<'a> {
        sent: Vec<InputStep>,
        between: &'a dyn Fn(),
    }

    impl InputSink for Keys<'_> {
        fn send(&mut self, step: InputStep) -> bool {
            self.sent.push(step);
            if matches!(step, InputStep::Type(_)) {
                (self.between)();
            }
            true
        }
    }

    impl Keys<'_> {
        fn typed(&self) -> String {
            self.sent
                .iter()
                .filter_map(|step| match step {
                    InputStep::Type(character) => Some(*character),
                    _ => None,
                })
                .collect()
        }
    }

    /// Ctrl+A, then "abc" one key at a time, through the drive control the tray set.
    fn type_in_front(keys: &mut Keys<'_>, in_front: &dyn Fn() -> bool) -> bool {
        let mut steps = vec![
            InputStep::Press(InputHeld::Key(0x11)),
            InputStep::Press(InputHeld::Key(0x41)),
            InputStep::Release(InputHeld::Key(0x41)),
            InputStep::Release(InputHeld::Key(0x11)),
        ];
        steps.extend(typing_steps("abc").unwrap());
        drive(
            keys,
            &steps,
            in_front,
            &|| true,
            Instant::now() + Duration::from_secs(5),
        )
        .is_ok()
    }

    /// A running command with the Stop bar up, as the tray shows it while it acts.
    unsafe fn acting(id: u64) -> (HWND, Arc<TaskControls>, SafetyControls) {
        unsafe {
            let window = test_window(WINDOW_EX_STYLE(0));
            TEST_WINDOW.store(window.0 as isize, Ordering::SeqCst);
            let controls = Arc::new(TaskControls::new(ActivityLog::new(None)));
            controls.active.store(id, Ordering::SeqCst);
            let mut safety = SafetyControls::new(window, TEST_STOP, controls.clone());
            safety.sync(true, true, &controls.pause);
            // The command has been acting for a while, well past its settling time.
            *WATCH.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(InputWatch::new(now_ms().wrapping_sub(60_000), Some((0, 0))));
            SHORTCUT_DOWN.store(0, Ordering::SeqCst);
            pump();
            (window, controls, safety)
        }
    }

    unsafe fn done(window: HWND, controls: &TaskControls, safety: SafetyControls) {
        controls.pause.disarm();
        drop(safety);
        *WATCH.lock().unwrap_or_else(PoisonError::into_inner) = None;
        PAUSE_POSTED.store(false, Ordering::SeqCst);
        unsafe {
            let _ = DestroyWindow(window);
        }
    }

    #[test]
    fn stop_on_the_bar_ends_typing_in_front_before_its_next_key() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let (window, controls, safety) = acting(5);
            let stop = || {
                let _ = PostMessageW(Some(window), TEST_STOP, WPARAM(0), LPARAM(0));
                pump();
            };
            let mut keys = Keys {
                sent: Vec::new(),
                between: &stop,
            };
            assert!(!type_in_front(&mut keys, &|| true));
            assert_eq!(keys.typed(), "a", "nothing went out after Stop");
            done(window, &controls, safety);
        }
    }

    #[test]
    fn a_touch_or_esc_while_typing_halts_the_next_key_before_the_bar_updates() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        for input in [Input::MouseButton, Input::KeyDown(VK_ESCAPE)] {
            unsafe {
                let (window, controls, safety) = acting(10);
                let hand = || observe(Some(input), None, false, false, false);
                let mut keys = Keys {
                    sent: Vec::new(),
                    between: &hand,
                };
                assert!(!type_in_front(&mut keys, &|| true));
                assert_eq!(keys.typed(), "a", "{input:?}: the busy tray ran no message");
                assert!(controls.pause.is_paused());
                pump();
                assert_eq!(bar_text(), PAUSED_TEXT, "{input:?}");
                done(window, &controls, safety);
            }
        }
    }

    #[test]
    fn the_talk_shortcut_keys_do_not_pause_the_command_they_correct() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let (window, controls, safety) = acting(11);
            for input in [
                Input::KeyDown(VK_CONTROL.0 as u32),
                Input::KeyDown(VK_MENU.0 as u32),
            ] {
                observe(Some(input), None, false, false, false);
                pump();
                assert!(
                    !controls.pause.is_paused(),
                    "{input:?} is Howl's own shortcut"
                );
            }
            observe(Some(Input::KeyDown(0x41)), None, false, false, false);
            pump();
            assert!(controls.pause.is_paused(), "any other key still pauses");
            done(window, &controls, safety);
        }
    }

    /// A correction resumes the pause it took through the Continue path, so the bar
    /// hears of it and the next touch pauses again with Continue shown.
    #[test]
    fn the_pause_after_a_correction_still_shows_continue() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let (window, controls, safety) = acting(12);
            observe(Some(Input::MouseButton), None, false, false, false);
            pump();
            assert!(controls.pause.is_paused());
            assert_eq!(bar_text(), PAUSED_TEXT, "the bar offers Continue");
            // The correction box gives its pause back as the bar's button does.
            assert!(continue_command(), "the owner window takes Continue");
            pump();
            assert!(!controls.pause.is_paused());
            assert_eq!(
                bar_text(),
                working_text(),
                "the bar shows the command again"
            );
            // The next touch pauses again, and Continue is there again. A touch right
            // after Continue is the clicking hand settling, so let that pass first.
            std::thread::sleep(Duration::from_millis(
                u64::from(crate::safety_controls::RESUME_GRACE_MS) + 50,
            ));
            observe(Some(Input::MouseButton), None, false, false, false);
            pump();
            assert!(controls.pause.is_paused());
            assert_eq!(bar_text(), PAUSED_TEXT, "the bar offers Continue again");
            done(window, &controls, safety);
        }
    }

    /// The Space of Ctrl+Alt+Space, the key being reported, does not pause: the hook
    /// sees Space before Windows updates its async state, so the keys before it are
    /// what tells the shortcut from a plain Space.
    #[test]
    fn the_space_of_the_talk_shortcut_does_not_pause_the_task() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let (window, controls, safety) = acting(13);
            let keys = [VK_CONTROL.0, VK_MENU.0, VK_SPACE.0];
            for key in keys {
                let input = Input::KeyDown(key as u32);
                observe(
                    Some(input),
                    Some((Held::Key(key as u32), true)),
                    false,
                    false,
                    false,
                );
                pump();
                assert!(
                    !controls.pause.is_paused(),
                    "{input:?} is Howl's own shortcut"
                );
            }
            for key in keys {
                observe(
                    None,
                    Some((Held::Key(key as u32), false)),
                    false,
                    false,
                    false,
                );
            }
            pump();
            // With the modifiers let go, a Space is an ordinary key again.
            observe(
                Some(Input::KeyDown(VK_SPACE.0 as u32)),
                Some((Held::Key(VK_SPACE.0 as u32), true)),
                false,
                false,
                false,
            );
            pump();
            assert!(controls.pause.is_paused(), "a plain Space still pauses");
            done(window, &controls, safety);
        }
    }

    #[test]
    fn a_pause_between_the_outline_and_the_first_key_types_nothing() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let (window, controls, safety) = acting(6);
            observe(Some(Input::MouseButton), None, false, false, false);
            pump();
            assert!(controls.pause.is_paused());
            let mut keys = Keys {
                sent: Vec::new(),
                between: &|| {},
            };
            assert!(!type_in_front(&mut keys, &|| true));
            assert!(keys.sent.is_empty(), "not even Ctrl+A: {:?}", keys.sent);
            done(window, &controls, safety);
        }
    }

    #[test]
    fn a_single_esc_while_typing_in_front_pauses_the_command() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let (window, controls, safety) = acting(7);
            observe(Some(Input::KeyDown(VK_ESCAPE)), None, false, false, false);
            pump();
            assert!(
                !controls.pause.is_paused(),
                "outside typing, one Esc does nothing"
            );
            let esc = || {
                observe(Some(Input::KeyDown(VK_ESCAPE)), None, false, false, false);
                pump();
            };
            let mut keys = Keys {
                sent: Vec::new(),
                between: &esc,
            };
            assert!(!type_in_front(&mut keys, &|| true));
            assert_eq!(keys.typed(), "a");
            assert!(controls.pause.is_paused(), "the command waits for Continue");
            assert_eq!(bar_text(), PAUSED_TEXT);
            done(window, &controls, safety);
        }
    }

    #[test]
    fn the_window_leaving_the_front_while_typing_pauses_the_command() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let (window, controls, safety) = acting(8);
            let gone = std::cell::Cell::new(false);
            let switch_away = || gone.set(true);
            let mut keys = Keys {
                sent: Vec::new(),
                between: &switch_away,
            };
            assert!(!type_in_front(&mut keys, &|| !gone.get()));
            assert_eq!(keys.typed(), "a");
            assert!(controls.pause.is_paused(), "the command waits for Continue");
            pump();
            assert_eq!(bar_text(), PAUSED_TEXT);
            done(window, &controls, safety);
        }
    }

    #[test]
    fn the_stop_bar_says_driving_only_while_howl_types_in_front_and_hides_after() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let (window, controls, mut safety) = acting(9);
            assert_eq!(bar_text(), WORKING_TEXT);
            let seen = RefCell::new(Vec::new());
            let look = || {
                pump();
                seen.borrow_mut().push(bar_text());
            };
            let mut keys = Keys {
                sent: Vec::new(),
                between: &look,
            };
            assert!(type_in_front(&mut keys, &|| true));
            assert!(
                seen.borrow().iter().all(|text| text == DRIVING_TEXT),
                "{:?}",
                seen.borrow()
            );
            pump();
            assert_eq!(bar_text(), WORKING_TEXT);
            safety.sync(false, false, &controls.pause);
            let bar = GetParent(HWND(BAR_LABEL.load(Ordering::SeqCst) as *mut _)).unwrap();
            assert!(
                !IsWindowVisible(bar).as_bool(),
                "the bar hides when the command ends"
            );
            done(window, &controls, safety);
        }
    }

    static ASK_STEP: AtomicU32 = AtomicU32::new(0);
    static POSTED_FOR_THE_BOX: AtomicBool = AtomicBool::new(true);
    static POSTED_FOR_ELSEWHERE: AtomicBool = AtomicBool::new(false);

    /// Runs inside the confirmation box's loop: the user moves to the box and answers it,
    /// then clicks in another app while the box is still open.
    unsafe extern "system" fn answer_tick(_: HWND, _: u32, _: usize, _: u32) {
        let window = TEST_WINDOW.load(Ordering::SeqCst);
        match ASK_STEP.fetch_add(1, Ordering::SeqCst) {
            0 => {
                observe(
                    Some(Input::MouseMove { x: 900, y: 700 }),
                    None,
                    false,
                    false,
                    false,
                );
                observe(
                    Some(Input::MouseButton),
                    Some((Held::Button(MouseButton::Left), true)),
                    false,
                    false,
                    true,
                );
                observe(Some(Input::KeyDown(0x0D)), None, false, false, true);
                POSTED_FOR_THE_BOX.store(PAUSE_POSTED.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            1 => {
                observe(Some(Input::MouseButton), None, false, false, false);
                POSTED_FOR_ELSEWHERE.store(PAUSE_POSTED.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            _ => {
                if let Some(dialog) = unsafe { find_box(window) } {
                    post_cancel(dialog);
                }
            }
        }
    }

    unsafe extern "system" fn cancel_tick(_: HWND, _: u32, _: usize, _: u32) {
        if let Some(dialog) = unsafe { find_box(TEST_WINDOW.load(Ordering::SeqCst)) } {
            post_cancel(dialog);
        }
    }

    #[test]
    fn a_pause_from_before_a_replay_step_question_holds_after_it() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let window = test_window(WINDOW_EX_STYLE(0));
            TEST_WINDOW.store(window.0 as isize, Ordering::SeqCst);
            let controls = Arc::new(TaskControls::new(ActivityLog::new(None)));
            controls.active.store(4, Ordering::SeqCst);
            let mut safety = SafetyControls::new(window, TEST_STOP, controls.clone());
            safety.sync(true, true, &controls.pause);
            assert!(controls.pause.touched(), "the user paused the replay");
            let timer = SetTimer(None, 0, 60, Some(cancel_tick));
            assert_ne!(timer, 0);
            let answer = safety.confirm_replay_step(
                "Press delete?",
                Duration::from_secs(5),
                &controls.pause,
                &controls.stop_check(4),
                || {},
            );
            let _ = KillTimer(None, timer);
            assert_eq!(answer, Answer::Declined, "the box was open and answered");
            assert!(
                controls.pause.is_paused(),
                "the question did not clear the pause, so the step waits for Continue"
            );
            controls.pause.disarm();
            drop(safety);
            *WATCH.lock().unwrap_or_else(PoisonError::into_inner) = None;
            PAUSE_POSTED.store(false, Ordering::SeqCst);
            let _ = DestroyWindow(window);
        }
    }

    #[test]
    fn answering_a_confirmation_box_does_not_pause_the_command_but_other_input_does() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let window = test_window(WINDOW_EX_STYLE(0));
            TEST_WINDOW.store(window.0 as isize, Ordering::SeqCst);
            let controls = Arc::new(TaskControls::new(ActivityLog::new(None)));
            controls.active.store(3, Ordering::SeqCst);
            let safety = SafetyControls::new(window, TEST_STOP, controls.clone());
            controls.pause.arm();
            PAUSE_POSTED.store(false, Ordering::SeqCst);
            // The command has been acting for a while, well past its settling time.
            *WATCH.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(InputWatch::new(now_ms().wrapping_sub(60_000), Some((0, 0))));
            SHORTCUT_DOWN.store(0, Ordering::SeqCst);
            let timer = SetTimer(None, 0, 60, Some(answer_tick));
            assert_ne!(timer, 0);
            confirm_timed(
                window,
                "Press delete?",
                Duration::from_secs(5),
                &controls.stop_check(3),
                || {},
            );
            let _ = KillTimer(None, timer);
            assert!(ASK_STEP.load(Ordering::SeqCst) >= 3, "the box was open");
            assert!(
                !POSTED_FOR_THE_BOX.load(Ordering::SeqCst),
                "moving to the box and answering it is not a touch"
            );
            assert!(
                POSTED_FOR_ELSEWHERE.load(Ordering::SeqCst),
                "a click in another app pauses even while the box is open"
            );
            // After the box closes, no new settling time hides a click elsewhere.
            PAUSE_POSTED.store(false, Ordering::SeqCst);
            observe(Some(Input::MouseButton), None, false, false, false);
            assert!(
                PAUSE_POSTED.load(Ordering::SeqCst),
                "a click right after pauses"
            );
            *WATCH.lock().unwrap_or_else(PoisonError::into_inner) = None;
            PAUSE_POSTED.store(false, Ordering::SeqCst);
            drop(safety);
            let _ = DestroyWindow(window);
        }
    }

    #[test]
    fn clicks_and_keys_on_howl_s_own_windows_are_not_a_touch() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let own = test_window(WINDOW_EX_STYLE(0));
            let click_through = test_window(WS_EX_LAYERED | WS_EX_TRANSPARENT);
            assert!(howl_window(own), "the Stop bar, a box or the command box");
            assert!(
                !howl_window(click_through),
                "a click on the outline lands in the app underneath"
            );
            assert!(!howl_window(GetDesktopWindow()), "another process's window");
            assert!(!howl_window(HWND::default()));
            assert!(aimed_at_howl(Some(Input::MouseButton), || own));
            assert!(
                !aimed_at_howl(Some(Input::Wheel), || own),
                "a wheel goes where Windows routes it, not to the bar under the pointer"
            );

            let controls = Arc::new(TaskControls::new(ActivityLog::new(None)));
            let safety = SafetyControls::new(own, TEST_STOP, controls.clone());
            controls.pause.arm();
            PAUSE_POSTED.store(false, Ordering::SeqCst);
            *WATCH.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(InputWatch::new(now_ms().wrapping_sub(60_000), Some((0, 0))));
            observe(Some(Input::MouseButton), None, false, false, true);
            observe(Some(Input::KeyDown(0x41)), None, false, false, true);
            assert!(!PAUSE_POSTED.load(Ordering::SeqCst));
            observe(Some(Input::MouseButton), None, false, false, false);
            assert!(
                PAUSE_POSTED.load(Ordering::SeqCst),
                "a click elsewhere pauses"
            );
            *WATCH.lock().unwrap_or_else(PoisonError::into_inner) = None;
            PAUSE_POSTED.store(false, Ordering::SeqCst);
            drop(safety);
            let _ = DestroyWindow(click_through);
            let _ = DestroyWindow(own);
        }
    }

    #[test]
    fn stop_closes_an_open_step_question_as_stopped() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        unsafe {
            let window = test_window(WINDOW_EX_STYLE(0));
            let controls = Arc::new(TaskControls::new(ActivityLog::new(None)));
            controls.active.store(5, Ordering::SeqCst);
            let stop = controls.stop_check(5);
            let stopper = {
                let controls = controls.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(400));
                    let at = Instant::now();
                    controls.request_stop();
                    at
                })
            };
            let started = Instant::now();
            let answer = confirm_timed(
                window,
                "Closes on Stop.",
                crate::safety_controls::CONFIRM_TIMEOUT,
                &stop,
                || {},
            );
            let closed = Instant::now();
            let stopped_at = stopper.join().unwrap();
            assert_eq!(answer, Answer::Stopped);
            assert!(closed >= stopped_at, "the box stayed open until the Stop");
            let after_stop = closed - stopped_at;
            // One tick to see the Stop, plus slack for a busy runner.
            assert!(
                after_stop < Duration::from_millis(u64::from(CONFIRM_TICK_MS) + 250),
                "the box closed {after_stop:?} after the Stop"
            );
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "not the 30 s timeout"
            );
            let _ = DestroyWindow(window);
        }
    }

    #[test]
    fn releases_carry_the_action_layers_tag() {
        let key = key_up(0x11);
        let mouse = mouse_up(MOUSEEVENTF_LEFTUP);
        unsafe {
            assert!(is_synthetic_input(key.Anonymous.ki.dwExtraInfo));
            assert!(is_synthetic_input(mouse.Anonymous.mi.dwExtraInfo));
        }
    }
}
