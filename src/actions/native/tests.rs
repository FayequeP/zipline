use super::*;
use crate::{
    uia::{
        NativeUi, NativeUiEvents,
        contract::{Bounds, ElementRef, Role, UiEvents, UiReader},
    },
    verification::{
        EventVerifier,
        contract::{Verification, Verifier},
    },
};
use std::{
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, LPARAM, LRESULT, RECT, WPARAM},
        System::LibraryLoader::{GetModuleHandleW, LoadLibraryW},
        UI::Controls::{BST_CHECKED, BST_UNCHECKED},
    },
    core::{HSTRING, w},
};

/// The fixture's window procedure: a button click really reached the window, as a
/// pointer click would, so its title reports it.
/// How many focus notifications the fixture's controls have sent. Drive mode must
/// focus its target; a background action must not.
static FOCUS_TAKEN: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn target_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_COMMAND {
        match (wparam.0 >> 16) as u32 {
            BN_CLICKED => {
                let _ = unsafe { SetWindowTextW(window, w!("clicked")) };
            }
            EN_SETFOCUS => {
                FOCUS_TAKEN.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
    }
    if message == WM_APP + 2 {
        let window = HWND(lparam.0 as _);
        let parent = unsafe { GetParent(window) }.unwrap_or(window);
        let _ = unsafe { SetActiveWindow(parent) };
        let _ = unsafe { SetFocus(Some(window)) };
        return LRESULT(0);
    }
    if message == WM_APP + 3 {
        return LRESULT(unsafe { GetFocus() }.0 as isize);
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// A second live `NativeUi` session in the same process can make UI Automation drop
/// the first session's events, so the tests that open one take turns.
static ONE_SESSION: Mutex<()> = Mutex::new(());

fn one_session() -> MutexGuard<'static, ()> {
    ONE_SESSION.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Desktop {
    previous: HWND,
    target: HWND,
    editor: HWND,
    button: HWND,
    check: HWND,
    status: HWND,
    multi: HWND,
    rich: HWND,
    thread: Option<thread::JoinHandle<()>>,
}

impl Desktop {
    fn open() -> Self {
        let (tx, rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            let instance = HINSTANCE(unsafe { GetModuleHandleW(None) }.expect("module").0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(target_proc),
                hInstance: instance,
                lpszClassName: w!("HowlNativeMessagesTest"),
                ..Default::default()
            };
            unsafe { RegisterClassW(&class) };
            let create = |class, name, x| {
                unsafe {
                    CreateWindowExW(
                        WS_EX_TOPMOST,
                        class,
                        name,
                        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                        x,
                        100,
                        300,
                        320,
                        None,
                        None,
                        None,
                        None,
                    )
                }
                .expect("create a native test window")
            };
            let target = create(w!("HowlNativeMessagesTest"), w!("Howl input target"), 440);
            let previous = create(w!("#32770"), w!("Howl lease return window"), 100);
            let child = |class, name, y| unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class,
                    name,
                    WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP,
                    20,
                    y,
                    240,
                    25,
                    Some(target),
                    None,
                    None,
                    None,
                )
                .expect("create a test control")
            };
            let editor = child(w!("EDIT"), w!(""), 20);
            let button = child(w!("BUTTON"), w!("Apply"), 50);
            // A check box is the button class with a check-box style, not a class of
            // its own.
            let check = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("BUTTON"),
                    w!("Toggle"),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_BORDER
                        | WS_TABSTOP
                        | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                    20,
                    80,
                    240,
                    25,
                    Some(target),
                    None,
                    None,
                    None,
                )
            }
            .expect("create the test check box");
            let status = child(w!("STATIC"), w!("Status"), 110);
            let multi = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("EDIT"),
                    w!(""),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_BORDER
                        | WS_TABSTOP
                        | WINDOW_STYLE(ES_MULTILINE as u32),
                    20,
                    140,
                    240,
                    40,
                    Some(target),
                    None,
                    None,
                    None,
                )
            }
            .expect("create the multiline editor");
            unsafe { LoadLibraryW(w!("Msftedit.dll")) }.expect("the rich edit library");
            let rich = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("RICHEDIT50W"),
                    w!(""),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_BORDER
                        | WS_TABSTOP
                        | WINDOW_STYLE(ES_MULTILINE as u32),
                    20,
                    190,
                    240,
                    40,
                    Some(target),
                    None,
                    None,
                    None,
                )
            }
            .expect("create the rich edit");
            tx.send(
                [previous, target, editor, button, check, status, multi, rich]
                    .map(|window| window.0 as usize),
            )
            .unwrap();
            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                if msg.message == WM_APP {
                    break;
                }
                if msg.message == WM_APP + 1 {
                    unsafe {
                        let unlock = [
                            key(VK_MENU, 0, KEYBD_EVENT_FLAGS(0)),
                            key(VK_MENU, 0, KEYEVENTF_KEYUP),
                        ];
                        let _ = SendInput(&unlock, size_of::<INPUT>() as i32);
                        let _ = SetForegroundWindow(previous);
                    }
                    continue;
                }
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            unsafe {
                let _ = DestroyWindow(target);
                let _ = DestroyWindow(previous);
            }
        });
        let [previous, target, editor, button, check, status, multi, rich] = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("start desktop fixtures");
        Self {
            previous: HWND(previous as _),
            target: HWND(target as _),
            editor: HWND(editor as _),
            button: HWND(button as _),
            check: HWND(check as _),
            status: HWND(status as _),
            multi: HWND(multi as _),
            rich: HWND(rich as _),
            thread: Some(thread),
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        unsafe { PostMessageW(Some(self.target), WM_APP, WPARAM(0), LPARAM(0)) }.unwrap();
        self.thread.take().unwrap().join().unwrap();
    }
}

