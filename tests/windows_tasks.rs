#![cfg(windows)]

use howlpc::{
    actions::{
        NativeDesktop, NativeExecutor,
        contract::{Action, ActionError, ActionExecutor, Operation, Receipt, Route},
        desktop::{DesktopAction, DesktopError, DesktopExecutor, DesktopReport, WindowInfo},
        gesture::{
            self, GestureError, GestureExecutor, GestureOperator, GestureReport, GestureStop, Guard,
        },
    },
    app::{cli::DEFAULT_TIMEOUT_MS, driver::window::WindowScope},
    browser::{
        CdpBrowser, CdpConfig,
        contract::{Browser, BrowserDriver},
    },
    commands::{
        Grammar,
        contract::{CommandResolver, Resolution},
        gestures::{GestureResolution, resolve_gesture},
        same_name,
        speech::SpeechResolver,
    },
    core::contract::{Engine, Planned, Proceed, Scope, StepOutcome},
    safety::{
        FixedPolicy,
        contract::{Decision, Impact, Proposal, SafetyGate},
    },
    skills::{
        contract::Anchor,
        replay::{Confirmation, ReplayOutcome, ReplayStop, StopReason},
        session::{REPLAY_TIMEOUT, ReplayDesktop, ReplayUi, preview, replay},
        task::{Task, TaskOperation, TaskStep, Template},
    },
    uia::{
        NativeUi, NativeUiEvents,
        contract::{Bounds, Element, Role, Snapshot, UiEvent, UiEvents, UiReader},
    },
    verification::{EventVerifier, contract::Verification},
};
use std::{
    cell::RefCell,
    env, fs, io,
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
    process::{Child, Command},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, RECT, WPARAM},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

const STARTUP: Duration = Duration::from_secs(20);
const COLD_BROWSER_STARTUP: Duration = Duration::from_secs(60);
const EVENT_WAIT: Duration = Duration::from_millis(DEFAULT_TIMEOUT_MS);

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

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = env::temp_dir().join(format!("howlpc-e2e-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).expect("create isolated task workspace");
        Self(path)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match fs::remove_dir_all(&self.0) {
                Ok(()) => break,
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                Err(error) => {
                    eprintln!("could not clean up {}: {error}", self.0.display());
                    break;
                }
            }
        }
    }
}

fn system_app(exe: &str) -> Command {
    let root = PathBuf::from(env::var_os("SystemRoot").expect("SystemRoot"));
    Command::new(root.join(exe))
}

struct Window(HWND, bool);

