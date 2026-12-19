#![cfg(windows)]

use howlpc::{
    actions::{
        NativeDesktop,
        contract::{Action, ActionError, ActionExecutor, Operation, Route},
        desktop::{
            AppSpec, Attribution, Chord, DesktopAction, DesktopError, DesktopExecutor,
            DesktopReport, OpenReport, PressReport, ShellWindow, SwitchReport, TitleMatch,
            WaitCondition, WaitReport, WindowChange, WindowInfo, WindowQuery, WindowRef,
            WindowSelector, process_stem,
        },
        gesture::{
            Click, Effect, Gesture, GestureError, GestureOperator, GestureReport, GestureStop,
            Guard, MenuSource, Method,
        },
        open::{self, Opening},
    },
    safety::{FixedPolicy, contract::Impact},
    uia::{
        NativeUi,
        contract::{Role, Snapshot, UiReader},
    },
    verification::contract::Verification,
};
use std::{
    env, fs, io,
    path::PathBuf,
    process::{Child, Command},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WPARAM},
    System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, TerminateProcess,
    },
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

const STARTUP: Duration = Duration::from_secs(20);
/// A PowerShell + WinForms fixture JITs its assemblies on first launch, which on a
/// loaded runner can outlast the normal window wait; later launches reuse the
/// warmed images.
const FIXTURE_STARTUP: Duration = Duration::from_secs(60);

fn until<T>(description: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + STARTUP;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out: {description}");
        thread::sleep(Duration::from_millis(100));
    }
}

/// Like `until`, with a caller's bound and the last attempt's error in the message,
/// so a timeout says what the last try saw instead of only the description.
fn until_ready<T>(
    timeout: Duration,
    description: &str,
    mut probe: impl FnMut() -> Result<T, String>,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        let last = match probe() {
            Ok(value) => return value,
            Err(error) => error,
        };
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?}: {description}; last error: {last}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn nonce() -> String {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("howlpc-desktop-{}-{time}", std::process::id())
}

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        let path = env::temp_dir().join(nonce());
        fs::create_dir(&path).expect("create isolated test workspace");
        Self(path)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Err(error) = fs::remove_dir_all(&self.0) {
            if error.kind() == io::ErrorKind::NotFound || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// A process this test launched, held by handle so cleanup can only end that process, even
/// after its id is reused.
struct Owned(HANDLE);

impl Owned {
    /// Hold the launched process, but only when the window Open returned belongs to it: the
    /// test never kills, or sends input to, a process it cannot prove it started.
    fn launched(report: &OpenReport) -> Self {
        let (window, attribution) = report.window.as_ref().expect("Open returned a window");
        assert_eq!(
            (*attribution, window.window.process_id),
            (Attribution::LaunchedProcess, report.process_id),
            "this test needs a Notepad that opens its own process"
        );
        let process = unsafe {
            OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                report.process_id,
            )
        }
        .expect("open the launched process");
        let owned = Self(process);
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(hwnd(window.window), Some(&mut owner)) };
        assert_eq!(
            owner, report.process_id,
            "the handle is the window's process"
        );
        owned
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe {
            let _ = TerminateProcess(self.0, 1);
            let _ = CloseHandle(self.0);
        }
    }
}

struct Launched(Child);