#[track_caller]
fn expect_foreground(window: HWND) {
    let start = Instant::now();
    while unsafe { GetForegroundWindow() } != window && start.elapsed() < Duration::from_secs(1) {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(unsafe { GetForegroundWindow() }, window);
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(2), "{what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn window_title(window: HWND) -> String {
    let mut buffer = [0u16; 256];
    let len = unsafe { GetWindowTextW(window, &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

fn control_text(window: HWND) -> String {
    let mut buffer = [0u16; 256];
    let len = unsafe {
        SendMessageW(
            window,
            WM_GETTEXT,
            Some(WPARAM(buffer.len())),
            Some(LPARAM(buffer.as_mut_ptr() as isize)),
        )
    }
    .0 as usize;
    String::from_utf16_lossy(&buffer[..len])
}

fn check_state(window: HWND) -> isize {
    unsafe { SendMessageW(window, BM_GETCHECK, None, None) }.0
}

/// The focus window of the fixture thread, read on that thread: where the user's next
/// keystroke goes.
fn focus_of(window: HWND) -> HWND {
    let focus = unsafe { SendMessageW(window, WM_APP + 3, None, None) };
    HWND(focus.0 as *mut _)
}

/// Puts the fixture thread's focus in `window`, as the user's focus is while they type
/// there, and waits until it is there.
fn focus_fixture(desktop: &Desktop, window: HWND) {
    unsafe {
        PostMessageW(
            Some(desktop.target),
            WM_APP + 2,
            WPARAM(0),
            LPARAM(window.0 as isize),
        )
    }
    .expect("ask the fixture thread for the focus");
    wait_until("the fixture window has the focus", || {
        focus_of(desktop.target) == window
    });
}

/// A child window of a class that is neither Button nor Edit, whose window procedure
/// stores text like a text control's does.
fn custom_child(parent: HWND) -> HWND {
    unsafe extern "system" fn proc(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }
    let instance = HINSTANCE(unsafe { GetModuleHandleW(None) }.expect("module").0);
    let class = WNDCLASSW {
        lpfnWndProc: Some(proc),
        hInstance: instance,
        lpszClassName: w!("HowlProbeCustomControl"),
        ..Default::default()
    };
    let _ = unsafe { RegisterClassW(&class) };
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("HowlProbeCustomControl"),
            w!(""),
            WS_CHILD | WS_VISIBLE,
            20,
            140,
            240,
            25,
            Some(parent),
            None,
            None,
            None,
        )
    }
    .expect("create a custom control")
}

#[test]
fn window_messages_act_on_classic_controls_in_the_target_window() {
    let desktop = Desktop::open();
    assert_eq!(window_title(desktop.target), "Howl input target");

    assert!(send_control_message(desktop.target, desktop.button, &WindowMessage::Click).unwrap());
    wait_until("the button click reaches its parent", || {
        window_title(desktop.target) == "clicked"
    });

    assert_eq!(check_state(desktop.check), BST_UNCHECKED.0 as isize);
    assert!(send_control_message(desktop.target, desktop.check, &WindowMessage::Click).unwrap());
    wait_until("the check box toggles", || {
        check_state(desktop.check) == BST_CHECKED.0 as isize
    });

    assert!(
        send_control_message(
            desktop.target,
            desktop.editor,
            &WindowMessage::SetText("Set by message".into())
        )
        .unwrap()
    );
    assert_eq!(control_text(desktop.editor), "Set by message");
}

#[test]
fn a_custom_class_reported_as_edit_gets_no_window_message() {
    let desktop = Desktop::open();
    // UI Automation's default provider can report a custom window as an Edit; the
    // native class is what a window message reaches, and this one is not Edit.
    let custom = custom_child(desktop.target);
    assert_eq!(
        send_control_message(
            desktop.target,
            custom,
            &WindowMessage::SetText("probe".into())
        ),
        Ok(false)
    );
    assert_eq!(control_text(custom), "");
    unsafe { DestroyWindow(custom) }.expect("destroy the custom control");
}

#[test]
fn a_static_reported_as_button_gets_no_window_message() {
    let desktop = Desktop::open();
    // UI Automation's default provider reports some static text as a Button; the
    // STATIC class has no click.
    assert_eq!(
        send_control_message(desktop.target, desktop.status, &WindowMessage::Click),
        Ok(false)
    );
    assert_eq!(window_title(desktop.target), "Howl input target");
}

#[test]
fn a_classic_edit_reported_as_document_gets_set_text() {
    let desktop = Desktop::open();
    // UI Automation reports a multiline edit as Document, not Edit. The native class
    // is Edit, and that is what the decision must use.
    let control = classic_control(&class_name(desktop.multi), control_style(desktop.multi));
    assert_eq!(control, Some(MessagedControl::Edit));
    let message = control
        .and_then(|control| window_message(control, &Operation::SetValue("By class".into())));
    assert_eq!(message, Some(WindowMessage::SetText("By class".into())));
    assert_eq!(
        send_control_message(
            desktop.target,
            desktop.multi,
            &WindowMessage::SetText("By class".into())
        ),
        Ok(true)
    );
    assert_eq!(control_text(desktop.multi), "By class");
}

#[test]
fn read_only_edits_get_no_window_message() {
    let parent = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST,
            w!("#32770"),
            w!("Howl read-only test"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            0,
            0,
            240,
            120,
            None,
            None,
            None,
            None,
        )
    }
    .expect("create a native test window");
    let read_only = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!("Original"),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_READONLY as u32),
            10,
            10,
            200,
            25,
            Some(parent),
            None,
            None,
            None,
        )
    }
    .expect("create the read-only editor");
    assert_eq!(
        send_control_message(
            parent,
            read_only,
            &WindowMessage::SetText("Replacement".into())
        ),
        Ok(false),
        "a read-only edit is never written by window message"
    );
    assert_eq!(control_text(read_only), "Original");
    unsafe { DestroyWindow(parent) }.expect("destroy the test window");
}

#[test]
#[ignore = "checks the desktop's keyboard focus; run by windows-tasks"]
fn a_window_message_click_keeps_the_users_focus() {
    let desktop = Desktop::open();
    focus_fixture(&desktop, desktop.editor);
    assert!(send_control_message(desktop.target, desktop.button, &WindowMessage::Click).unwrap());
    wait_until("the button click reaches its parent", || {
        window_title(desktop.target) == "clicked"
    });
    assert_eq!(
        focus_of(desktop.target),
        desktop.editor,
        "a click by window message keeps the user's focus"
    );
}

#[test]
#[ignore = "checks the desktop's keyboard focus; run by windows-tasks"]
fn a_window_message_check_box_toggle_keeps_the_users_focus() {
    let desktop = Desktop::open();
    focus_fixture(&desktop, desktop.editor);
    assert_eq!(check_state(desktop.check), BST_UNCHECKED.0 as isize);
    assert!(send_control_message(desktop.target, desktop.check, &WindowMessage::Click).unwrap());
    wait_until("the check box toggles", || {
        check_state(desktop.check) == BST_CHECKED.0 as isize
    });
    assert_eq!(
        focus_of(desktop.target),
        desktop.editor,
        "a check box toggled by window message keeps the user's focus"
    );
}