impl Drop for Window {
    fn drop(&mut self) {
        if self.1 {
            unsafe {
                let _ = PostMessageW(Some(self.0), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

struct Launched(Child);

impl Drop for Launched {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn windows_with(title: impl Fn(&str) -> bool, classes: &[&str]) -> Vec<HWND> {
    let mut found = Vec::new();
    let mut next = unsafe { GetTopWindow(None) };
    while let Ok(window) = next {
        if unsafe { IsWindowVisible(window) }.as_bool() {
            let mut buffer = [0; 512];
            let count = unsafe { GetWindowTextW(window, &mut buffer) };
            if count > 0 && title(&String::from_utf16_lossy(&buffer[..count as usize])) {
                let count = unsafe { GetClassNameW(window, &mut buffer) };
                if count > 0
                    && classes
                        .contains(&String::from_utf16_lossy(&buffer[..count as usize]).as_str())
                {
                    found.push(window);
                }
            }
        }
        next = unsafe { GetWindow(window, GW_HWNDNEXT) };
    }
    found
}

fn window(description: &str, find: impl Fn() -> Vec<HWND>) -> Window {
    Window(
        until(description, || match find().as_slice() {
            [one] => Some(*one),
            _ => None,
        }),
        true,
    )
}

fn native(window: &Window) -> (NativeUi, NativeUiEvents, NativeExecutor) {
    until("attach to the app UI Automation tree", || {
        NativeUi::for_window(window.0).ok()
    })
}

fn wait_for(reader: &mut impl UiReader, description: &str, predicate: impl Fn(&Element) -> bool) {
    let mut last = Vec::new();
    let deadline = Instant::now() + STARTUP;
    while Instant::now() < deadline {
        let snapshot = reader.snapshot();
        if snapshot.elements.iter().any(&predicate) {
            return;
        }
        last = snapshot
            .elements
            .into_iter()
            .map(|e| (e.role, e.name))
            .collect();
        thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out: {description}; last accessible elements: {last:?}");
}

struct Foreground<'a>(&'a mut NativeExecutor);

impl ActionExecutor for Foreground<'_> {
    fn execute(&mut self, action: &Action, _: Route) -> Result<Receipt, ActionError> {
        self.0.execute(action, Route::ForegroundAllowed)
    }
}

struct Drive<'a>(&'a mut NativeExecutor);

impl ActionExecutor for Drive<'_> {
    fn execute(&mut self, action: &Action, _: Route) -> Result<Receipt, ActionError> {
        self.0.execute(action, Route::Drive)
    }
}

fn run_step(
    reader: &mut dyn UiReader,
    events: &mut dyn UiEvents,
    actions: &mut dyn ActionExecutor,
    command: &str,
) -> StepOutcome {
    struct ApproveIsolatedTestStep;

    impl SafetyGate for ApproveIsolatedTestStep {
        fn assess(&self, proposal: &Proposal) -> Decision {
            match FixedPolicy.assess(proposal) {
                Decision::Confirm(Impact::Unknown) => Decision::Allow,
                decision => decision,
            }
        }
    }

    let outcome = Engine {
        reader,
        events,
        commands: &Grammar,
        safety: &ApproveIsolatedTestStep,
        actions,
        verifier: &mut EventVerifier,
    }
    .run_step(command, EVENT_WAIT);
    println!("  {command}: {outcome:?}");
    outcome
}

fn native_step(
    (reader, events, actions): &mut (NativeUi, NativeUiEvents, NativeExecutor),
    command: &str,
) {
    let outcome = run_step(reader, events, &mut Foreground(actions), command);
    assert!(
        matches!(outcome, StepOutcome::Completed(_)),
        "{command}: {outcome:?}"
    );
}

fn keys(window: &Window, modifiers: &[VIRTUAL_KEY], strokes: &[VIRTUAL_KEY]) {
    until("activate only the task window for keyboard input", || {
        if unsafe { GetForegroundWindow() } != window.0 {
            unsafe {
                let _ = SetForegroundWindow(window.0);
            }
        }
        (unsafe { GetForegroundWindow() } == window.0).then_some(())
    });
    let input = |key, flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let mut inputs = Vec::new();
    for &modifier in modifiers {
        inputs.push(input(modifier, KEYBD_EVENT_FLAGS(0)));
    }
    for &stroke in strokes {
        inputs.push(input(stroke, KEYBD_EVENT_FLAGS(0)));
        inputs.push(input(stroke, KEYEVENTF_KEYUP));
    }
    for &modifier in modifiers.iter().rev() {
        inputs.push(input(modifier, KEYEVENTF_KEYUP));
    }
    assert_eq!(unsafe { GetForegroundWindow() }, window.0);
    assert_eq!(
        unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) } as usize,
        inputs.len()
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn drive_types_a_long_line_into_notepad_exactly() {
    let workspace = Workspace::new();
    let name = format!("{}.txt", workspace.0.file_name().unwrap().to_string_lossy());
    let document = workspace.0.join(&name);
    fs::write(&document, "").expect("seed the empty document");
    let notepad = Launched(
        system_app("System32/notepad.exe")
            .arg(&document)
            .spawn()
            .expect("launch Notepad"),
    );
    let mut window = window("Notepad opens the test document", || {
        windows_with(
            |title| title.contains(name.trim_end_matches(".txt")),
            &["Notepad"],
        )
    });
    let mut owner = 0;
    unsafe { GetWindowThreadProcessId(window.0, Some(&mut owner)) };
    window.1 = owner == notepad.0.id();
    let (mut reader, mut events, mut actions) = native(&window);
    wait_for(&mut reader, "Notepad editor", |e| e.role == Role::Edit);
    let text = "Howl drove this line, one key at a time: 1, 2, 3! ".repeat(4);
    let text = text.trim_end();
    let started = Instant::now();
    let outcome = run_step(
        &mut reader,
        &mut events,
        &mut Drive(&mut actions),
        &format!("type \"{text}\""),
    );
    assert!(matches!(outcome, StepOutcome::Completed(_)), "{outcome:?}");
    assert!(
        started.elapsed() >= howlpc::actions::input::TYPE_GAP * (text.len() as u32 - 1),
        "Drive types one character at a time, a gap apart"
    );
    keys(&window, &[VK_CONTROL], &[VK_S]);
    let saved = until("Notepad saves the test document", || {
        fs::read_to_string(&document)
            .ok()
            .filter(|value| !value.is_empty())
    });
    assert_eq!(saved.trim_start_matches('\u{feff}'), text);
    println!("  verified {} characters typed exactly", text.len());
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn notepad_writes_and_saves_a_document() {
    let workspace = Workspace::new();
    let name = format!("{}.txt", workspace.0.file_name().unwrap().to_string_lossy());
    let document = workspace.0.join(&name);
    fs::write(&document, "").expect("seed the empty document");
    let notepad = Launched(
        system_app("System32/notepad.exe")
            .arg(&document)
            .spawn()
            .expect("launch Notepad"),
    );
    let mut window = window("Notepad opens the test document", || {
        windows_with(
            |title| title.contains(name.trim_end_matches(".txt")),
            &["Notepad"],
        )
    });
    let mut owner = 0;
    unsafe { GetWindowThreadProcessId(window.0, Some(&mut owner)) };
    // If Notepad reused an existing window, leave the test tab open.
    window.1 = owner == notepad.0.id();
    let mut adapters = native(&window);
    wait_for(&mut adapters.0, "Notepad editor", |e| e.role == Role::Edit);
    let text = "Howl saved this document";
    native_step(&mut adapters, &format!("type \"{text}\""));
    keys(&window, &[VK_CONTROL], &[VK_S]);
    let saved = until("Notepad saves the test document", || {
        fs::read_to_string(&document)
            .ok()
            .filter(|value| !value.is_empty())
    });
    assert_eq!(saved.trim_start_matches('\u{feff}'), text);
    println!("  verified exact saved document text");

    assert_eq!(
        run_step(
            &mut adapters.0,
            &mut adapters.1,
            &mut Foreground(&mut adapters.2),
            "append \" with a follow-up\"",
        ),
        StepOutcome::Completed(Verification::Verified)
    );
    let previous = windows_with(|title| title == "Save As", &["#32770"]);
    keys(&window, &[VK_CONTROL, VK_SHIFT], &[VK_S]);
    let dialog = Window(
        until("Notepad opens its Save As dialog", || {
            windows_with(|title| title == "Save As", &["#32770"])
                .into_iter()
                .find(|handle| {
                    !previous.contains(handle)
                        && unsafe { GetWindow(*handle, GW_OWNER) }.ok() == Some(window.0)
                })
        }),
        true,
    );
    let mut save = native(&dialog);
    wait_for(
        &mut save.0,
        "Save As exposes the filename edit",
        |element| element.role == Role::Edit && same_name(&element.name, "File name"),
    );
    let copy = workspace.0.join("saved-copy.txt");
    native_step(
        &mut save,
        &format!(
            "type \"{}\" into File name",
            copy.with_extension("").display()
        ),
    );
    let filename = save
        .0
        .snapshot()
        .elements
        .into_iter()
        .find(|element| element.role == Role::Edit && same_name(&element.name, "File name"))
        .expect("filename edit");
    assert_eq!(
        save.2.execute(
            &Action {
                target: filename.reference,
                operation: Operation::Append(".txt".into()),
            },
            Route::BackgroundOnly,
        ),
        Err(ActionError::NeedsForeground)
    );
    native_step(&mut save, "append .txt to File name");
    wait_for(&mut save.0, "Save As exposes the Save button", |element| {
        element.role == Role::Button && same_name(&element.name, "Save")
    });
    assert_eq!(
        run_step(
            &mut save.0,
            &mut save.1,
            &mut Foreground(&mut save.2),
            "click Save"
        ),
        StepOutcome::Completed(Verification::Verified)
    );
    assert_eq!(
        until("Save As writes the copy", || fs::read_to_string(&copy).ok())
            .trim_start_matches('\u{feff}'),
        format!("{text} with a follow-up")
    );
    assert_eq!(
        fs::read_to_string(&document)
            .unwrap()
            .trim_start_matches('\u{feff}'),
        text
    );

    verify_extensionless_copies(&window, &workspace, &format!("{text} with a follow-up"));
    keys(&window, &[VK_CONTROL, VK_SHIFT], &[VK_S]);
    let overwrite = Window(
        until("Notepad opens another Save As dialog", || {
            windows_with(|title| title == "Save As", &["#32770"])
                .into_iter()
                .find(|handle| unsafe { GetWindow(*handle, GW_OWNER) }.ok() == Some(window.0))
        }),
        true,
    );
    let mut save = native(&overwrite);
    native_step(
        &mut save,
        &format!("type \"{}\" into File name", copy.display()),
    );
    assert_eq!(
        run_step(
            &mut save.0,
            &mut save.1,
            &mut Foreground(&mut save.2),
            "click Save"
        ),
        StepOutcome::Completed(Verification::Unknown)
    );
    let confirm = Window(
        until("the overwrite confirmation is still open", || {
            windows_with(|title| title == "Confirm Save As", &["#32770"])
                .into_iter()
                .find(|handle| {
                    matches!(
                        unsafe { GetWindow(*handle, GW_OWNER) }.ok(),
                        Some(owner) if owner == overwrite.0 || owner == window.0
                    )
                })
        }),
        true,
    );
    keys(&confirm, &[], &[VK_ESCAPE]);
    keys(&overwrite, &[], &[VK_ESCAPE]);
    assert_eq!(
        fs::read_to_string(&copy)
            .unwrap()
            .trim_start_matches('\u{feff}'),
        format!("{text} with a follow-up")
    );
}

fn verify_extensionless_copies(window: &Window, workspace: &Workspace, expected_text: &str) {
    let absolute = workspace.0.join("absolute-notes");
    for (name, written) in [
        (
            absolute.display().to_string(),
            absolute.with_extension("txt"),
        ),
        (
            "relative-notes".into(),
            workspace.0.join("relative-notes.txt"),
        ),
    ] {
        keys(window, &[VK_CONTROL, VK_SHIFT], &[VK_S]);
        let dialog = Window(
            until(
                "Notepad opens Save As for an extensionless filename",
                || {
                    windows_with(|title| title == "Save As", &["#32770"])
                        .into_iter()
                        .find(|handle| {
                            unsafe { GetWindow(*handle, GW_OWNER) }.ok() == Some(window.0)
                        })
                },
            ),
            true,
        );
        let mut save = native(&dialog);
        wait_for(&mut save.0, "filename is editable", |element| {
            element.role == Role::Edit && same_name(&element.name, "File name")
        });
        keys(&dialog, &[], &[]);
        if name == "relative-notes" {
            native_step(
                &mut save,
                &format!("type \"{}\\\" into File name", workspace.0.display()),
            );
            assert_eq!(
                run_step(
                    &mut save.0,
                    &mut save.1,
                    &mut Foreground(&mut save.2),
                    "click Save"
                ),
                StepOutcome::Completed(Verification::Unknown)
            );
            wait_for(
                &mut save.0,
                "Save As navigated to the test folder",
                |element| {
                    element.name.starts_with("Address: ")
                        && element
                            .name
                            .contains(workspace.0.file_name().unwrap().to_str().unwrap())
                },
            );
        }
        native_step(&mut save, &format!("type \"{name}\" into File name"));
        let names = save
            .0
            .snapshot()
            .elements
            .into_iter()
            .map(|element| element.name)
            .collect::<Vec<_>>();
        let outcome = run_step(
            &mut save.0,
            &mut save.1,
            &mut Foreground(&mut save.2),
            "click Save",
        );
        assert_eq!(
            fs::read_to_string(&written)
                .unwrap_or_else(|error| panic!("{}: {error}; dialog: {names:?}", written.display()))
                .trim_start_matches('\u{feff}'),
            expected_text
        );
        assert_eq!(
            outcome,
            StepOutcome::Completed(Verification::Verified),
            "{name}: {names:?}"
        );
    }
}

/// The replay side of a saved task on the live desktop, bound to one window so nothing
/// else on the runner is read or acted on.
struct OneWindow(HWND);

impl ReplayDesktop for OneWindow {
    fn windows(&mut self) -> Vec<WindowInfo> {
        NativeDesktop::new()
            .windows()
            .unwrap_or_default()
            .into_iter()
            .filter(|info| info.window.handle == self.0.0 as usize)
            .collect()
    }

    fn execute(&mut self, action: &DesktopAction) -> Result<DesktopReport, DesktopError> {
        NativeDesktop::new().execute(action)
    }

    fn attach(&mut self, window: &WindowInfo) -> Option<Box<dyn Scope>> {
        WindowScope::attach(HWND(window.window.handle as *mut _), window.title.clone())
            .ok()
            .map(|scope| Box::new(scope) as Box<dyn Scope>)
    }
}

/// The user in preview: notes each step a preview shows, and picks `pick` for every
/// action shown before it runs.
struct Previewer {
    pick: Proceed,
    shown: Vec<(String, Option<Bounds>)>,
    outlined: usize,
}

impl ReplayUi for Previewer {
    fn stopped(&self) -> bool {
        false
    }

    fn progress(&mut self, _text: &str) {}

    fn outline(&mut self, _planned: &Planned<'_>) -> Proceed {
        self.outlined += 1;
        self.pick
    }

    fn announce_action(&mut self, _text: &str) -> Proceed {
        self.pick
    }

    fn show_step(&mut self, text: &str, bounds: Option<Bounds>) -> bool {
        self.shown.push((text.to_owned(), bounds));
        true
    }

    fn ask(&mut self, _request: &Confirmation) -> bool {
        false
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn a_previewed_task_changes_nothing_until_it_runs() {
    let workspace = Workspace::new();
    let name = format!("{}.txt", workspace.0.file_name().unwrap().to_string_lossy());
    let document = workspace.0.join(&name);
    fs::write(&document, "").expect("seed the empty document");
    let notepad = Launched(
        system_app("System32/notepad.exe")
            .arg(&document)
            .spawn()
            .expect("launch Notepad"),
    );
    let mut window = window("Notepad opens the test document", || {
        windows_with(
            |title| title.contains(name.trim_end_matches(".txt")),
            &["Notepad"],
        )
    });
    let mut owner = 0;
    unsafe { GetWindowThreadProcessId(window.0, Some(&mut owner)) };
    window.1 = owner == notepad.0.id();
    let mut adapters = native(&window);
    wait_for(&mut adapters.0, "Notepad editor", |e| e.role == Role::Edit);
    let editor = adapters
        .0
        .snapshot()
        .elements
        .into_iter()
        .find(|element| element.role == Role::Edit)
        .expect("Notepad editor");
    let text = "Howl ran this after the preview";
    let task = Task {
        name: "preview note".into(),
        home: None,
        steps: vec![TaskStep::Control {
            anchor: Anchor {
                role: editor.role,
                name: editor.name.clone(),
            },
            operation: TaskOperation::Set(Template::literal(text)),
            impact: Impact::Routine,
        }],
    };
    let saved = || {
        fs::read_to_string(&document)
            .unwrap_or_default()
            .trim_start_matches('\u{feff}')
            .to_owned()
    };

    let mut desk = OneWindow(window.0);
    let mut user = Previewer {
        pick: Proceed::Stop,
        shown: Vec::new(),
        outlined: 0,
    };
    let previewed = preview(&task, &mut desk, &mut user);
    println!("  preview: {}", previewed.reply.message);
    assert!(!previewed.ended, "{}", previewed.reply.message);
    assert_eq!(user.shown.len(), 1);
    assert!(
        user.shown[0].1.is_some(),
        "the editor is outlined: {:?}",
        user.shown
    );
    let stopped = replay(&task, &mut desk, &mut user, &FixedPolicy, REPLAY_TIMEOUT);
    println!("  stopped at the first Go: {}", stopped.reply.message);
    assert_ne!(stopped.outcome, ReplayOutcome::Completed);
    assert_eq!(user.outlined, 1, "the step was shown before it could run");
    // Saving writes whatever the editor holds; a step that ran would show here.
    keys(&window, &[VK_CONTROL], &[VK_S]);
    thread::sleep(Duration::from_secs(1));
    assert_eq!(saved(), "", "nothing changed in preview");

    user.pick = Proceed::Act;
    let ran = replay(&task, &mut desk, &mut user, &FixedPolicy, REPLAY_TIMEOUT);
    println!("  after Go: {}", ran.reply.message);
    assert!(
        matches!(
            &ran.outcome,
            ReplayOutcome::Completed
                | ReplayOutcome::Stopped(ReplayStop {
                    reason: StopReason::NotConfirmed,
                    ..
                })
        ),
        "{}",
        ran.reply.message
    );
    keys(&window, &[VK_CONTROL], &[VK_S]);
    assert_eq!(
        until("Notepad saves the text the task typed", || {
            Some(saved()).filter(|value| !value.is_empty())
        }),
        text
    );
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn calculator_evaluates_an_expression() {
    let find = || {
        windows_with(
            |title| title == "Calculator",
            &["CalcFrame", "ApplicationFrameWindow"],
        )
    };
    let previous = find();
    let _launcher = Launched(
        system_app("System32/calc.exe")
            .spawn()
            .expect("launch Calculator"),
    );
    let window = window("a new Calculator window", || {
        find()
            .into_iter()
            .filter(|handle| !previous.contains(handle))
            .collect()
    });
    let mut adapters = native(&window);
    let initial = adapters.0.snapshot();
    if initial
        .elements
        .iter()
        .any(|element| same_name(&element.name, "Seven"))
    {
        for button in ["Seven", "Multiply by", "Six", "Equals"] {
            native_step(&mut adapters, &format!("click {button}"));
        }
    } else {
        // The classic Server Calculator exposes its result through UIA but its keypad
        // has no accessible button names. Use its standard keyboard bindings.
        keys(
            &window,
            &[],
            &[VK_ESCAPE, VK_7, VK_MULTIPLY, VK_6, VK_RETURN],
        );
    }
    wait_for(&mut adapters.0, "Calculator displays 42", |element| {
        matches!(element.name.trim(), "42" | "Display is 42")
    });
    println!("  UI Automation display: 7 × 6 = 42");
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn explorer_navigates_and_creates_a_folder() {
    let workspace = Workspace::new();
    let root_name = workspace.0.file_name().unwrap().to_str().unwrap();
    let destination = workspace.0.join(format!("{root_name}-destination"));
    fs::create_dir(&destination).expect("seed the navigation target");
    fs::write(destination.join("Destination marker"), "").expect("seed the navigation marker");
    let destination_name = destination.file_name().unwrap().to_str().unwrap();
    let window = open_explorer(&workspace);
    let mut adapters = native(&window);
    wait_for(
        &mut adapters.0,
        "Explorer lists the destination folder",
        |element| element.name == destination_name,
    );
    native_step(&mut adapters, &format!("click {destination_name}"));
    wait_for(
        &mut adapters.0,
        "Explorer is at the destination",
        |element| element.name == "Destination marker",
    );
    keys(&window, &[VK_CONTROL, VK_SHIFT], &[VK_N]);
    let new_folder = destination.join("New folder");
    until("Explorer creates the folder on disk", || {
        new_folder.is_dir().then_some(())
    });
    keys(&window, &[], &[VK_RETURN]);
    println!("  verified Explorer created a folder inside the navigation target");
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn explorer_drags_a_file_into_a_folder_at_the_top_screen_edge() {
    let workspace = Workspace::new();
    let report = workspace.0.join("Howl report.txt");
    let notes = workspace.0.join("Howl notes.txt");
    let archive = workspace.0.join("Howl archive");
    fs::write(&report, "report").expect("seed the file to drag");
    fs::write(&notes, "notes").expect("seed a file that is no drop target");
    fs::create_dir(&archive).expect("seed the destination folder");
    let window = open_explorer(&workspace);
    unsafe {
        let _ = ShowWindow(window.0, SW_RESTORE);
        MoveWindow(window.0, 0, 0, 720, 480, true).expect("move Explorer to the screen corner");
    }
    let mut adapters = native(&window);
    for name in ["Howl report", "Howl notes", "Howl archive"] {
        wait_for(
            &mut adapters.0,
            &format!("Explorer lists {name}"),
            |element| element.name == name || element.name == format!("{name}.txt"),
        );
    }
    adapters.2.allow_foreground(true);

    let (result, asked) = drag(&mut adapters, "drag Howl report to Howl notes");
    assert_eq!(
        result,
        Err(GestureStop::Failed(GestureError::NothingMoved)),
        "a drop onto a plain file moves nothing and never reports done"
    );
    assert_eq!(asked, ["Move: move 'Howl report'".to_owned()]);
    assert!(report.is_file() && notes.is_file(), "both files stay put");

    let into_archive = "drag Howl report to Howl archive";
    let row = destination(&mut adapters.0, into_archive);
    unsafe {
        let mut frame = RECT::default();
        GetWindowRect(window.0, &mut frame).expect("read Explorer's frame");
        MoveWindow(
            window.0,
            frame.left,
            frame.top - row.top + EDGE,
            frame.right - frame.left,
            frame.bottom - frame.top,
            true,
        )
        .expect("lift Explorer so the folder row meets the top screen edge");
    }
    let row = until("the folder row sits at the top screen edge", || {
        let row = destination(&mut adapters.0, into_archive);
        (0..=EDGE + 2).contains(&row.top).then_some(row)
    });
    println!(
        "  the destination row is at {row:?}, {} px below the screen edge",
        row.top
    );

    let (result, asked) = drag(&mut adapters, into_archive);
    let report_moved = archive.join("Howl report.txt");
    assert_eq!(
        result.map(|done| done.verification()),
        Ok(Verification::Verified),
        "the file left the list"
    );
    assert_eq!(asked, ["Move: move 'Howl report'".to_owned()]);
    until("the file is in the folder on disk", || {
        (report_moved.is_file() && !report.exists()).then_some(())
    });
    println!("  verified Explorer moved the dragged file into the folder");
}

/// How far below the top screen edge the drop target's row is put.
const EDGE: i32 = 2;

/// Where the control `command` drops onto is on screen.
fn destination(reader: &mut NativeUi, command: &str) -> Bounds {
    let snapshot = reader.snapshot();
    let GestureResolution::Gesture(proposal) = resolve_gesture(command, &snapshot) else {
        panic!("{command} names no drag");
    };
    let to = *proposal
        .gesture
        .touched()
        .last()
        .expect("a drag has a destination");
    reader.bounds(to).expect("the destination is on screen")
}

/// Resolve `command` in Explorer's window as the tray does, then run the drag through
/// the trusted gesture runner with the real safety policy, approving the question.
fn drag(
    (reader, _, executor): &mut (NativeUi, NativeUiEvents, NativeExecutor),
    command: &str,
) -> (Result<GestureReport, GestureStop>, Vec<String>) {
    struct Approve(Vec<String>);

    impl GestureOperator for Approve {
        fn confirm(&mut self, _: &Element, impact: Impact, what: &str, _: Option<Bounds>) -> bool {
            self.0.push(format!("{impact:?}: {what}"));
            true
        }
    }

    let snapshot = reader.snapshot();
    let GestureResolution::Gesture(proposal) = resolve_gesture(command, &snapshot) else {
        let names: Vec<_> = snapshot
            .elements
            .iter()
            .map(|e| (e.role, &e.name))
            .collect();
        panic!("{command} names no drag; accessible elements: {names:?}");
    };
    for end in proposal.gesture.touched() {
        println!("  {command}: {end:?} at {:?}", reader.bounds(end));
    }
    let mut asker = Approve(Vec::new());
    let result = gesture::run(
        executor,
        &snapshot,
        &proposal.gesture,
        Guard {
            gate: &FixedPolicy,
            require_confirmation: false,
            operator: &mut asker,
        },
    );
    println!("  {command}: {result:?} asked {:?}", asker.0);
    (result, asker.0)
}

fn open_explorer(workspace: &Workspace) -> Window {
    let output = system_app("System32/WindowsPowerShell/v1.0/powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r#"
$ErrorActionPreference = 'Stop'
$path = (Get-Item -LiteralPath $env:HOWLPC_EXPLORER_WORKSPACE).FullName
$shell = New-Object -ComObject Shell.Application
$shell.Explore($path)
$deadline = [DateTime]::UtcNow.AddSeconds(20)
do {
    $locations = @()
    foreach ($window in $shell.Windows()) {
        $location = [Uri]$window.LocationURL
        $locations += "$($window.Name): $location"
        if ($location -and $location.IsAbsoluteUri -and $location.IsFile -and $location.LocalPath -eq $path) {
            $window.HWND
            exit 0
        }
    }
    Start-Sleep -Milliseconds 100
} while ([DateTime]::UtcNow -lt $deadline)
throw "Explorer did not open '$path'; shell windows: $locations"
"#,
        ])
        .env("HOWLPC_EXPLORER_WORKSPACE", &workspace.0)
        .output()
        .expect("launch Explorer through the Windows shell");
    assert!(
        output.status.success(),
        "Explorer launch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let handle = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<isize>()
        .expect("Explorer shell window handle");
    Window(HWND(handle as _), true)
}

const FORM: &str = r#"<!doctype html><title>Howl local form</title>
<form action="/receipt" method="get">
<label>Display name <input name="name" required></label>
<label>Email address <input name="email" type="email" required></label>
<label>Copies <input name="copies" type="number" value="12"></label>
<label>Body <textarea name="body"></textarea></label>
<label>Contact <input name="contact" type="email" value="jane@example." required></label>
<label>Website <input name="website" type="url" value="https://example." required></label>
<label>Phone <input name="phone" type="tel" value="555"></label>
<label>To <input name="to" value="jane"></label>
<label>Alternate recipient <input name="alternate" value="jane."></label>
<label>Reply to <input name="reply" value="cc jane@example."></label>
<label>Mention <input name="mention" value="Meet @"></label>
<label>Note <input name="note" value="Contact jane@example.test soon"></label>
<label>After address <input name="after" value="Contact jane@example.test"></label>
<label>Contains address <input name="contains" value="Follow up"></label>
<label>Literal recipient <input name="literal" value="jane."></label>
<label>Trailing space <input name="trailing" value="Already "></label>
<label>Password <input type="password" value="test-only"></label>
<button>Save response</button>
</form>"#;

fn serve_form(listener: TcpListener, received: mpsc::Sender<String>) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + STARTUP;
    while Instant::now() < deadline {
        let (mut socket, _) = match listener.accept() {
            Ok(connection) => connection,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(error) => return Err(error),
        };
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        socket.set_write_timeout(Some(Duration::from_secs(2)))?;
        let mut request = String::new();
        let mut reader = BufReader::new(&socket);
        match reader.read_line(&mut request) {
            Ok(0) => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            result => {
                result?;
            }
        }
        let target = request
            .split_ascii_whitespace()
            .nth(1)
            .unwrap_or("")
            .to_owned();
        loop {
            request.clear();
            if reader.read_line(&mut request)? == 0 || request == "\r\n" {
                break;
            }
        }
        let receipt = target.strip_prefix("/receipt?");
        let body = if target == "/" {
            FORM
        } else {
            "Response received"
        };
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        )?;
        if let Some(query) = receipt {
            received.send(query.into()).map_err(io::Error::other)?;
            return Ok(());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "no form submission",
    ))
}

struct BrowserAdapter<'a>(&'a RefCell<CdpBrowser>);

impl UiReader for BrowserAdapter<'_> {
    fn snapshot(&mut self) -> Snapshot {
        self.0.borrow_mut().snapshot()
    }
}

impl UiEvents for BrowserAdapter<'_> {
    fn discard_pending(&mut self) {
        self.0.borrow_mut().discard_pending();
    }

    fn next_event(&mut self, timeout: Duration) -> Option<UiEvent> {
        self.0.borrow_mut().next_event(timeout)
    }
}

impl ActionExecutor for BrowserAdapter<'_> {
    fn execute(&mut self, action: &Action, route: Route) -> Result<Receipt, ActionError> {
        self.0.borrow_mut().execute(action, route)
    }
}

#[test]
#[ignore = "requires installed Google Chrome"]
fn chrome_fills_and_submits_a_local_form() {
    let workspace = Workspace::new();
    let mut browser = CdpBrowser::new(CdpConfig {
        profile_dir: Some(workspace.0.join("chrome-profile")),
        headless: true,
        startup_timeout: COLD_BROWSER_STARTUP,
        ..CdpConfig::default()
    });
    browser
        .connect_agent_profile(Browser::Chrome)
        .expect("launch isolated Chrome");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind the form server");
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let (send, receive) = mpsc::channel();
    let server = thread::spawn(move || {
        let result = serve_form(listener, send);
        if let Err(error) = &result {
            eprintln!("form server: {error}");
        }
        result
    });
    until("Chrome accepts navigation to the loopback form", || {
        browser.navigate(&url).ok()
    });
    let browser = RefCell::new(browser);
    let mut reader = BrowserAdapter(&browser);
    let mut events = BrowserAdapter(&browser);
    let mut actions = BrowserAdapter(&browser);
    wait_for(&mut reader, "Chrome exposes the form", |e| {
        e.name == "Display name"
    });
    let copies = until("Chrome exposes the numeric field", || {
        reader
            .snapshot()
            .elements
            .into_iter()
            .find(|e| e.name == "Copies")
    });
    assert_eq!(
        actions.execute(
            &Action {
                target: copies.reference,
                operation: Operation::Append("x".into()),
            },
            Route::BackgroundOnly,
        ),
        Err(ActionError::Unavailable)
    );
    for command in [
        "type \"Howl QA + Tests\" into Display name",
        "append \" Team\" to Display name",
        "type \"qa@example.test\" into Email address",
        "type \"Facilities agenda.\" into Body",
    ] {
        assert_eq!(
            run_step(&mut reader, &mut events, &mut actions, command),
            StepOutcome::Completed(Verification::Verified),
            "{command}"
        );
    }
    let cases: &[(&str, &str, &[&str], Option<&str>)] = &[
        ("Copies", "copies", &["3"], Some("123")),
        (
            "Body",
            "body",
            &[
                "before the meeting",
                "\" starts promptly\"",
                ".",
                "Thanks",
                "!",
            ],
            Some("Facilities agenda. before the meeting starts promptly. Thanks!"),
        ),
        ("Contact", "contact", &["test"], Some("jane@example.test")),
        (
            "Website",
            "website",
            &["test"],
            Some("https://example.test"),
        ),
        ("Phone", "phone", &["1234"], Some("5551234")),
        (
            "To",
            "to",
            &[".doe", "@example.test"],
            Some("jane.doe@example.test"),
        ),
        (
            "Alternate recipient",
            "alternate",
            &["doe@example.test"],
            Some("jane. doe@example.test"),
        ),
        (
            "Reply to",
            "reply",
            &["test"],
            Some("cc jane@example. test"),
        ),
        ("Mention", "mention", &["noon"], Some("Meet @noon")),
        (
            "Note",
            "note",
            &["please"],
            Some("Contact jane@example.test soon please"),
        ),
        (
            "After address",
            "after",
            &["tomorrow"],
            Some("Contact jane@example.test tomorrow"),
        ),
        (
            "Contains address",
            "contains",
            &["with jane@example.test"],
            Some("Follow up with jane@example.test"),
        ),
        (
            "Literal recipient",
            "literal",
            &["\"doe@example.test\""],
            Some("jane.doe@example.test"),
        ),
        (
            "Trailing space",
            "trailing",
            &["spaced"],
            Some("Already spaced"),
        ),
        ("Password", "", &["x"], None),
    ];
    for &(label, _, suffixes, expected) in cases {
        for suffix in suffixes {
            let snapshot = reader.snapshot();
            let action = if label == "Copies" || expected.is_none() {
                let target = snapshot
                    .elements
                    .iter()
                    .find(|element| element.name == label)
                    .unwrap()
                    .reference;
                Action {
                    target,
                    operation: Operation::AppendSpoken((*suffix).into()),
                }
            } else {
                let transcript = format!("append {suffix} into \"{label}\"");
                let Resolution::Action(proposal) =
                    SpeechResolver::default().resolve(&transcript, &snapshot)
                else {
                    panic!("unresolved: {transcript}");
                };
                proposal.action
            };
            let result = actions.execute(&action, Route::BackgroundOnly);
            if expected.is_some() {
                assert!(result.is_ok(), "{label} {suffix:?}: {result:?}");
            } else {
                assert_eq!(result, Err(ActionError::Unavailable), "{label} {suffix:?}");
            }
        }
    }
    assert_eq!(
        run_step(
            &mut reader,
            &mut events,
            &mut actions,
            "click Save response"
        ),
        StepOutcome::Completed(Verification::Verified)
    );
    let query = receive
        .recv_timeout(STARTUP)
        .expect("server received the submitted form");
    assert_eq!(
        form_urlencoded::parse(query.as_bytes()).collect::<Vec<_>>(),
        [
            ("name".into(), "Howl QA + Tests Team".into()),
            ("email".into(), "qa@example.test".into())
        ]
        .into_iter()
        .chain(cases.iter().filter_map(|(_, field, _, expected)| {
            expected.map(|value| ((*field).into(), value.into()))
        }))
        .collect::<Vec<_>>()
    );
    server
        .join()
        .expect("form server thread")
        .expect("serve the form and receipt");
    println!("  loopback HTTP server received the exact form values");
}