impl Drop for Launched {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn hwnd(window: WindowRef) -> HWND {
    HWND(window.handle as _)
}

fn notepad_path() -> PathBuf {
    PathBuf::from(env::var_os("SystemRoot").expect("SystemRoot")).join(r"System32\notepad.exe")
}

fn run(desktop: &mut NativeDesktop, action: DesktopAction) -> Result<DesktopReport, DesktopError> {
    let result = desktop.execute(&action);
    println!("  {action:?}\n    -> {result:?}");
    result
}

fn open(desktop: &mut NativeDesktop, app: AppSpec) -> (OpenReport, WindowInfo, Owned) {
    let Ok(DesktopReport::Opened(report)) = run(
        desktop,
        DesktopAction::Open {
            app,
            timeout: STARTUP,
        },
    ) else {
        panic!("Notepad launches")
    };
    let owner = Owned::launched(&report);
    let (window, _) = report.window.clone().unwrap();
    (report, window, owner)
}

fn press(
    desktop: &mut NativeDesktop,
    target: WindowRef,
    chord: &str,
) -> Result<PressReport, DesktopError> {
    run(
        desktop,
        DesktopAction::Press {
            target: WindowSelector::Window(target),
            chord: chord.parse::<Chord>().unwrap(),
        },
    )
    .map(|report| match report {
        DesktopReport::Pressed(report) => report,
        other => panic!("unexpected report {other:?}"),
    })
}

fn wait(desktop: &mut NativeDesktop, condition: WaitCondition, timeout: Duration) -> WaitReport {
    match run(desktop, DesktopAction::Wait { condition, timeout }) {
        Ok(DesktopReport::Waited(report)) => report,
        other => panic!("unexpected wait result {other:?}"),
    }
}

fn switch(desktop: &mut NativeDesktop, target: WindowRef) -> SwitchReport {
    match run(
        desktop,
        DesktopAction::SwitchTo(WindowSelector::Window(target)),
    ) {
        Ok(DesktopReport::Switched(report)) => report,
        other => panic!("unexpected switch result {other:?}"),
    }
}

fn hold_shift(up: bool) {
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_SHIFT,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                ..Default::default()
            },
        },
    };
    assert_eq!(unsafe { SendInput(&[input], size_of::<INPUT>() as i32) }, 1);
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn open_returns_notepads_new_window_and_alt_f4_closes_it() {
    let mut desktop = NativeDesktop::new();
    let (report, window, _owner) = open(&mut desktop, AppSpec::Name("notepad".into()));
    assert_eq!(process_stem(&window.process), "notepad");
    assert!(
        window.title.contains("Notepad"),
        "Notepad's own window: {window:?}"
    );
    assert!(unsafe { IsWindowVisible(hwnd(window.window)) }.as_bool());
    assert!(
        desktop
            .windows()
            .unwrap()
            .iter()
            .any(|other| other.window == window.window),
        "the returned window is a live desktop window"
    );
    assert_eq!(
        DesktopReport::Opened(report).verification(),
        Verification::Verified
    );

    let closed = press(&mut desktop, window.window, "Alt+F4").expect("Alt+F4 is sent");
    let gone = wait(
        &mut desktop,
        WaitCondition::ClosesWindow(window.window),
        Duration::from_secs(10),
    );
    assert!(
        gone.met,
        "Alt+F4 closed the untitled, unchanged Notepad window"
    );
    println!(
        "  Alt+F4 press observed {:?}; the wait saw the window close",
        closed.changes
    );
    assert_eq!(
        press(&mut desktop, window.window, "Enter").map(|_| ()),
        Err(DesktopError::StaleWindow),
        "keys are never sent through a closed window's handle"
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn ctrl_s_saves_the_document_to_disk() {
    let workspace = Workspace::new();
    let name = nonce();
    let document = workspace.0.join(format!("{name}.txt"));
    fs::write(&document, "").expect("seed the empty document");
    let notepad = Launched(
        Command::new(notepad_path())
            .arg(&document)
            .spawn()
            .expect("launch Notepad on the test document"),
    );
    let mut desktop = NativeDesktop::new();
    let appeared = wait(
        &mut desktop,
        WaitCondition::Appears(WindowQuery {
            title: Some(TitleMatch::Contains(name.clone())),
            process: Some("notepad".into()),
        }),
        STARTUP,
    );
    assert!(appeared.met, "Notepad shows the test document");
    let window = appeared
        .window
        .expect("the wait names the window that appeared");
    assert_eq!(
        window.window.process_id,
        notepad.0.id(),
        "the document opened in the Notepad process this test started"
    );

    let (mut reader, _events, mut executor) = until("attach UI Automation to Notepad", || {
        NativeUi::for_window(hwnd(window.window)).ok()
    });
    assert_eq!(executor.window(), Some(window.window));
    let editor = until("Notepad exposes its editor", || {
        reader
            .snapshot()
            .elements
            .into_iter()
            .find(|element| matches!(element.role, Role::Edit | Role::Document))
    });
    let text = "Howl saved this with Ctrl+S";
    let mut tries = 0;
    until_ready(STARTUP, "Notepad accepts the document text", || {
        tries += 1;
        match executor.execute(
            &Action {
                target: editor.reference,
                operation: Operation::SetValue(text.into()),
            },
            Route::BackgroundOnly,
        ) {
            Ok(_) => Ok(()),
            // `Interrupted` means the UIA call timed out after the app may already
            // have acted. `SetValue` writes an absolute value, so a repeat cannot
            // double-apply it, and the saved file is still asserted below.
            Err(ActionError::Interrupted) if tries < 3 => Err(format!("try {tries}: interrupted")),
            Err(error) => panic!("set the document text through UI Automation: {error:?}"),
        }
    });
    assert_eq!(
        fs::read_to_string(&document).unwrap(),
        "",
        "nothing saved yet"
    );

    let report = press(&mut desktop, window.window, "Ctrl+S").expect("Ctrl+S is sent");
    assert_eq!(report.target.window, window.window);
    let saved = until("Ctrl+S writes the document", || {
        fs::read_to_string(&document)
            .ok()
            .filter(|value| !value.is_empty())
    });
    assert_eq!(saved.trim_start_matches('\u{feff}'), text);
    println!("  verified the exact document text on disk after Ctrl+S");
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn ctrl_s_opens_save_as_and_refusals_hold_until_escape_and_switch() {
    let mut desktop = NativeDesktop::new();
    let (_, notepad, _owner) = open(&mut desktop, AppSpec::Path(notepad_path()));
    let report = press(&mut desktop, notepad.window, "Ctrl+S").expect("Ctrl+S is sent");
    let save_as = WindowQuery {
        title: Some(TitleMatch::Exact("Save As".into())),
        process: Some(notepad.process.clone()),
    };
    let appeared = wait(&mut desktop, WaitCondition::Appears(save_as), STARTUP);
    assert!(appeared.met, "Ctrl+S on an untitled document opens Save As");
    let dialog = appeared.window.unwrap();
    assert_eq!(
        dialog.owner,
        Some(notepad.window.handle),
        "the dialog belongs to this Notepad"
    );
    // A cold file dialog can take longer than the press's settle time, so the press may
    // report no change; the wait above is the evidence. Anything it did report must be this.
    if let Some(opened) = report.changes.iter().find_map(|change| match change {
        WindowChange::Opened(window) => Some(window),
        _ => None,
    }) {
        assert_eq!(
            opened.window, dialog.window,
            "the press reported the dialog it opened"
        );
        assert_eq!(
            DesktopReport::Pressed(report.clone()).verification(),
            Verification::Verified
        );
    }

    assert_eq!(
        press(&mut desktop, notepad.window, "Ctrl+S").map(|_| ()),
        Err(DesktopError::Disabled),
        "keys are refused for a window behind its modal dialog"
    );
    hold_shift(false);
    let held = press(&mut desktop, dialog.window, "Escape").map(|_| ());
    hold_shift(true);
    assert_eq!(held, Err(DesktopError::UserInputActive));
    assert!(
        unsafe { IsWindowVisible(hwnd(dialog.window)) }.as_bool(),
        "the refused Escape did not close the dialog"
    );

    let escaped = press(&mut desktop, dialog.window, "Escape").expect("Escape is sent");
    let closed = wait(
        &mut desktop,
        WaitCondition::ClosesWindow(dialog.window),
        Duration::from_secs(10),
    );
    assert!(closed.met, "Escape closed Save As: {escaped:?}");

    unsafe {
        let _ = ShowWindow(hwnd(notepad.window), SW_MINIMIZE);
    }
    until("Notepad minimizes", || {
        unsafe { IsIconic(hwnd(notepad.window)) }
            .as_bool()
            .then_some(())
    });
    assert_eq!(
        press(&mut desktop, notepad.window, "Ctrl+S").map(|_| ()),
        Err(DesktopError::Minimized)
    );
    let switched = switch(&mut desktop, notepad.window);
    assert!(switched.restored);
    assert!(
        switched.activated(),
        "switch observed Notepad in front: {switched:?}"
    );
    assert_eq!(unsafe { GetForegroundWindow() }, hwnd(notepad.window));
    assert!(!unsafe { IsIconic(hwnd(notepad.window)) }.as_bool());
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn waits_time_out_honestly_and_observe_a_window_closing() {
    let mut desktop = NativeDesktop::new();
    let timeout = Duration::from_millis(750);
    let never = wait(
        &mut desktop,
        WaitCondition::Appears(WindowQuery::title(nonce())),
        timeout,
    );
    assert!(!never.met);
    assert!(never.window.is_none());
    assert!(
        never.elapsed >= timeout,
        "waited the full timeout: {never:?}"
    );
    assert_eq!(
        DesktopReport::Waited(never).verification(),
        Verification::Unknown
    );

    let (_, notepad, _owner) = open(&mut desktop, AppSpec::Name("notepad".into()));
    let still_open = wait(
        &mut desktop,
        WaitCondition::Closes(WindowQuery {
            title: Some(TitleMatch::Exact(notepad.title.clone())),
            process: Some(notepad.process.clone()),
        }),
        timeout,
    );
    assert!(!still_open.met, "Notepad is still open: {still_open:?}");
    assert!(still_open.elapsed >= timeout);
    assert!(still_open.window.is_some());

    let window = notepad.window;
    let closer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        unsafe {
            let _ = PostMessageW(Some(hwnd(window)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    });
    let closed = wait(
        &mut desktop,
        WaitCondition::ClosesWindow(window),
        Duration::from_secs(10),
    );
    closer.join().unwrap();
    assert!(closed.met, "the wait saw Notepad close: {closed:?}");
    assert!(!closed.already);
    assert_eq!(closed.window.map(|info| info.window), Some(window));
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn a_press_reaches_the_named_window_behind_another() {
    let mut desktop = NativeDesktop::new();
    let (_, behind, _behind_owner) = open(&mut desktop, AppSpec::Path(notepad_path()));
    let (_, front, _front_owner) = open(&mut desktop, AppSpec::Name("notepad".into()));
    assert!(switch(&mut desktop, front.window).activated());
    assert_eq!(unsafe { GetForegroundWindow() }, hwnd(front.window));

    let report = press(&mut desktop, behind.window, "Ctrl+S").expect("Ctrl+S is sent");
    let save_as = WindowQuery {
        title: Some(TitleMatch::Exact("Save As".into())),
        process: Some("notepad".into()),
    };
    let appeared = wait(
        &mut desktop,
        WaitCondition::Appears(save_as.clone()),
        STARTUP,
    );
    assert!(appeared.met, "Ctrl+S opened Save As: {report:?}");
    let dialogs = desktop
        .windows()
        .unwrap()
        .into_iter()
        .filter(|window| save_as.matches(window))
        .collect::<Vec<_>>();
    assert_eq!(
        dialogs
            .iter()
            .map(|dialog| dialog.owner)
            .collect::<Vec<_>>(),
        [Some(behind.window.handle)],
        "the dialog belongs to the window behind, and the window in front got nothing"
    );
    assert!(
        unsafe { IsWindowEnabled(hwnd(front.window)) }.as_bool(),
        "the window that was in front has no dialog"
    );
    let dialog = dialogs[0].window;
    press(&mut desktop, dialog, "Escape").expect("Escape is sent");
    assert!(
        wait(
            &mut desktop,
            WaitCondition::ClosesWindow(dialog),
            Duration::from_secs(10)
        )
        .met
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn shell_windows_are_refused_without_sending_input() {
    let mut desktop = NativeDesktop::new();
    for class in ["Progman", "Shell_TrayWnd"] {
        let Ok(shell) = (unsafe { FindWindowW(&windows::core::HSTRING::from(class), None) }) else {
            println!("  no {class} window on this desktop");
            continue;
        };
        let mut process_id = 0;
        let thread_id = unsafe { GetWindowThreadProcessId(shell, Some(&mut process_id)) };
        let reference = WindowRef {
            handle: shell.0 as usize,
            process_id,
            thread_id,
        };
        if !unsafe { IsWindowVisible(shell) }.as_bool() {
            println!("  {class} is not visible here");
            continue;
        }
        assert_eq!(
            press(&mut desktop, reference, "Alt+F4").map(|_| ()),
            Err(DesktopError::NotAppWindow),
            "{class}"
        );
        assert!(matches!(
            run(
                &mut desktop,
                DesktopAction::SwitchTo(WindowSelector::Window(reference))
            ),
            Err(DesktopError::NotAppWindow)
        ));
    }
    assert!(
        windows_with_title("Shut Down Windows").is_empty(),
        "Alt+F4 never reached the desktop"
    );
}

fn windows_with_title(title: &str) -> Vec<HWND> {
    let title = windows::core::HSTRING::from(title);
    unsafe { FindWindowW(None, &title) }.into_iter().collect()
}

const GESTURE_FIXTURE: &str = r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$form = New-Object Windows.Forms.Form
$form.Text = 'Howl gesture fixture'
$form.Width = 560
$form.Height = 380
$form.TopMost = $true
$form.StartPosition = 'CenterScreen'
$menu = New-Object Windows.Forms.MainMenu
$file = $menu.MenuItems.Add('File')
$saveAs = $file.MenuItems.Add('Save as')
$saveAs.Add_Click({ $form.Text = 'Howl saved as' })
$delete = $file.MenuItems.Add('Delete')
$delete.Add_Click({ $form.Text = 'Howl deleted' })
$form.Menu = $menu
$size = New-Object Windows.Forms.ComboBox
$size.DropDownStyle = 'DropDownList'
$size.AccessibleName = 'Size'
[void]$size.Items.AddRange(@('Small', 'Large'))
$size.SelectedIndex = 0
$size.Location = New-Object Drawing.Point(20, 40)
$size.Add_SelectedIndexChanged({ $form.Text = 'Howl size ' + $size.SelectedItem })
$double = New-Object Windows.Forms.Label
$double.Text = 'Double target'
$double.Location = New-Object Drawing.Point(20, 80)
$double.Size = New-Object Drawing.Size(200, 30)
$double.Add_DoubleClick({ $form.Text = 'Howl double clicked' })
$context = New-Object Windows.Forms.ContextMenu
$rename = $context.MenuItems.Add('Rename')
$rename.Add_Click({ $form.Text = 'Howl renamed' })
$remove = $context.MenuItems.Add('Remove')
$remove.Add_Click({ $form.Text = 'Howl removed' })
$notes = New-Object Windows.Forms.Label
$notes.Text = 'Context target'
$notes.Location = New-Object Drawing.Point(20, 120)
$notes.Size = New-Object Drawing.Size(200, 30)
$notes.ContextMenu = $context
$source = New-Object Windows.Forms.Label
$source.Text = 'Drag source'
$source.Location = New-Object Drawing.Point(20, 180)
$source.Size = New-Object Drawing.Size(160, 60)
$source.BackColor = [Drawing.Color]::LightBlue
$source.Add_MouseDown({ [void]$source.DoDragDrop('howl', 'Copy') })
$target = New-Object Windows.Forms.ListBox
$target.AccessibleName = 'Drop target'
$target.Location = New-Object Drawing.Point(300, 180)
$target.Size = New-Object Drawing.Size(160, 60)
$target.AllowDrop = $true
$target.Add_DragEnter({ param($sender, $e) $e.Effect = 'Copy' })
$target.Add_DragDrop({ [void]$target.Items.Add('Drag source'); $form.Text = 'Howl dropped' })
$tick = New-Object Windows.Forms.Label
$tick.Text = 'Tick 0'
$tick.Location = New-Object Drawing.Point(300, 260)
$tick.Size = New-Object Drawing.Size(160, 20)
$ticks = 0
$timer = New-Object Windows.Forms.Timer
$timer.Interval = 100
$timer.Add_Tick({ $script:ticks++; $tick.Text = "Tick $script:ticks" })
$timer.Start()
$colors = New-Object Windows.Forms.ListBox
$colors.AccessibleName = 'Colors'
[void]$colors.Items.AddRange(@('Red', 'Green', 'Blue'))
$colors.Location = New-Object Drawing.Point(300, 40)
$colors.Size = New-Object Drawing.Size(160, 80)
$colors.Add_SelectedIndexChanged({ $form.Text = 'Howl color ' + $colors.SelectedItem })
$secret = New-Object Windows.Forms.TextBox
$secret.UseSystemPasswordChar = $true
$secret.AccessibleName = 'Secret'
$secret.Location = New-Object Drawing.Point(20, 260)
$secret.Width = 200
$form.Controls.AddRange(@($size, $double, $notes, $source, $target, $colors, $tick, $secret))
$form.Add_Shown({ $form.Activate() })
[Windows.Forms.Application]::Run($form)
"#;

/// A WPF window with one slider, which UI Automation exposes with RangeValue.
const SLIDER_FIXTURE: &str = r#"
Add-Type -AssemblyName PresentationFramework
$window = New-Object Windows.Window
$window.Title = 'Howl slider fixture'
$window.Width = 360
$window.Height = 160
$window.Topmost = $true
$window.WindowStartupLocation = 'CenterScreen'
$level = New-Object Windows.Controls.Slider
$level.Minimum = 0
$level.Maximum = 10
$level.Margin = '20'
[Windows.Automation.AutomationProperties]::SetName($level, 'Level')
$level.Add_ValueChanged({ $window.Title = 'Howl level ' + $level.Value })
$window.Content = $level
[void]$window.ShowDialog()
"#;

struct GestureFixture {
    _process: Launched,
    reader: NativeUi,
    executor: howlpc::actions::NativeExecutor,
}

impl GestureFixture {
    fn launch() -> Self {
        Self::launch_script(GESTURE_FIXTURE, "Drop target")
    }

    /// Start `script` in PowerShell and wait until its window lists `ready`.
    fn launch_script(script: &str, ready: &str) -> Self {
        let mut process = Launched(
            Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
                .spawn()
                .expect("launch the gesture fixture"),
        );
        let pid = process.0.id();
        let (reader, _events, executor) =
            until_ready(FIXTURE_STARTUP, "the gesture fixture window", || {
                if let Ok(Some(status)) = process.0.try_wait() {
                    return Err(format!("the fixture process exited: {status}"));
                }
                NativeUi::for_process(pid).map_err(|error| format!("{error:?}"))
            });
        let mut fixture = Self {
            _process: process,
            reader,
            executor,
        };
        until_ready(FIXTURE_STARTUP, "the fixture's controls", || {
            let shown: Vec<String> = fixture
                .reader
                .snapshot()
                .elements
                .into_iter()
                .map(|element| element.name)
                .collect();
            shown
                .iter()
                .any(|name| name.as_str() == ready)
                .then_some(())
                .ok_or_else(|| format!("{ready:?} is not listed; listed: {shown:?}"))
        });
        fixture
    }

    fn snapshot(&mut self) -> Snapshot {
        self.reader.snapshot()
    }

    fn run(
        &mut self,
        gesture: impl FnOnce(&Snapshot) -> Gesture,
        approve: bool,
        stop: &dyn Fn() -> bool,
    ) -> (Result<GestureReport, GestureStop>, Vec<String>) {
        let snapshot = self.snapshot();
        let gesture = gesture(&snapshot);
        let mut operator = Asker {
            approve,
            asked: Vec::new(),
            stop,
        };
        let result = howlpc::actions::gesture::run(
            &mut self.executor,
            &snapshot,
            &gesture,
            Guard {
                gate: &FixedPolicy,
                require_confirmation: false,
                operator: &mut operator,
            },
        );
        let asked = operator.asked;
        println!("  {gesture:?}\n    -> {result:?} asked {asked:?}");
        (result, asked)
    }
}

impl Drop for GestureFixture {
    /// Windows lets a process bring a window to the front only while it owns the last
    /// input. A test that acted through UI Automation patterns alone leaves that with the
    /// fixture it is about to kill, so the next test's own window could not come forward.
    /// A motionless mouse event takes it back.
    fn drop(&mut self) {
        let still = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: MOUSEEVENTF_MOVE,
                    ..Default::default()
                },
            },
        };
        unsafe { SendInput(&[still], size_of::<INPUT>() as i32) };
    }
}

struct Asker<'a> {
    approve: bool,
    asked: Vec<String>,
    stop: &'a dyn Fn() -> bool,
}

impl GestureOperator for Asker<'_> {
    fn confirm(
        &mut self,
        _target: &howlpc::uia::contract::Element,
        impact: Impact,
        what: &str,
        _bounds: Option<howlpc::uia::contract::Bounds>,
    ) -> bool {
        self.asked.push(format!("{impact:?}: {what}"));
        self.approve
    }

    fn stopped(&self) -> bool {
        (self.stop)()
    }
}

fn named(snapshot: &Snapshot, name: &str) -> howlpc::uia::contract::ElementRef {
    snapshot
        .elements
        .iter()
        .find(|element| element.name == name)
        .unwrap_or_else(|| panic!("{name} is in the fixture's UIA tree"))
        .reference
}

fn left_button_up() -> bool {
    let state = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) };
    state >= 0
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn menus_choose_only_the_named_item_and_ask_before_delete() {
    let mut fixture = GestureFixture::launch();
    let file = |snapshot: &Snapshot| MenuSource::Opener(named(snapshot, "File"));

    let (result, asked) = fixture.run(
        |s| Gesture::Choose {
            menu: file(s),
            item: "Delete".into(),
        },
        false,
        &|| false,
    );
    assert_eq!(result, Err(GestureStop::Declined(Impact::Delete)));
    assert_eq!(asked, ["Delete: choose 'Delete'"]);
    assert!(windows_with_title("Howl deleted").is_empty());

    let (result, _) = fixture.run(
        |s| Gesture::Choose {
            menu: file(s),
            item: "Save".into(),
        },
        true,
        &|| false,
    );
    assert!(
        matches!(result, Err(GestureStop::NoSuchItem { ref offered }) if offered.contains(&"Save as".to_string())),
        "{result:?}"
    );
    assert!(windows_with_title("Howl saved as").is_empty());

    let (result, asked) = fixture.run(
        |s| Gesture::Choose {
            menu: file(s),
            item: "save as".into(),
        },
        true,
        &|| false,
    );
    assert!(asked.is_empty());
    assert_eq!(result.unwrap().verification(), Verification::Verified);
    until("Save as ran", || {
        (!windows_with_title("Howl saved as").is_empty()).then_some(())
    });
    assert!(windows_with_title("Howl deleted").is_empty());
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn combo_boxes_select_the_named_entry() {
    let mut fixture = GestureFixture::launch();
    let (result, _) = fixture.run(
        |s| Gesture::Choose {
            menu: MenuSource::Opener(named(s, "Size")),
            item: "Large".into(),
        },
        true,
        &|| false,
    );
    let report = result.unwrap();
    assert_eq!(
        report.method,
        Method::Input,
        "the item was clicked as a user would"
    );
    assert_eq!(report.verification(), Verification::Verified);
    until("the combo box changed", || {
        (!windows_with_title("Howl size Large").is_empty()).then_some(())
    });
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn right_click_opens_a_context_menu_whose_remove_item_asks() {
    let mut fixture = GestureFixture::launch();
    let (result, _) = fixture.run(
        |s| Gesture::Click {
            target: named(s, "Context target"),
            click: Click::Right,
        },
        true,
        &|| false,
    );
    let report = result.unwrap();
    assert_eq!(report.expected, Effect::MenuOpened);
    assert_eq!(report.verification(), Verification::Verified);

    let (result, asked) = fixture.run(
        |s| Gesture::Choose {
            menu: MenuSource::ContextOf(named(s, "Context target")),
            item: "Remove".into(),
        },
        false,
        &|| false,
    );
    assert_eq!(result, Err(GestureStop::Declined(Impact::Delete)));
    assert_eq!(asked, ["Delete: choose 'Remove'"]);
    assert!(windows_with_title("Howl removed").is_empty());

    let (result, _) = fixture.run(
        |s| Gesture::Choose {
            menu: MenuSource::ContextOf(named(s, "Context target")),
            item: "Rename".into(),
        },
        true,
        &|| false,
    );
    assert_eq!(result.unwrap().verification(), Verification::Verified);
    assert!(!windows_with_title("Howl renamed").is_empty());
    assert!(left_button_up());
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn double_click_and_drag_take_effect_and_hold_nothing() {
    let mut fixture = GestureFixture::launch();
    let (result, _) = fixture.run(
        |s| Gesture::Click {
            target: named(s, "Double target"),
            click: Click::Double,
        },
        true,
        &|| false,
    );
    assert_eq!(result.unwrap().verification(), Verification::Verified);
    assert!(!windows_with_title("Howl double clicked").is_empty());

    let (result, _) = fixture.run(
        |s| Gesture::Drag {
            from: named(s, "Drag source"),
            to: named(s, "Drop target"),
        },
        true,
        &|| false,
    );
    assert_eq!(result.unwrap().verification(), Verification::Verified);
    assert!(!windows_with_title("Howl dropped").is_empty());
    assert!(left_button_up());
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn a_drop_nothing_takes_fails_while_the_window_keeps_changing() {
    let mut fixture = GestureFixture::launch();
    let (result, _) = fixture.run(
        |s| Gesture::Drag {
            from: named(s, "Drag source"),
            to: named(s, "Double target"),
        },
        true,
        &|| false,
    );
    assert_eq!(
        result,
        Err(GestureStop::Failed(GestureError::NothingMoved)),
        "a ticking label is no proof of a drop"
    );
    assert!(windows_with_title("Howl dropped").is_empty());
    assert!(left_button_up());
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn a_slider_drag_sets_its_value_through_range_value_without_the_pointer() {
    let mut fixture = GestureFixture::launch_script(SLIDER_FIXTURE, "Level");
    let (result, asked) = fixture.run(
        |s| Gesture::Slide {
            target: named(s, "Level"),
            to: "7".into(),
            onto: None,
        },
        false,
        &|| false,
    );
    let report = result.unwrap();
    assert_eq!(report.method, Method::RangeValue);
    assert_eq!(report.verification(), Verification::Verified);
    assert!(
        asked.is_empty(),
        "a slider is not moved anywhere: {asked:?}"
    );
    assert!(!windows_with_title("Howl level 7").is_empty());

    let (result, _) = fixture.run(
        |s| Gesture::Slide {
            target: named(s, "Level"),
            to: "11".into(),
            onto: None,
        },
        false,
        &|| false,
    );
    assert_eq!(
        result,
        Err(GestureStop::Failed(GestureError::Unavailable)),
        "a value past the end is refused, not clamped"
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn a_drag_stopped_midway_releases_the_mouse_button() {
    let mut fixture = GestureFixture::launch();
    let held_when_stopped = std::cell::Cell::new(false);
    let stop = || {
        if !left_button_up() {
            held_when_stopped.set(true);
        }
        held_when_stopped.get()
    };
    let (result, _) = fixture.run(
        |s| Gesture::Drag {
            from: named(s, "Drag source"),
            to: named(s, "Drop target"),
        },
        true,
        &stop,
    );
    assert_eq!(result, Err(GestureStop::Failed(GestureError::Stopped)));
    assert!(
        held_when_stopped.get(),
        "the stop came while the button was down"
    );
    until("the left button is up", || left_button_up().then_some(()));
    thread::sleep(Duration::from_millis(500));
    assert!(windows_with_title("Howl dropped").is_empty());
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn a_plain_list_selects_only_the_named_item() {
    let mut fixture = GestureFixture::launch();
    let colors = |snapshot: &Snapshot| MenuSource::Opener(named(snapshot, "Colors"));
    let (result, _) = fixture.run(
        |s| Gesture::Choose {
            menu: colors(s),
            item: "Purple".into(),
        },
        true,
        &|| false,
    );
    assert!(
        matches!(result, Err(GestureStop::NoSuchItem { ref offered }) if offered.contains(&"Blue".to_string())),
        "{result:?}"
    );
    thread::sleep(Duration::from_millis(300));
    assert!(
        windows_with_title("Howl gesture fixture").len() == 1,
        "nothing in the list was clicked"
    );

    let (result, _) = fixture.run(
        |s| Gesture::Choose {
            menu: colors(s),
            item: "Blue".into(),
        },
        true,
        &|| false,
    );
    let report = result.unwrap();
    assert_eq!(report.method, Method::SelectionItem);
    assert_eq!(report.verification(), Verification::Verified);
    assert!(windows_with_title("Howl color Red").is_empty());
    assert!(windows_with_title("Howl color Green").is_empty());
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn pasting_into_a_password_field_from_its_context_menu_is_refused() {
    let mut fixture = GestureFixture::launch();
    let (result, asked) = fixture.run(
        |s| Gesture::Choose {
            menu: MenuSource::ContextOf(named(s, "Secret")),
            item: "Paste".into(),
        },
        true,
        &|| false,
    );
    assert!(
        matches!(result, Err(GestureStop::PasswordField(_))),
        "{result:?}"
    );
    assert!(asked.is_empty());
    assert!(left_button_up());
}

const WPF_PASSWORD_FIXTURE: &str = r#"
Add-Type -AssemblyName PresentationFramework
[xml]$xaml = @'
<Window xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
        Title="Howl WPF password fixture" Width="420" Height="240"
        WindowStartupLocation="CenterScreen">
  <DockPanel>
    <Menu DockPanel.Dock="Top">
      <MenuItem Header="_Edit">
        <MenuItem Header="_Paste" Name="PasteItem"/>
      </MenuItem>
    </Menu>
    <PasswordBox Name="Secret" Margin="20" Height="30" VerticalAlignment="Top"/>
  </DockPanel>
</Window>
'@
$window = [Windows.Markup.XamlReader]::Load((New-Object System.Xml.XmlNodeReader $xaml))
$secret = $window.FindName('Secret')
$window.FindName('PasteItem').Add_Click({ $window.Title = 'Howl pasted' })
$window.Add_ContentRendered({ [void]$window.Activate(); [void]$secret.Focus() })
[void]$window.ShowDialog()
"#;

/// A WPF window's focus handle is the whole window, which reads as no password field;
/// only UI Automation's focused element shows the password box.
#[test]
#[ignore = "requires an interactive Windows desktop"]
fn paste_from_a_menu_is_refused_into_a_wpf_password_box_behind_another_window() {
    let process = Launched(
        Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-STA",
                "-Command",
                WPF_PASSWORD_FIXTURE,
            ])
            .spawn()
            .expect("launch the WPF password fixture"),
    );
    let pid = process.0.id();
    let (mut reader, _events, mut executor) =
        until("the WPF fixture window", || NativeUi::for_process(pid).ok());
    until("the WPF fixture's Edit menu", || {
        reader
            .snapshot()
            .elements
            .iter()
            .any(|element| element.name == "Edit")
            .then_some(())
    });
    let wpf = until("the WPF fixture's window handle", || {
        windows_with_title("Howl WPF password fixture")
            .first()
            .copied()
    });
    let mut desktop = NativeDesktop::new();
    let (_, _notepad, _owner) = open(&mut desktop, AppSpec::Path(notepad_path()));
    thread::sleep(Duration::from_millis(300));
    println!(
        "  WPF fixture in front before the gesture: {}",
        unsafe { GetForegroundWindow() } == wpf
    );

    let snapshot = reader.snapshot();
    let gesture = Gesture::Choose {
        menu: MenuSource::Opener(named(&snapshot, "Edit")),
        item: "Paste".into(),
    };
    let mut operator = Asker {
        approve: true,
        asked: Vec::new(),
        stop: &|| false,
    };
    let result = howlpc::actions::gesture::run(
        &mut executor,
        &snapshot,
        &gesture,
        Guard {
            gate: &FixedPolicy,
            require_confirmation: false,
            operator: &mut operator,
        },
    );
    println!("  {gesture:?}\n    -> {result:?}");
    assert!(
        matches!(result, Err(GestureStop::PasswordField(_))),
        "{result:?}"
    );
    thread::sleep(Duration::from_millis(300));
    assert!(windows_with_title("Howl pasted").is_empty());
    drop(process);
}

const WPF_BINDING_FIXTURE: &str = r#"
Add-Type -AssemblyName PresentationFramework
[xml]$xaml = @'
<Window xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
        xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Title="Howl WPF binding fixture" Width="420" Height="240"
        WindowStartupLocation="CenterScreen">
  <StackPanel>
    <TextBox Name="Name" AutomationProperties.Name="Name box" Margin="10" Height="30"
             Text="{Binding Text, ElementName=Mirror, UpdateSourceTrigger=LostFocus}"/>
    <TextBox Name="Mirror" Text="old" Margin="10" Height="30"/>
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

/// A WPF TextBox.Text binding commits on LostFocus by default. Before, UI Automation
/// focused the box on SetValue and the button on Invoke, so "type, then click Save"
/// committed. With that focus gone, the old value may be saved instead.
#[test]
#[ignore = "requires an interactive Windows desktop"]
fn typing_then_invoking_save_commits_a_lost_focus_binding() {
    let workspace = Workspace::new();
    let saved = workspace.0.join("saved.txt");
    let process = Launched(
        Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-STA",
                "-Command",
                WPF_BINDING_FIXTURE,
            ])
            .env("HOWL_SAVED", &saved)
            .spawn()
            .expect("launch the WPF binding fixture"),
    );
    let pid = process.0.id();
    let (mut reader, _events, mut executor) =
        until("the WPF fixture window", || NativeUi::for_process(pid).ok());
    // Both references come from one snapshot: a new snapshot invalidates the old ones.
    let (name, save) = until("the WPF fixture's controls", || {
        let elements = reader.snapshot().elements;
        let find = |name: &str, role: Role| {
            elements
                .iter()
                .find(|element| element.name == name && element.role == role)
                .map(|element| element.reference)
        };
        Some((find("Name box", Role::Edit)?, find("Save", Role::Button)?))
    });

    executor
        .execute(
            &Action {
                target: name,
                operation: Operation::SetValue("Ada".into()),
            },
            Route::ForegroundAllowed,
        )
        .expect("the WPF box takes the text");
    executor
        .execute(
            &Action {
                target: save,
                operation: Operation::Invoke,
            },
            Route::ForegroundAllowed,
        )
        .expect("the WPF button is invoked");

    let written = until("Save writes the bound value", || {
        fs::read_to_string(&saved).ok()
    });
    assert_eq!(
        written, "saved:Ada",
        "typing then Save commits the lost-focus binding"
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn keys_that_type_into_a_focused_password_field_are_refused() {
    let title = nonce();
    let script = format!(
        r#"
Add-Type -AssemblyName System.Windows.Forms
$form = New-Object Windows.Forms.Form
$form.Text = '{title}'
$form.TopMost = $true
$secret = New-Object Windows.Forms.TextBox
$secret.UseSystemPasswordChar = $true
$secret.Dock = 'Top'
$form.Controls.Add($secret)
$form.ActiveControl = $secret
$form.Add_Shown({{ $form.Activate() }})
[Windows.Forms.Application]::Run($form)
"#
    );
    let _process = Launched(
        Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", &script])
            .spawn()
            .expect("launch the password fixture"),
    );
    let mut desktop = NativeDesktop::new();
    let query = WindowQuery {
        title: Some(TitleMatch::Exact(title.clone())),
        process: None,
    };
    let shown = wait(&mut desktop, WaitCondition::Appears(query.clone()), STARTUP);
    assert!(shown.met, "the password fixture is shown: {shown:?}");
    let target = WindowSelector::Query(query);
    for chord in ["A", "Shift+A", "Ctrl+V", "Shift+Insert", "Space"] {
        let result = run(
            &mut desktop,
            DesktopAction::Press {
                target: target.clone(),
                chord: chord.parse().unwrap(),
            },
        );
        assert!(
            matches!(result, Err(DesktopError::PasswordField(_))),
            "{chord}: {result:?}"
        );
    }
    let tab = run(
        &mut desktop,
        DesktopAction::Press {
            target,
            chord: "Tab".parse().unwrap(),
        },
    );
    assert!(tab.is_ok(), "{tab:?}");
}

/// Ends the process that owns a window this test opened when the test ends.
struct OpenedWindow(WindowInfo);

impl Drop for OpenedWindow {
    fn drop(&mut self) {
        unsafe {
            if let Ok(process) = OpenProcess(PROCESS_TERMINATE, false, self.0.window.process_id) {
                let _ = TerminateProcess(process, 1);
                let _ = CloseHandle(process);
            }
        }
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn open_finds_an_app_by_its_start_menu_name_and_launches_it_from_there() {
    let mut desktop = NativeDesktop::new();
    let installed = desktop.installed_apps();
    println!("  {} Start menu apps: {installed:?}", installed.len());
    let notepad = installed
        .iter()
        .find(|app| app.name == "Notepad")
        .expect("the Start menu lists Notepad");
    let opening = desktop.opening("notepad").expect("Notepad resolves");
    let Opening::Launch {
        app: app @ AppSpec::Shell { .. },
        runs,
    } = opening
    else {
        panic!("Notepad opens from the Start menu, not App Paths or PATH: {opening:?}");
    };
    assert_eq!(
        app,
        AppSpec::Shell {
            target: format!(r"shell:AppsFolder\{}", notepad.id),
            window: ShellWindow::Program("notepad".into()),
        }
    );
    assert_eq!(runs, notepad.runs(), "what the entry starts is judged");
    let Ok(DesktopReport::Opened(report)) = run(
        &mut desktop,
        DesktopAction::Open {
            app,
            timeout: STARTUP,
        },
    ) else {
        panic!("Notepad opens from the Start menu")
    };
    let (window, _) = report.window.clone().expect("its window is found");
    let _window = OpenedWindow(window.clone());
    assert_eq!(process_stem(&window.process), "notepad", "{window:?}");
    assert_eq!(
        DesktopReport::Opened(report).verification(),
        Verification::Verified
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn open_and_switch_bring_a_running_app_forward_without_starting_another() {
    let mut desktop = NativeDesktop::new();
    let (_, notepad, _owner) = open(&mut desktop, AppSpec::Path(notepad_path()));
    unsafe {
        let _ = ShowWindow(hwnd(notepad.window), SW_MINIMIZE);
    }
    let notepads = |desktop: &NativeDesktop| {
        desktop
            .windows()
            .unwrap()
            .iter()
            .filter(|window| process_stem(&window.process) == "notepad")
            .count()
    };
    let before = notepads(&desktop);
    for name in ["Notepad", notepad.title.as_str()] {
        let opening = desktop.opening(name).expect("Notepad resolves");
        assert_eq!(opening, Opening::Switch(notepad.clone()), "{name}");
        assert_eq!(
            open::running(name, &desktop.windows().unwrap()),
            Ok(notepad.clone())
        );
        let switched = switch(&mut desktop, notepad.window);
        assert!(switched.activated(), "{switched:?}");
        unsafe {
            let _ = ShowWindow(hwnd(notepad.window), SW_MINIMIZE);
        }
    }
    assert_eq!(notepads(&desktop), before, "no second Notepad started");
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn open_downloads_shows_the_downloads_folder() {
    let mut desktop = NativeDesktop::new();
    let opening = desktop.opening("Downloads").expect("Downloads resolves");
    let Opening::Launch {
        app: app @ AppSpec::Shell { .. },
        ..
    } = opening
    else {
        panic!("Downloads opens through the shell: {opening:?}");
    };
    let Ok(DesktopReport::Opened(report)) = run(
        &mut desktop,
        DesktopAction::Open {
            app,
            timeout: STARTUP,
        },
    ) else {
        panic!("Downloads opens")
    };
    let (window, attribution) = report.window.clone().expect("its window is found");
    unsafe {
        let _ = PostMessageW(Some(hwnd(window.window)), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    assert_eq!(attribution, Attribution::Title, "{window:?}");
    assert!(window.title.contains("Downloads"), "{window:?}");
}

#[test]
fn only_a_system_program_no_user_can_change_counts_as_protected() {
    let desktop = NativeDesktop::new();
    let system = PathBuf::from(env::var("SystemRoot").expect("SystemRoot")).join("System32");
    let notepad = system.join("notepad.exe");
    assert!(
        desktop.protected(&notepad.to_string_lossy()),
        "{} is protected",
        notepad.display()
    );
    assert!(
        desktop.protected(r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\notepad.exe"),
        "System32's known-folder form is read from the PC"
    );
    let planted = env::temp_dir().join(format!("howl-protected-{}", std::process::id()));
    fs::create_dir_all(&planted).unwrap();
    let copy = planted.join("mspaint.exe");
    fs::copy(&notepad, &copy).unwrap();
    let protected = desktop.protected(&copy.to_string_lossy());
    fs::remove_dir_all(&planted).unwrap();
    assert!(!protected, "a program the user can write is not protected");
    assert!(!desktop.protected(r"C:\Windows\no-such-program.exe"));
    assert!(!desktop.protected(r"Z:\Windows\notepad.exe"));
}