#[test]
fn manual_checkbox_changed_late_is_not_clicked_again() {
    let fixture = ManualCheckBox::open(ManualAnswer::ToggleLate);
    assert_eq!(check_state(fixture.check), BST_UNCHECKED.0 as isize);
    assert_eq!(
        send_control_message(fixture.host, fixture.check, &WindowMessage::Click),
        Err(ActionError::Interrupted),
        "sent but not confirmed"
    );
    assert_eq!(fixture.clicks(), 1, "one notification");
    wait_until("the app changes the box late", || {
        check_state(fixture.check) == BST_CHECKED.0 as isize
    });
    assert_eq!(fixture.clicks(), 1, "no second click after the late change");
}

#[test]
fn manual_checkbox_ignored_click_is_not_reported_unsent() {
    let fixture = ManualCheckBox::open(ManualAnswer::Ignore);
    assert_eq!(
        send_control_message(fixture.host, fixture.check, &WindowMessage::Click),
        Err(ActionError::Interrupted),
        "neither verified nor nothing sent"
    );
    assert_eq!(fixture.clicks(), 1);
    assert_eq!(window_title(fixture.host), "handled");
    assert_eq!(check_state(fixture.check), BST_UNCHECKED.0 as isize);
}

#[test]
fn a_message_goes_only_to_a_control_of_the_target_window() {
    let desktop = Desktop::open();
    let mut owner = 0;
    unsafe { GetWindowThreadProcessId(desktop.target, Some(&mut owner)) };
    let process = Some(owner);
    assert!(is_target_control(
        desktop.target,
        process,
        process,
        desktop.editor
    ));
    for (handle, why) in [
        (desktop.target, "the top-level window itself"),
        (desktop.previous, "another window"),
        (HWND(std::ptr::null_mut()), "no window at all"),
    ] {
        assert!(
            !is_target_control(desktop.target, process, process, handle),
            "{why}"
        );
    }
    assert!(
        !is_target_control(desktop.target, process, Some(owner + 1), desktop.editor),
        "an element of another process"
    );
    assert!(
        !is_target_control(desktop.target, Some(owner + 1), process, desktop.editor),
        "a control of another process"
    );
    assert!(
        !is_target_control(desktop.target, None, process, desktop.editor),
        "an unknown target process"
    );
}

/// The window procedure of the foreign host: it records a click notification, so a
/// test can see whether one crossed the process boundary.
unsafe extern "system" fn foreign_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_COMMAND {
        let _ = unsafe { SetWindowTextW(window, w!("notified")) };
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// The host window of [`foreign_window`], created in a process of its own; never run
/// on its own.
#[test]
#[ignore = "helper window of the process tests"]
fn foreign_child_window_helper() {
    let Ok(parent) = std::env::var("HOWL_FOREIGN_PARENT") else {
        return;
    };
    let parent = HWND(usize::from_str_radix(&parent, 16).expect("a window handle") as *mut _);
    let instance = HINSTANCE(unsafe { GetModuleHandleW(None) }.expect("module").0);
    let class = WNDCLASSW {
        lpfnWndProc: Some(foreign_proc),
        hInstance: instance,
        lpszClassName: w!("HowlForeignHost"),
        ..Default::default()
    };
    let _ = unsafe { RegisterClassW(&class) };
    let child = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("HowlForeignHost"),
            w!("Howl foreign child"),
            WS_CHILD | WS_VISIBLE,
            10,
            10,
            120,
            20,
            Some(parent),
            None,
            None,
            None,
        )
    }
    .expect("create a foreign child window");
    // Stay alive, and pump, while the parent test uses the window: a window created
    // in this host from another process needs this thread to answer its messages.
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline
        && unsafe { IsWindow(Some(parent)) }.as_bool()
        && unsafe { IsWindow(Some(child)) }.as_bool()
    {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// A child process of the test binary, killed when it drops.
struct Foreign(Child);

impl Drop for Foreign {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts [`foreign_child_window_helper`] and finds the window it made inside
/// `target`.
fn foreign_window(target: HWND) -> (Foreign, HWND) {
    let foreign = Foreign(
        Command::new(std::env::current_exe().expect("the test executable"))
            .args([
                "--ignored",
                "foreign_child_window_helper",
                "--test-threads=1",
            ])
            .env("HOWL_FOREIGN_PARENT", format!("{:x}", target.0 as usize))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("launch a window in another process"),
    );
    let class = HSTRING::from("HowlForeignHost");
    let title = HSTRING::from("Howl foreign child");
    let deadline = Instant::now() + Duration::from_secs(15);
    let window = loop {
        match unsafe { FindWindowExW(Some(target), None, &class, &title) } {
            Ok(window) => break window,
            Err(_) => {
                assert!(Instant::now() < deadline, "the foreign child window opens");
                thread::sleep(Duration::from_millis(100));
            }
        }
    };
    (foreign, window)
}

#[test]
fn a_window_message_to_another_process_is_refused() {
    let desktop = Desktop::open();
    let mut owner = 0;
    unsafe { GetWindowThreadProcessId(desktop.target, Some(&mut owner)) };
    let (_foreign, foreign) = foreign_window(desktop.target);
    let mut foreign_process = 0;
    unsafe { GetWindowThreadProcessId(foreign, Some(&mut foreign_process)) };
    assert_ne!(foreign_process, owner, "the fixture is in another process");
    assert!(
        unsafe { IsChild(desktop.target, foreign) }.as_bool(),
        "the fixture is a child of the target"
    );
    assert!(
        !is_target_control(desktop.target, Some(owner), Some(foreign_process), foreign),
        "a child of the target in another process is never the target"
    );
    assert!(
        is_target_control(
            desktop.target,
            Some(foreign_process),
            Some(foreign_process),
            foreign
        ),
        "only the process check refuses it"
    );
}

#[test]
fn a_click_notification_to_a_parent_in_another_process_is_refused() {
    let desktop = Desktop::open();
    let (_foreign, host) = foreign_window(desktop.target);
    assert_eq!(window_title(host), "Howl foreign child");
    // A button of the target's process inside a host of another process: the button
    // passes the control gate, but the notification would go to the foreign host.
    let button = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            w!("Apply"),
            WS_CHILD | WS_VISIBLE,
            10,
            10,
            80,
            20,
            Some(host),
            None,
            None,
            None,
        )
    }
    .expect("create a button in the foreign host");
    assert_eq!(unsafe { GetParent(button) }.unwrap(), host);
    assert!(unsafe { IsChild(desktop.target, host) }.as_bool());
    assert_eq!(
        send_control_message(desktop.target, button, &WindowMessage::Click),
        Ok(false),
        "a notification goes only to a window of the target's process"
    );
    assert_eq!(
        window_title(host),
        "Howl foreign child",
        "the foreign host never saw a notification"
    );
    unsafe { DestroyWindow(button) }.expect("destroy the button");
}

/// How a [`ManualCheckBox`] host answers a click notification.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ManualAnswer {
    /// Toggle the box at once, as the canonical manual handler does.
    Toggle,
    /// Toggle the box 1.5 s later, as an app that confirms first would.
    ToggleLate,
    /// Handle the click without changing the box.
    Ignore,
}

/// What the host of a [`ManualCheckBox`] needs in its window procedure.
struct ManualHost {
    check: HWND,
    clicks: Arc<AtomicUsize>,
    answer: ManualAnswer,
}

fn toggle_check(check: HWND) {
    let state = unsafe { SendMessageW(check, BM_GETCHECK, None, None) }.0;
    let next = if state == BST_CHECKED.0 as isize {
        BST_UNCHECKED.0 as isize
    } else {
        BST_CHECKED.0 as isize
    };
    unsafe { SendMessageW(check, BM_SETCHECK, Some(WPARAM(next as usize)), None) };
}

/// The window procedure of the manual check box's host: it records the notification
/// and answers it as the fixture asked.
unsafe extern "system" fn manual_check_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let host = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *mut ManualHost;
    match message {
        WM_COMMAND if (wparam.0 >> 16) as u32 == BN_CLICKED && !host.is_null() => {
            let host = unsafe { &*host };
            host.clicks.fetch_add(1, Ordering::SeqCst);
            let _ = unsafe { SetWindowTextW(window, w!("handled")) };
            match host.answer {
                ManualAnswer::Toggle => toggle_check(host.check),
                ManualAnswer::ToggleLate => {
                    unsafe { SetTimer(Some(window), 1, 1_500, None) };
                }
                ManualAnswer::Ignore => {}
            }
        }
        WM_TIMER if !host.is_null() => {
            let _ = unsafe { KillTimer(Some(window), 1) };
            toggle_check(unsafe { &*host }.check);
        }
        WM_NCDESTROY if !host.is_null() => {
            unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, 0) };
            drop(unsafe { Box::from_raw(host) });
        }
        _ => {}
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// A manual check box whose host answers the notification as [`ManualAnswer`] says,
/// on a thread with a message loop, and counts the notifications it gets.
struct ManualCheckBox {
    host: HWND,
    check: HWND,
    clicks: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ManualCheckBox {
    fn open(answer: ManualAnswer) -> Self {
        let clicks = Arc::new(AtomicUsize::new(0));
        let host_clicks = clicks.clone();
        let (tx, rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            let instance = HINSTANCE(unsafe { GetModuleHandleW(None) }.expect("module").0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(manual_check_proc),
                hInstance: instance,
                lpszClassName: w!("HowlManualCheckTest"),
                ..Default::default()
            };
            unsafe { RegisterClassW(&class) };
            let host = unsafe {
                CreateWindowExW(
                    WS_EX_TOPMOST,
                    w!("HowlManualCheckTest"),
                    w!("Howl manual check host"),
                    WS_OVERLAPPED,
                    700,
                    100,
                    300,
                    160,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .expect("create the manual check host");
            let check = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("BUTTON"),
                    w!("Manual"),
                    WS_CHILD | WS_TABSTOP | WINDOW_STYLE(BS_CHECKBOX as u32),
                    20,
                    20,
                    120,
                    25,
                    Some(host),
                    None,
                    None,
                    None,
                )
            }
            .expect("create the manual check box");
            let state = Box::into_raw(Box::new(ManualHost {
                check,
                clicks: host_clicks,
                answer,
            }));
            unsafe { SetWindowLongPtrW(host, GWLP_USERDATA, state as isize) };
            tx.send([host, check].map(|window| window.0 as usize))
                .unwrap();
            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                if msg.message == WM_APP {
                    break;
                }
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            unsafe {
                let _ = DestroyWindow(host);
            }
        });
        let [host, check] = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("start the manual check fixture");
        Self {
            host: HWND(host as _),
            check: HWND(check as _),
            clicks,
            thread: Some(thread),
        }
    }

    fn clicks(&self) -> usize {
        self.clicks.load(Ordering::SeqCst)
    }
}

impl Drop for ManualCheckBox {
    fn drop(&mut self) {
        unsafe { PostMessageW(Some(self.host), WM_APP, WPARAM(0), LPARAM(0)) }.unwrap();
        self.thread.take().unwrap().join().unwrap();
    }
}

#[test]
fn a_manual_check_box_toggles_once_by_window_message() {
    let fixture = ManualCheckBox::open(ManualAnswer::Toggle);
    assert_eq!(check_state(fixture.check), BST_UNCHECKED.0 as isize);
    assert_eq!(
        send_control_message(fixture.host, fixture.check, &WindowMessage::Click),
        Ok(true),
        "the app's own toggle is seen"
    );
    assert_eq!(check_state(fixture.check), BST_CHECKED.0 as isize);
}

#[test]
fn an_unchanged_check_box_is_not_reported_as_acted() {
    let desktop = Desktop::open();
    // The target's window procedure does not change a check box when it gets the
    // notification, so the box stays as it was.
    let check = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            w!("Manual"),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_CHECKBOX as u32),
            20,
            140,
            120,
            25,
            Some(desktop.target),
            None,
            None,
            None,
        )
    }
    .expect("create a manual check box");
    assert_eq!(check_state(check), BST_UNCHECKED.0 as isize);
    assert_eq!(
        send_control_message(desktop.target, check, &WindowMessage::Click),
        Err(ActionError::Interrupted),
        "a check box that did not change is sent but not acted on"
    );
    assert_eq!(check_state(check), BST_UNCHECKED.0 as isize);
    unsafe { DestroyWindow(check) }.expect("destroy the check box");
}

#[test]
fn password_edits_get_no_window_message() {
    let parent = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST,
            w!("#32770"),
            w!("Howl password test"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            0,
            0,
            240,
            120,
            None,
            None,
            None,
            None,
        )
    }
    .expect("create a native test window");
    let password = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_PASSWORD as u32),
            10,
            10,
            200,
            25,
            Some(parent),
            None,
            None,
            None,
        )
    }
    .expect("create the password editor");
    assert_eq!(
        send_control_message(parent, password, &WindowMessage::SetText("hunter2".into())),
        Ok(false),
        "a password edit is never written by window message"
    );
    assert_eq!(control_text(password), "");
    unsafe { DestroyWindow(parent) }.expect("destroy the test window");
}

#[test]
#[ignore = "opens a UI Automation session; run with --ignored on an unlocked desktop"]
fn a_button_without_uia_patterns_is_clicked_by_window_message() {
    let _session = one_session();
    let desktop = Desktop::open();
    let (mut reader, mut events, executor) = NativeUi::for_window(desktop.target).unwrap();
    let button = reader
        .snapshot()
        .elements
        .into_iter()
        .find(|element| element.role == Role::Button)
        .expect("the fixture's button is in the tree")
        .reference;
    let action = Action {
        target: button,
        operation: Operation::Invoke,
    };
    events.discard_pending();
    let receipt = executor
        .execute_with(&action, Route::BackgroundOnly, |_, _| Ok(false))
        .expect("the message fallback clicks the button without a pattern");
    assert_eq!(
        EventVerifier.verify(receipt, &mut events, Duration::from_secs(3)),
        Verification::Verified
    );
    assert_eq!(window_title(desktop.target), "clicked");
}

#[test]
#[ignore = "opens a UI Automation session; run with --ignored on an unlocked desktop"]
fn an_edit_without_a_uia_pattern_gets_its_text_by_window_message() {
    let _session = one_session();
    let desktop = Desktop::open();
    let (mut reader, mut events, executor) = NativeUi::for_window(desktop.target).unwrap();
    let editor = reader
        .snapshot()
        .elements
        .into_iter()
        .find(|element| element.role == Role::Edit)
        .expect("the fixture's editor is in the tree")
        .reference;
    let action = Action {
        target: editor,
        operation: Operation::SetValue("By message".into()),
    };
    events.discard_pending();
    let receipt = executor
        .execute_with(&action, Route::BackgroundOnly, |_, _| Ok(false))
        .expect("the message fallback sets the text without a pattern");
    assert_eq!(
        EventVerifier.verify(receipt, &mut events, Duration::from_secs(3)),
        Verification::Verified
    );
    assert_eq!(control_text(desktop.editor), "By message");
}

#[test]
#[ignore = "opens a UI Automation session; run with --ignored on an unlocked desktop"]
fn an_unknown_class_gets_no_window_message() {
    let _session = one_session();
    let desktop = Desktop::open();
    let (mut reader, _events, executor) = NativeUi::for_window(desktop.target).unwrap();
    let status = reader
        .snapshot()
        .elements
        .into_iter()
        .find(|element| element.name == "Status")
        .expect("the fixture's status text is in the tree")
        .reference;
    let action = Action {
        target: status,
        operation: Operation::Invoke,
    };
    assert_eq!(control_text(desktop.status), "Status");
    assert_eq!(
        executor.execute_with(&action, Route::BackgroundOnly, |_, _| Ok(false)),
        Err(ActionError::Unavailable),
        "a control that is not a button, check box or edit gets no message"
    );
    assert_eq!(window_title(desktop.target), "Howl input target");
}

#[test]
#[ignore = "opens a UI Automation session; run with --ignored on an unlocked desktop"]
fn a_check_box_with_a_toggle_pattern_gets_no_window_message() {
    let _session = one_session();
    let desktop = Desktop::open();
    let (mut reader, _events, executor) = NativeUi::for_window(desktop.target).unwrap();
    let check = reader
        .snapshot()
        .elements
        .into_iter()
        .find(|element| element.role == Role::Checkbox)
        .expect("the fixture's check box is in the tree")
        .reference;
    // A check box exposes Toggle, not Invoke; the message must not stand in for it.
    let action = Action {
        target: check,
        operation: Operation::Invoke,
    };
    assert_eq!(check_state(desktop.check), BST_UNCHECKED.0 as isize);
    assert_eq!(
        executor.execute_with(&action, Route::BackgroundOnly, |_, _| Ok(false)),
        Err(ActionError::Unavailable)
    );
    assert_eq!(
        check_state(desktop.check),
        BST_UNCHECKED.0 as isize,
        "the check box was not clicked around its Toggle pattern"
    );
}

#[test]
#[ignore = "requires an unlocked Windows desktop that grants foreground activation"]
fn window_messages_never_take_the_foreground() {
    let desktop = Desktop::open();
    let start = Instant::now();
    while unsafe { GetForegroundWindow() } != desktop.previous
        && start.elapsed() < Duration::from_secs(2)
    {
        unsafe { PostMessageW(Some(desktop.previous), WM_APP + 1, WPARAM(0), LPARAM(0)) }.unwrap();
        thread::sleep(Duration::from_millis(100));
    }
    expect_foreground(desktop.previous);
    let (mut reader, mut events, mut executor) = NativeUi::for_window(desktop.target).unwrap();
    let editor = reader
        .snapshot()
        .elements
        .into_iter()
        .find(|element| element.role == Role::Edit)
        .expect("native UIA editor")
        .reference;

    let action = Action {
        target: editor,
        operation: Operation::SetValue("Kept in the background".into()),
    };
    events.discard_pending();
    let receipt = executor
        .execute_with(&action, Route::BackgroundOnly, |_, _| Ok(false))
        .expect("the message fallback sets the text");
    assert_eq!(
        EventVerifier.verify(receipt, &mut events, Duration::from_secs(3)),
        Verification::Verified
    );
    assert_eq!(
        unsafe { GetForegroundWindow() },
        desktop.previous,
        "WM_SETTEXT never activates the window (ZIPL-223)"
    );
    assert_eq!(control_text(desktop.editor), "Kept in the background");

    // Printed, not asserted: what UIA's own ValuePattern.SetValue does with the
    // foreground is the app provider's choice, and ZIPL-223 saw it activate.
    let action = Action {
        target: editor,
        operation: Operation::SetValue("By UIA".into()),
    };
    let _ = executor.execute(&action, Route::BackgroundOnly);
    println!("foreground after UIA ValuePattern.SetValue: {:?}", unsafe {
        GetForegroundWindow()
    });
}

#[test]
#[ignore = "requires an unlocked Windows desktop that grants foreground activation"]
fn send_input_requires_a_live_lease_and_produces_native_evidence() {
    let desktop = Desktop::open();
    let start = Instant::now();
    while unsafe { GetForegroundWindow() } != desktop.previous
        && start.elapsed() < Duration::from_secs(2)
    {
        unsafe { PostMessageW(Some(desktop.previous), WM_APP + 1, WPARAM(0), LPARAM(0)) }.unwrap();
        thread::sleep(Duration::from_millis(100));
    }
    expect_foreground(desktop.previous);
    let (mut reader, mut events, executor) = NativeUi::for_window(desktop.target).unwrap();
    let editor = reader
        .snapshot()
        .elements
        .into_iter()
        .find(|element| element.role == Role::Edit)
        .expect("native UIA editor")
        .reference;
    // Append has no window message, so the foreground fallback is what answers it.
    let action = Action {
        target: editor,
        operation: Operation::Append(" typed in front".into()),
    };

    events.discard_pending();
    assert_eq!(
        executor.execute_with(&action, Route::BackgroundOnly, |_, _| Ok(false)),
        Err(ActionError::NoFocusSafeWay)
    );
    expect_foreground(desktop.previous);
    assert_eq!(
        EventVerifier.verify(
            receipt_for(&action),
            &mut events,
            Duration::from_millis(100)
        ),
        Verification::Unknown
    );

    {
        let lease = ForegroundLease {
            start: Instant::now() - LEASE_DURATION,
            ..ForegroundLease::acquire(desktop.target).expect("acquire foreground for expiry check")
        };
        assert_eq!(lease.check(), Err(ActionError::Unavailable));
    }
    expect_foreground(desktop.previous);

    events.discard_pending();
    let receipt = executor
        .execute_with(&action, Route::ForegroundAllowed, |_, _| Ok(false))
        .expect("SendInput dispatch with a valid foreground lease");
    assert_eq!(
        EventVerifier.verify(receipt, &mut events, Duration::from_secs(3)),
        Verification::Verified
    );
    expect_foreground(desktop.previous);
    crate::uia::native::assert_document_text(
        &executor.session.element(editor).unwrap(),
        " typed in front",
    );
}

#[test]
fn every_synthesized_event_carries_the_howl_tag() {
    let keyboard = key(VK_S, 0, KEYEVENTF_KEYUP);
    let pointer = mouse(0, 0, 0, MOUSEEVENTF_LEFTDOWN);
    unsafe {
        assert!(super::super::is_synthetic_input(
            keyboard.Anonymous.ki.dwExtraInfo
        ));
        assert!(super::super::is_synthetic_input(
            pointer.Anonymous.mi.dwExtraInfo
        ));
    }
    assert!(
        !super::super::is_synthetic_input(0),
        "the user's input carries no tag"
    );
}

/// A pattern call that failed or timed out may have acted, while a check that failed
/// before any call sent nothing.
#[test]
fn a_failed_pattern_call_may_have_acted_and_a_failed_check_sent_nothing() {
    let timed_out = || Error::from_hresult(windows::Win32::Foundation::E_FAIL);
    assert_eq!(dispatch_failed(timed_out()), ActionError::Interrupted);
    assert_eq!(action_error(timed_out()), ActionError::Unavailable);
}

/// The typing variants of ZIPL-223, run against the fixture's classic controls: a
/// single-line edit, a multi-line edit, a rich edit, and a text box in a second
/// process. Each test runs every variant.
mod window_message_typing {
    use super::*;

    const SECOND_PROCESS: &str = r#"
Add-Type -AssemblyName System.Windows.Forms
$form = New-Object Windows.Forms.Form
$form.Text = 'Howl second process target'
$box = New-Object Windows.Forms.TextBox
$box.AccessibleName = 'Howl second process editor'
$box.Dock = 'Top'
$button = New-Object Windows.Forms.Button
$button.Text = 'Keep focus'
$button.Dock = 'Bottom'
$form.Controls.Add($box)
$form.Controls.Add($button)
$form.Add_Shown({ $button.Focus() })
[Windows.Forms.Application]::Run($form)
"#;

    /// The fixture's first window is in front when it is made; keep it there, as
    /// [`window_messages_never_take_the_foreground`] does, and return it.
    fn front(desktop: &Desktop) -> HWND {
        let start = Instant::now();
        while unsafe { GetForegroundWindow() } != desktop.previous
            && start.elapsed() < Duration::from_secs(2)
        {
            unsafe { PostMessageW(Some(desktop.previous), WM_APP + 1, WPARAM(0), LPARAM(0)) }
                .unwrap();
            thread::sleep(Duration::from_millis(100));
        }
        expect_foreground(desktop.previous);
        unsafe { GetForegroundWindow() }
    }

    /// `handle`'s element in a fresh snapshot, found by its on-screen rectangle: the
    /// fixture's controls have no names of their own, and roles repeat.
    fn element_at(reader: &mut NativeUi, handle: HWND) -> ElementRef {
        let mut rect = RECT::default();
        unsafe { GetWindowRect(handle, &mut rect) }.expect("a window rect");
        let wanted = Bounds {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        };
        reader
            .snapshot()
            .elements
            .into_iter()
            .find(|element| reader.bounds(element.reference) == Some(wanted))
            .unwrap_or_else(|| panic!("the control at {wanted:?} is in the tree"))
            .reference
    }

    /// `name`'s element in a fresh snapshot.
    fn named_element(reader: &mut NativeUi, name: &str) -> ElementRef {
        reader
            .snapshot()
            .elements
            .into_iter()
            .find(|element| element.name == name && element.role == Role::Edit)
            .unwrap_or_else(|| panic!("\"{name}\" is in the tree"))
            .reference
    }

    fn type_into(
        executor: &mut NativeExecutor,
        target: ElementRef,
        text: &str,
    ) -> Result<(), ActionError> {
        executor
            .execute(
                &Action {
                    target,
                    operation: Operation::SetValue(text.into()),
                },
                Route::BackgroundOnly,
            )
            .map(|_| ())
    }

    /// A WinForms form with a text box and a button, in a process of its own. The
    /// button takes the focus when it shows, so typing into the box would show if it
    /// moved.
    struct SecondProcess(Child);

    impl Drop for SecondProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn second_process() -> SecondProcess {
        SecondProcess(
            Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-STA",
                    "-Command",
                    SECOND_PROCESS,
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("launch a second process fixture"),
        )
    }

    /// Attach to [`second_process`]'s form: its session and the form's window.
    fn second_process_ui(
        process: &SecondProcess,
    ) -> (NativeUi, NativeUiEvents, NativeExecutor, HWND) {
        let pid = process.0.id();
        let deadline = Instant::now() + Duration::from_secs(20);
        let (reader, events, executor) = loop {
            match NativeUi::for_process(pid) {
                Ok(adapters) => break adapters,
                Err(error) if Instant::now() >= deadline => {
                    panic!("the second process window is unavailable: {error}")
                }
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        };
        loop {
            match unsafe { FindWindowW(None, w!("Howl second process target")) } {
                Ok(form) => return (reader, events, executor, form),
                Err(error) if Instant::now() >= deadline => {
                    panic!("the second process form is unavailable: {error}")
                }
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
    }

    /// The control with the keyboard focus on `thread`, as that thread's `GetFocus`
    /// would see it (`GetFocus` only answers for the calling thread's queue).
    fn focus_in(thread: u32) -> HWND {
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetGUIThreadInfo(thread, &mut info) }.expect("the thread's gui info");
        info.hwndFocus
    }

    #[test]
    #[ignore = "checks desktop focus; run by windows-tasks"]
    fn background_typing_into_a_classic_edit_keeps_the_foreground_window() {
        let _session = one_session();
        let desktop = Desktop::open();
        let front = front(&desktop);
        {
            let (mut reader, _events, mut executor) = NativeUi::for_window(desktop.target).unwrap();
            for (label, handle) in [
                ("single line", desktop.editor),
                ("multi line", desktop.multi),
                ("rich edit", desktop.rich),
            ] {
                let target = element_at(&mut reader, handle);
                let result = type_into(&mut executor, target, &format!("{label} text"));
                assert_eq!(
                    unsafe { GetForegroundWindow() },
                    front,
                    "{label} typed: {result:?}"
                );
            }
        }
        let second = second_process();
        let (mut reader, _events, mut executor, form) = second_process_ui(&second);
        let target = named_element(&mut reader, "Howl second process editor");
        let before = unsafe { GetForegroundWindow() };
        let result = type_into(&mut executor, target, "second process text");
        assert_eq!(
            unsafe { GetForegroundWindow() },
            before,
            "second process typed: {result:?}; its form was in front: {}",
            before == form
        );
    }

    #[test]
    #[ignore = "checks desktop focus; run by windows-tasks"]
    fn background_typing_into_a_classic_edit_keeps_the_focused_control() {
        let _session = one_session();
        let desktop = Desktop::open();
        front(&desktop);
        focus_fixture(&desktop, desktop.button);
        {
            let (mut reader, _events, mut executor) = NativeUi::for_window(desktop.target).unwrap();
            for (label, handle) in [
                ("single line", desktop.editor),
                ("multi line", desktop.multi),
                ("rich edit", desktop.rich),
            ] {
                let target = element_at(&mut reader, handle);
                let before = focus_of(desktop.target);
                assert_eq!(before, desktop.button, "the button holds the focus");
                let result = type_into(&mut executor, target, &format!("{label} text"));
                assert_eq!(
                    focus_of(desktop.target),
                    before,
                    "{label} typed: {result:?}"
                );
            }
        }
        let second = second_process();
        let (mut reader, _events, mut executor, form) = second_process_ui(&second);
        let target = named_element(&mut reader, "Howl second process editor");
        let thread = unsafe { GetWindowThreadProcessId(form, None) };
        let before = focus_in(thread);
        assert_ne!(
            before,
            HWND::default(),
            "the second process has a focused control"
        );
        let result = type_into(&mut executor, target, "second process text");
        assert_eq!(focus_in(thread), before, "second process typed: {result:?}");
    }

    #[test]
    #[ignore = "checks desktop focus; run by windows-tasks"]
    fn the_typed_text_arrives_unchanged() {
        let _session = one_session();
        let desktop = Desktop::open();
        front(&desktop);
        {
            let (mut reader, _events, mut executor) = NativeUi::for_window(desktop.target).unwrap();
            for (label, handle, text) in [
                ("single line", desktop.editor, "Howl typed Ω, 42!?"),
                ("multi line", desktop.multi, "first line\r\nsecond line"),
                ("rich edit", desktop.rich, "rich Ω text"),
            ] {
                let target = element_at(&mut reader, handle);
                type_into(&mut executor, target, text).expect(label);
                assert_eq!(control_text(handle), text, "{label}");
            }
        }
        let second = second_process();
        let (mut reader, _events, mut executor, _form) = second_process_ui(&second);
        let target = named_element(&mut reader, "Howl second process editor");
        type_into(&mut executor, target, "second Ω process").expect("second process");
        let target = named_element(&mut reader, "Howl second process editor");
        assert_eq!(reader.value(target).as_deref(), Some("second Ω process"));
    }

    #[test]
    #[ignore = "checks desktop focus; run by windows-tasks"]
    fn background_typing_with_no_focus_safe_way_is_refused() {
        let _session = one_session();
        let desktop = Desktop::open();
        front(&desktop);
        let (mut reader, _events, mut executor) = NativeUi::for_window(desktop.target).unwrap();
        let target = element_at(&mut reader, desktop.status);
        assert_eq!(
            type_into(&mut executor, target, "no way"),
            Err(ActionError::NoFocusSafeWay)
        );
        assert_eq!(control_text(desktop.status), "Status");
    }

    #[test]
    #[ignore = "checks desktop focus; run by windows-tasks"]
    fn background_append_keeps_the_focus_and_adds_the_text() {
        let _session = one_session();
        let desktop = Desktop::open();
        front(&desktop);
        focus_fixture(&desktop, desktop.button);
        let (mut reader, _events, mut executor) = NativeUi::for_window(desktop.target).unwrap();
        let before = focus_of(desktop.target);
        for (operation, expected) in [
            (Operation::Append("one".into()), "one"),
            (Operation::AppendSpoken("two".into()), "one two"),
        ] {
            let target = element_at(&mut reader, desktop.editor);
            executor
                .execute(&Action { target, operation }, Route::BackgroundOnly)
                .expect("the edit is appended to in the background");
            assert_eq!(control_text(desktop.editor), expected);
            assert_eq!(focus_of(desktop.target), before, "after {expected}");
        }
    }

    #[test]
    #[ignore = "checks desktop focus; run by windows-tasks"]
    fn drive_mode_typing_still_focuses_its_target() {
        let _session = one_session();
        let desktop = Desktop::open();
        front(&desktop);
        let (mut reader, _events, mut executor) = NativeUi::for_window(desktop.target).unwrap();
        let target = element_at(&mut reader, desktop.editor);
        let before = FOCUS_TAKEN.load(Ordering::SeqCst);
        executor
            .execute(
                &Action {
                    target,
                    operation: Operation::SetValue("driven in".into()),
                },
                Route::Drive,
            )
            .expect("Drive types into its target");
        assert!(
            FOCUS_TAKEN.load(Ordering::SeqCst) > before,
            "Drive mode still focuses its target"
        );
        assert_eq!(control_text(desktop.editor), "driven in");
    }

    /// A WPF form whose TextBox.Text binding commits on LostFocus, with a Save
    /// button that writes the bound value: the tray's focus behaviour is visible in
    /// the file it saves.
    const WPF_BINDING: &str = r#"
Add-Type -AssemblyName PresentationFramework
[xml]$xaml = @'
<Window xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
        xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Title="Howl WPF leak fixture" Width="420" Height="240"
        WindowStartupLocation="CenterScreen">
  <StackPanel>
    <TextBox Name="Name" AutomationProperties.Name="Name box" Margin="10" Height="30"
             Text="{Binding Text, ElementName=Mirror, UpdateSourceTrigger=LostFocus}"/>
    <TextBox Name="Mirror" Text="old" Margin="10" Height="30"/>
    <TextBox Name="Park" AutomationProperties.Name="Park box" Margin="10" Height="30"/>
    <Button Name="Save" Content="Save" Margin="10" Height="30"/>
  </StackPanel>
</Window>
'@
$window = [Windows.Markup.XamlReader]::Load((New-Object System.Xml.XmlNodeReader $xaml))
$mirror = $window.FindName('Mirror')
$window.FindName('Save').Add_Click({
    [System.IO.File]::WriteAllText($env:HOWL_SAVED, 'saved:' + $mirror.Text)
})
$window.Add_ContentRendered({ [void]$window.Activate(); [void]$mirror.Focus() })
[void]$window.ShowDialog()
"#;

    /// Attach to the WPF fixture, retrying while its window is made.
    fn wpf_ui(process: &SecondProcess) -> (NativeUi, NativeUiEvents, NativeExecutor) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match NativeUi::for_process(process.0.id()) {
                Ok(adapters) => return adapters,
                Err(error) if Instant::now() >= deadline => {
                    panic!("the WPF fixture window is unavailable: {error}")
                }
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
    }

    /// The WPF fixture's Name box, park box and Save button, all from one snapshot:
    /// a new snapshot invalidates the old references.
    fn wpf_controls(reader: &mut NativeUi) -> (ElementRef, ElementRef, ElementRef) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let elements = reader.snapshot().elements;
            let find = |name: &str, role: Role| {
                elements
                    .iter()
                    .find(|element| element.name == name && element.role == role)
                    .map(|element| element.reference)
            };
            if let (Some(name), Some(park), Some(save)) = (
                find("Name box", Role::Edit),
                find("Park box", Role::Edit),
                find("Save", Role::Button),
            ) {
                return (name, park, save);
            }
            if Instant::now() >= deadline {
                panic!("the WPF fixture's controls are in the tree");
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// The name of the control UI Automation says has the focus.
    fn focused_name(session: &Session) -> Option<String> {
        let focused = unsafe { session.automation.GetFocusedElement() }.ok()?;
        Some(unsafe { focused.CurrentName() }.ok()?.to_string())
    }

    /// Waits for Save to write `expected`.
    #[track_caller]
    fn saved_text(saved: &std::path::Path, expected: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let text = std::fs::read_to_string(saved).unwrap_or_default();
            if text == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "Save wrote {text:?}, expected {expected:?}"
            );
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// A tray call turns focus-following on and a background call must not see it,
    /// and the next tray call must see it again: neither route leaks its setting
    /// into the other.
    #[test]
    #[ignore = "checks desktop focus; run by windows-tasks"]
    fn background_and_tray_calls_do_not_leak_focus_settings_into_each_other() {
        let _session = one_session();
        let saved = std::env::temp_dir().join(format!("howl-wpf-leak-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&saved);
        let process = SecondProcess(
            Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-STA",
                    "-Command",
                    WPF_BINDING,
                ])
                .env("HOWL_SAVED", &saved)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("launch the WPF binding fixture"),
        );

        let (mut reader, _events, mut executor) = wpf_ui(&process);

        // A tray call keeps focus-following on, as on main, so the binding commits.
        {
            let (name, _park, save) = wpf_controls(&mut reader);
            executor
                .execute(
                    &Action {
                        target: name,
                        operation: Operation::SetValue("Ada".into()),
                    },
                    Route::ForegroundAllowed,
                )
                .expect("the tray types into the WPF box");
            executor
                .execute(
                    &Action {
                        target: save,
                        operation: Operation::Invoke,
                    },
                    Route::ForegroundAllowed,
                )
                .expect("the tray clicks Save");
        }
        saved_text(&saved, "saved:Ada");

        // A background-only call in the same session must not see that setting on:
        // it may move neither the focused control nor the foreground window.
        {
            let (name, _park, _save) = wpf_controls(&mut reader);
            let focused = focused_name(&executor.session);
            let foreground = unsafe { GetForegroundWindow() };
            executor
                .execute(
                    &Action {
                        target: name,
                        operation: Operation::SetValue("background".into()),
                    },
                    Route::BackgroundOnly,
                )
                .expect("the WPF box takes background text");
            assert_eq!(
                focused_name(&executor.session),
                focused,
                "the background type kept the focused control"
            );
            assert_eq!(
                unsafe { GetForegroundWindow() },
                foreground,
                "the background type kept the foreground window"
            );
        }

        // And the tray again: the background call must leave the setting off.
        {
            let (name, park, save) = wpf_controls(&mut reader);
            executor
                .execute(
                    &Action {
                        target: name,
                        operation: Operation::SetValue("Ada2".into()),
                    },
                    Route::ForegroundAllowed,
                )
                .expect("the tray types into the WPF box again");
            assert_eq!(
                focused_name(&executor.session).as_deref(),
                Some("Name box"),
                "the tray call after a background one focused the box"
            );
            executor
                .execute(
                    &Action {
                        target: park,
                        operation: Operation::SetValue("park".into()),
                    },
                    Route::ForegroundAllowed,
                )
                .expect("the tray moves the focus off the bound box");
            executor
                .execute(
                    &Action {
                        target: save,
                        operation: Operation::Invoke,
                    },
                    Route::ForegroundAllowed,
                )
                .expect("the tray clicks Save again");
        }
        saved_text(&saved, "saved:Ada2");
        let _ = std::fs::remove_file(&saved);
    }
}
