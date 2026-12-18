use howlpc::{
    actions::{
        FixtureExecutor,
        contract::{Action, ActionError, ActionExecutor, Operation, Receipt, Route},
    },
    commands::{
        Grammar,
        contract::{CommandResolver, Resolution},
        speech::SpeechResolver,
    },
    core::contract::{Engine, StepOutcome},
    safety::{
        AuditedPolicy, FixedPolicy,
        contract::{Decision, Impact, Proposal, SafetyGate},
    },
    uia::{
        FixtureEventSink, FixtureUi,
        contract::{
            ChangeKind, Element, ElementRef, Role, Snapshot, TreeQuality, UiEvent, UiEvents,
            UiReader,
        },
    },
    verification::{EventVerifier, contract::Verification},
};
use std::{env, fs, path::PathBuf, process::Command, time::Duration};

const SAVE: ElementRef = ElementRef { snapshot: 1, id: 1 };
const SAVE_INVOKED: UiEvent = UiEvent {
    source: SAVE,
    kind: ChangeKind::Invoked,
};
const TIMEOUT: Duration = Duration::from_secs(1);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(name: &str) -> Self {
        let path = env::temp_dir().join(format!("howlpc-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn save_snapshot() -> Snapshot {
    Snapshot {
        version: SAVE.snapshot,
        quality: TreeQuality::Usable,
        elements: vec![Element {
            reference: SAVE,
            role: Role::Button,
            name: "Save".into(),
        }],
    }
}

fn save_action() -> Action {
    Action {
        target: SAVE,
        operation: Operation::Invoke,
    }
}

fn run(
    snapshot: Snapshot,
    events: &mut dyn UiEvents,
    command: &str,
    resolver: &dyn CommandResolver,
    executor: &mut dyn ActionExecutor,
) -> StepOutcome {
    Engine {
        reader: &mut FixtureUi::new(snapshot, []),
        events,
        commands: resolver,
        safety: &FixedPolicy,
        actions: executor,
        verifier: &mut EventVerifier,
    }
    .run_step(command, TIMEOUT)
}

struct NeverExecute;

impl ActionExecutor for NeverExecute {
    fn execute(&mut self, _action: &Action, _route: Route) -> Result<Receipt, ActionError> {
        panic!("the action must not be executed")
    }
}

struct EvidenceExecutor {
    sink: FixtureEventSink,
    emitted: Option<UiEvent>,
}

impl ActionExecutor for EvidenceExecutor {
    fn is_simulated(&self) -> bool {
        true
    }

    fn execute(&mut self, _action: &Action, _route: Route) -> Result<Receipt, ActionError> {
        if let Some(event) = self.emitted {
            self.sink.emit(event);
        }
        Ok(Receipt {
            expected: SAVE_INVOKED,
        })
    }
}

struct FixedProposal(Impact);

impl CommandResolver for FixedProposal {
    fn resolve(&self, _command: &str, _snapshot: &Snapshot) -> Resolution {
        Resolution::Action(Proposal {
            action: save_action(),
            impact: self.0,
        })
    }
}

struct Snapshots(std::vec::IntoIter<Snapshot>);

impl UiReader for Snapshots {
    fn snapshot(&mut self) -> Snapshot {
        self.0
            .next()
            .expect("a later clause should not run after a stop")
    }
}

#[test]
fn spoken_compound_refreshes_targets_and_stops_at_safety_confirmation() {
    let first = save_snapshot();
    let mut second = first.clone();
    second.version += 1;
    second.elements[0].reference.snapshot = second.version;
    second.elements[0].name = "Blue Send".into();
    let mut events = FixtureUi::new(first.clone(), []);
    let mut executor = FixtureExecutor::new(first.clone(), events.event_sink());
    let outcomes = Engine {
        reader: &mut Snapshots(vec![first, second].into_iter()),
        events: &mut events,
        commands: &Grammar,
        safety: &FixedPolicy,
        actions: &mut executor,
        verifier: &mut EventVerifier,
    }
    .run_spoken_request(
        "Um, could you tap Save and then hit the blue send button and then click Save",
        &SpeechResolver::default(),
        TIMEOUT,
    );
    assert_eq!(
        outcomes,
        [
            StepOutcome::Completed(Verification::Verified),
            StepOutcome::NeedsConfirmation(Impact::Send),
        ],
    );
}

#[test]
fn spoken_compound_runs_bare_button_between_explicit_commands() {
    let snapshot = save_snapshot();
    let mut events = FixtureUi::new(snapshot.clone(), []);
    let mut executor = FixtureExecutor::new(snapshot.clone(), events.event_sink());
    let outcomes = Engine {
        reader: &mut FixtureUi::new(snapshot, []),
        events: &mut events,
        commands: &Grammar,
        safety: &FixedPolicy,
        actions: &mut executor,
        verifier: &mut EventVerifier,
    }
    .run_spoken_request(
        "click Save then save then click Save",
        &SpeechResolver::default(),
        TIMEOUT,
    );
    assert_eq!(
        outcomes,
        [StepOutcome::Completed(Verification::Verified); 3]
    );
}

#[test]
fn spoken_compound_does_not_continue_after_unverified_action() {
    let snapshot = save_snapshot();
    let mut events = FixtureUi::new(snapshot.clone(), []);
    let mut executor = EvidenceExecutor {
        sink: events.event_sink(),
        emitted: None,
    };
    let outcomes = Engine {
        reader: &mut Snapshots(vec![snapshot].into_iter()),
        events: &mut events,
        commands: &Grammar,
        safety: &FixedPolicy,
        actions: &mut executor,
        verifier: &mut EventVerifier,
    }
    .run_spoken_request(
        "Tap Save then click Save",
        &SpeechResolver::default(),
        TIMEOUT,
    );
    assert_eq!(outcomes, [StepOutcome::Completed(Verification::Unknown)]);
}

#[test]
fn audited_gate_stops_sensitive_dispatch_and_appends_metadata_only() {
    let dir = TestDirectory::new("safety");
    let path = dir.0.join("audit.log");
    let gate = AuditedPolicy::open(&path).unwrap();
    let cases = [
        ("Send message", Impact::Send, "Confirm(Send)"),
        ("Delete file", Impact::Delete, "Confirm(Delete)"),
        ("Pay now", Impact::Pay, "Confirm(Pay)"),
        ("Allow access", Impact::Permissions, "Confirm(Permissions)"),
        ("Install update", Impact::Install, "Confirm(Install)"),
        ("User Account Control", Impact::AdminOrUac, "Block"),
    ];
    for (name, impact, _) in cases {
        let mut snapshot = save_snapshot();
        snapshot.elements[0].name = name.into();
        let outcome = Engine {
            reader: &mut FixtureUi::new(snapshot, []),
            events: &mut FixtureUi::default(),
            commands: &Grammar,
            safety: &gate,
            actions: &mut NeverExecute,
            verifier: &mut EventVerifier,
        }
        .run_step(&format!("click {name}"), TIMEOUT);
        assert_eq!(
            outcome,
            if impact == Impact::AdminOrUac {
                StepOutcome::Blocked
            } else {
                StepOutcome::NeedsConfirmation(impact)
            }
        );
    }
    drop(gate);

    let gate = AuditedPolicy::open(&path).unwrap();
    assert_eq!(
        gate.assess(&Proposal {
            action: Action {
                target: SAVE,
                operation: Operation::SetValue("private\ntext".into()),
            },
            impact: Impact::Unknown,
        }),
        Decision::Confirm(Impact::Unknown),
    );
    let log = fs::read_to_string(&path).unwrap();
    let mut entries = log.lines().map(|line| {
        let (time, metadata) = line.split_once(' ').unwrap();
        assert!(
            time.strip_prefix("unix_ms=")
                .unwrap()
                .parse::<u128>()
                .unwrap()
                > 0
        );
        metadata
    });
    for (_, impact, decision) in cases {
        assert_eq!(
            entries.next().unwrap(),
            format!("snapshot=1 target=1 operation=invoke impact={impact:?} decision={decision}")
        );
    }
    assert_eq!(
        entries.next(),
        Some("snapshot=1 target=1 operation=set_value impact=Unknown decision=Confirm(Unknown)")
    );
    assert_eq!(entries.next(), None);
}

#[cfg(windows)]
#[test]
fn voice_demo_checks_the_audit_log_before_starting_voice_input() {
    let dir = TestDirectory::new("voice-audit-blocked");
    fs::create_dir(dir.0.join("howlpc-audit.log")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_howl"))
        .args(["--voice", "libvosk.dll", "model"])
        .current_dir(&dir.0)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.starts_with("Demo blocked:"), "{stderr}");
}

#[test]
fn voice_file_requires_voice_configuration_and_rejects_text_commands() {
    let dir = TestDirectory::new("voice-file-options");
    for (args, error) in [
        (
            &["--voice-file", "clip.pcm"][..],
            "--voice-file requires --voice",
        ),
        (
            &[
                "--voice",
                "libvosk.dll",
                "model",
                "--voice-file",
                "clip.pcm",
                "click",
                "save",
            ][..],
            "cannot combine --voice with a text command",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_howl"))
            .args(args)
            .current_dir(&dir.0)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(error), "{stderr}");
    }
}

#[cfg(windows)]
#[test]
fn voice_file_rejects_invalid_recordings_without_opening_the_microphone() {
    let dir = TestDirectory::new("voice-file-format");
    let audio = dir.0.join("clip.pcm");
    for (data, error) in [
        (Vec::new(), "expected up to 30 s of 16 kHz mono"),
        (vec![0], "expected up to 30 s of 16 kHz mono"),
        (b"RIFF\0\0\0\0WAVE".to_vec(), "malformed RIFF/WAV"),
        (
            vec![0; 16_000 * 2 * 30 + 2],
            "expected up to 30 s of 16 kHz mono",
        ),
    ] {
        fs::write(&audio, data).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_howl"))
            .args(["--voice", "libvosk.dll", "model", "--voice-file"])
            .arg(&audio)
            .current_dir(&dir.0)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(error), "{stderr}");
        assert_eq!(fs::read(dir.0.join("howlpc-audit.log")).unwrap(), b"");
    }
}

#[test]
fn unrelated_event_does_not_verify_the_action() {
    let snapshot = save_snapshot();
    let mut events = FixtureUi::new(snapshot.clone(), []);
    let unrelated = UiEvent {
        source: ElementRef {
            snapshot: 0,
            ..SAVE
        },
        kind: ChangeKind::Invoked,
    };
    let mut executor = EvidenceExecutor {
        sink: events.event_sink(),
        emitted: Some(unrelated),
    };

    assert_eq!(
        run(snapshot, &mut events, "click save", &Grammar, &mut executor),
        StepOutcome::Completed(Verification::Unknown),
    );
}

#[test]
fn matching_evidence_queued_before_dispatch_does_not_verify_the_action() {
    let snapshot = save_snapshot();
    let mut events = FixtureUi::new(snapshot.clone(), [SAVE_INVOKED]);
    let mut executor = EvidenceExecutor {
        sink: events.event_sink(),
        emitted: None,
    };

    assert_eq!(
        run(snapshot, &mut events, "click save", &Grammar, &mut executor),
        StepOutcome::Completed(Verification::Unknown),
    );
}

#[test]
fn stale_target_fails_before_verification() {
    let mut newer = save_snapshot();
    newer.version += 1;
    let mut events = FixtureUi::default();
    let mut executor = FixtureExecutor::new(newer, events.event_sink());

    assert_eq!(
        run(
            save_snapshot(),
            &mut events,
            "click save",
            &Grammar,
            &mut executor
        ),
        StepOutcome::ActionFailed(ActionError::StaleTarget),
    );
}

#[test]
fn no_match_or_multiple_matches_do_not_execute() {
    let mut snapshot = save_snapshot();
    let mut duplicate = snapshot.elements[0].clone();
    duplicate.reference.id += 1;
    snapshot.elements.push(duplicate);

    assert_eq!(
        run(
            snapshot.clone(),
            &mut FixtureUi::default(),
            "open calendar",
            &Grammar,
            &mut NeverExecute
        ),
        StepOutcome::Unmatched,
    );
    assert_eq!(
        run(
            snapshot,
            &mut FixtureUi::default(),
            "click save",
            &Grammar,
            &mut NeverExecute
        ),
        StepOutcome::Ambiguous,
    );
}

#[test]
fn confirmation_and_blocked_proposals_do_not_execute() {
    for impact in [
        Impact::Send,
        Impact::Delete,
        Impact::Pay,
        Impact::Permissions,
        Impact::Install,
        Impact::Unknown,
    ] {
        assert_eq!(
            run(
                save_snapshot(),
                &mut FixtureUi::default(),
                "",
                &FixedProposal(impact),
                &mut NeverExecute
            ),
            StepOutcome::NeedsConfirmation(impact),
        );
    }
    assert_eq!(
        run(
            save_snapshot(),
            &mut FixtureUi::default(),
            "",
            &FixedProposal(Impact::AdminOrUac),
            &mut NeverExecute
        ),
        StepOutcome::Blocked,
    );
}

#[test]
fn dispatch_reassesses_routine_proposals_against_the_live_target() {
    let routine = FixedProposal(Impact::Routine);
    let mut snapshot = save_snapshot();
    let mut events = FixtureUi::default();
    assert_eq!(
        run(
            snapshot.clone(),
            &mut events,
            "",
            &routine,
            &mut NeverExecute
        ),
        StepOutcome::NeedsConfirmation(Impact::Unknown),
    );
    snapshot.elements[0].name = "Run as administrator".into();
    assert_eq!(
        run(
            snapshot.clone(),
            &mut events,
            "",
            &routine,
            &mut NeverExecute
        ),
        StepOutcome::Blocked,
    );
    snapshot.elements.push(snapshot.elements[0].clone());
    assert_eq!(
        run(snapshot, &mut events, "", &routine, &mut NeverExecute),
        StepOutcome::ActionFailed(ActionError::StaleTarget),
    );
}

/// A window whose "Clean up" button opens a standard delete-confirmation dialog.
mod dialog_window {
    use super::*;
    use howlpc::core::contract::Scope;
    use std::{cell::RefCell, collections::VecDeque, rc::Rc};

    pub type Calls = Rc<RefCell<Vec<String>>>;

    pub struct CleanUpWindow {
        pub in_dialog: bool,
        /// The click lands but the executor times out waiting on the modal dialog.
        pub invoke_times_out: bool,
        /// The executor sends nothing because the click needs the screen, while a
        /// dialog of the same process opens anyway.
        pub needs_foreground: bool,
        opening: bool,
        pending: VecDeque<UiEvent>,
        pub calls: Calls,
    }

    impl CleanUpWindow {
        pub fn new() -> Self {
            Self {
                in_dialog: false,
                invoke_times_out: false,
                needs_foreground: false,
                opening: false,
                pending: VecDeque::new(),
                calls: Calls::default(),
            }
        }

        fn call(&self, name: impl Into<String>) {
            self.calls.borrow_mut().push(name.into());
        }
    }

    pub fn element(snapshot: u64, id: u64, role: Role, name: &str) -> Element {
        Element {
            reference: ElementRef { snapshot, id },
            role,
            name: name.into(),
        }
    }

    impl UiReader for CleanUpWindow {
        fn snapshot(&mut self) -> Snapshot {
            let elements = if self.in_dialog {
                vec![
                    element(
                        2,
                        1,
                        Role::Other,
                        "These 3 files will be permanently deleted.",
                    ),
                    element(2, 2, Role::Button, "OK"),
                    element(2, 3, Role::Button, "Cancel"),
                ]
            } else {
                vec![
                    element(1, 1, Role::Button, "Clean up"),
                    element(1, 2, Role::Button, "Save"),
                ]
            };
            Snapshot {
                version: if self.in_dialog { 2 } else { 1 },
                quality: TreeQuality::Usable,
                elements,
            }
        }
    }

    impl UiEvents for CleanUpWindow {
        fn discard_pending(&mut self) {
            self.call("discard_pending");
            self.pending.clear();
        }

        fn next_event(&mut self, _timeout: Duration) -> Option<UiEvent> {
            self.pending.pop_front()
        }
    }

    impl Scope for CleanUpWindow {
        fn execute(&mut self, action: &Action, _route: Route) -> Result<Receipt, ActionError> {
            let current = self.snapshot();
            if action.target.snapshot != current.version {
                return Err(ActionError::StaleTarget);
            }
            let name = current
                .elements
                .iter()
                .find(|element| element.reference == action.target)
                .map(|element| element.name.clone())
                .ok_or(ActionError::StaleTarget)?;
            self.call(format!("execute {name}"));
            self.opening = !self.in_dialog && name == "Clean up";
            if self.needs_foreground {
                return Err(ActionError::NeedsForeground);
            }
            if self.invoke_times_out {
                return Err(ActionError::Unavailable);
            }
            let expected = UiEvent {
                source: action.target,
                kind: ChangeKind::Invoked,
            };
            self.pending.push_back(expected);
            Ok(Receipt { expected })
        }

        fn title(&mut self) -> Option<String> {
            Some(if self.in_dialog { "Clean up" } else { "Files" }.into())
        }

        fn before_action(&mut self, _action: &Action, target: &Element) {
            self.call(format!("before_action {}", target.name));
        }

        fn follow_dialog(&mut self) -> Option<String> {
            self.call("follow_dialog");
            if std::mem::take(&mut self.opening) {
                self.in_dialog = true;
                return Some("Clean up".into());
            }
            None
        }
    }
}

#[test]
fn the_instruction_loop_follows_a_dialog_the_action_opened_and_checks_it() {
    use dialog_window::CleanUpWindow;
    use howlpc::core::contract::{
        InstructionLoop, NoOperator, Operator, Planned, Settings, Stage, Step,
    };

    #[derive(Default)]
    struct Stages(Vec<Stage>);

    impl Operator for Stages {
        fn confirm(&mut self, _planned: &Planned<'_>) -> bool {
            false
        }

        fn stage(&mut self, stage: Stage) {
            self.0.push(stage);
        }
    }

    let mut window = CleanUpWindow::new();
    let mut stages = Stages::default();
    let settings = Settings {
        route: Route::BackgroundOnly,
        confirm_live: false,
        timeout: TIMEOUT,
    };
    let resolver = SpeechResolver::default();
    let opened = InstructionLoop {
        scope: &mut window,
        safety: &FixedPolicy,
        verifier: &mut EventVerifier,
        operator: &mut stages,
        settings,
    }
    .run(Step::command("click Clean up", &resolver));
    assert_eq!(
        opened.outcome,
        StepOutcome::Completed(Verification::Verified)
    );
    assert_eq!(opened.dialog.as_deref(), Some("Clean up"));
    assert_eq!(
        stages.0,
        [
            Stage::Resolved,
            Stage::Checked(Decision::Allow),
            Stage::Outlined,
            Stage::Acted,
            Stage::DialogFollowed,
            Stage::Verified(Verification::Verified),
        ]
    );
    assert!(window.in_dialog, "the dialog is now the scope");

    // The next step resolves inside the dialog, and its OK carries the dialog's Delete.
    let ok = InstructionLoop {
        scope: &mut window,
        safety: &FixedPolicy,
        verifier: &mut EventVerifier,
        operator: &mut NoOperator,
        settings,
    }
    .run(Step::command("click OK", &resolver));
    assert_eq!(ok.outcome, StepOutcome::NeedsConfirmation(Impact::Delete));
    assert_eq!(ok.target.map(|target| target.name).as_deref(), Some("OK"));
    assert_eq!(
        window.calls.borrow().as_slice(),
        [
            "before_action Clean up",
            "discard_pending",
            "execute Clean up",
            "follow_dialog",
        ]
    );
}

#[test]
fn a_step_resolved_by_its_caller_runs_the_same_loop() {
    use dialog_window::{CleanUpWindow, element};
    use howlpc::core::contract::{InstructionLoop, NoOperator, Resolved, Settings, Step};

    // The planner and replay hand the loop their own resolution; safety still applies.
    let mut window = CleanUpWindow::new();
    window.in_dialog = true;
    let ok = element(2, 2, Role::Button, "OK");
    let report = InstructionLoop {
        scope: &mut window,
        safety: &FixedPolicy,
        verifier: &mut EventVerifier,
        operator: &mut NoOperator,
        settings: Settings {
            route: Route::BackgroundOnly,
            confirm_live: false,
            timeout: TIMEOUT,
        },
    }
    .run(Step::new(|_: &Snapshot| {
        Resolved::Proposal(Proposal {
            action: Action {
                target: ok.reference,
                operation: Operation::Invoke,
            },
            impact: Impact::Routine,
        })
    }));
    assert_eq!(
        report.outcome,
        StepOutcome::NeedsConfirmation(Impact::Delete)
    );
    assert!(window.calls.borrow().is_empty(), "nothing ran");

    let suggested = InstructionLoop {
        scope: &mut window,
        safety: &FixedPolicy,
        verifier: &mut EventVerifier,
        operator: &mut NoOperator,
        settings: Settings {
            route: Route::BackgroundOnly,
            confirm_live: false,
            timeout: TIMEOUT,
        },
    }
    .run(Step::new(|_: &Snapshot| {
        Resolved::Suggested(Action {
            target: ElementRef { snapshot: 2, id: 3 },
            operation: Operation::Invoke,
        })
    }));
    assert_eq!(
        suggested.outcome,
        StepOutcome::NeedsConfirmation(Impact::Unknown),
        "a model's suggestion always asks"
    );
}

#[test]
fn a_click_that_times_out_on_the_modal_dialog_it_opened_still_follows_it() {
    use dialog_window::CleanUpWindow;
    use howlpc::core::contract::{InstructionLoop, NoOperator, Settings, Step};

    let resolver = SpeechResolver::default();
    let settings = Settings {
        route: Route::BackgroundOnly,
        confirm_live: false,
        timeout: TIMEOUT,
    };
    let mut window = CleanUpWindow::new();
    window.invoke_times_out = true;
    let opened = InstructionLoop {
        scope: &mut window,
        safety: &FixedPolicy,
        verifier: &mut EventVerifier,
        operator: &mut NoOperator,
        settings,
    }
    .run(Step::command("click Clean up", &resolver));
    assert_eq!(
        opened.outcome,
        StepOutcome::Completed(Verification::Verified)
    );
    assert_eq!(opened.dialog.as_deref(), Some("Clean up"));
    assert!(window.in_dialog);

    // With no dialog to show for it, a failed action stays failed.
    let failed = InstructionLoop {
        scope: &mut window,
        safety: &FixedPolicy,
        verifier: &mut EventVerifier,
        operator: &mut NoOperator,
        settings,
    }
    .run(Step::command("click Cancel", &resolver));
    assert_eq!(
        failed.outcome,
        StepOutcome::ActionFailed(ActionError::Unavailable)
    );
    assert_eq!(failed.dialog, None);
}

/// An action that sent nothing never counts as done, even when a dialog of the same
/// process opens meanwhile.
#[test]
fn an_action_that_needs_the_screen_fails_even_when_a_dialog_opens() {
    use dialog_window::CleanUpWindow;
    use howlpc::core::contract::{InstructionLoop, NoOperator, Settings, Step};

    let resolver = SpeechResolver::default();
    let mut window = CleanUpWindow::new();
    window.needs_foreground = true;
    let report = InstructionLoop {
        scope: &mut window,
        safety: &FixedPolicy,
        verifier: &mut EventVerifier,
        operator: &mut NoOperator,
        settings: Settings {
            route: Route::BackgroundOnly,
            confirm_live: false,
            timeout: TIMEOUT,
        },
    }
    .run(Step::command("click Clean up", &resolver));
    assert_eq!(
        report.outcome,
        StepOutcome::ActionFailed(ActionError::NeedsForeground)
    );
    assert_eq!(report.dialog, None);
    assert!(!window.in_dialog, "the dialog was not followed");
}

/// A field that fills in while its typing is outlined. The overwrite question that
/// follows is approved, and the step then waits on the operator's hold again, so a
/// pause or Stop that came in meanwhile still holds the approved step.
#[test]
fn an_overwrite_approved_after_the_outline_waits_for_the_hold_again() {
    use howlpc::core::contract::{
        InstructionLoop, Operator, Planned, Proceed, Scope, Settings, Step,
    };
    use std::{cell::RefCell, rc::Rc};

    type Calls = Rc<RefCell<Vec<String>>>;

    struct Form {
        filled: Rc<RefCell<bool>>,
        calls: Calls,
    }

    impl UiReader for Form {
        fn snapshot(&mut self) -> Snapshot {
            Snapshot {
                version: 1,
                quality: TreeQuality::Usable,
                elements: vec![Element {
                    reference: ElementRef { snapshot: 1, id: 1 },
                    role: Role::Edit,
                    name: "Name".into(),
                }],
            }
        }

        fn value(&mut self, _element: ElementRef) -> Option<String> {
            Some(if *self.filled.borrow() { "Ada" } else { "" }.into())
        }
    }

    impl UiEvents for Form {
        fn discard_pending(&mut self) {}

        fn next_event(&mut self, _timeout: Duration) -> Option<UiEvent> {
            None
        }
    }

    impl Scope for Form {
        fn execute(&mut self, action: &Action, _route: Route) -> Result<Receipt, ActionError> {
            self.calls.borrow_mut().push("execute".into());
            Ok(Receipt {
                expected: UiEvent {
                    source: action.target,
                    kind: ChangeKind::ValueChanged,
                },
            })
        }
    }

    /// Text arrives while the first outline shows; the second hold is answered with
    /// `release`, as Continue (true) or Stop while still paused (false).
    struct Holding {
        filled: Rc<RefCell<bool>>,
        calls: Calls,
        release: bool,
    }

    impl Operator for Holding {
        fn confirm(&mut self, planned: &Planned<'_>) -> bool {
            self.calls
                .borrow_mut()
                .push(format!("confirm {:?}", planned.impact));
            true
        }

        fn about_to_act(&mut self, planned: &Planned<'_>) -> Proceed {
            self.calls
                .borrow_mut()
                .push(format!("hold approved={}", planned.approved));
            let first = !*self.filled.borrow();
            *self.filled.borrow_mut() = true;
            (first || self.release).into()
        }
    }

    for release in [false, true] {
        let filled = Rc::new(RefCell::new(false));
        let calls = Calls::default();
        let report = InstructionLoop {
            scope: &mut Form {
                filled: filled.clone(),
                calls: calls.clone(),
            },
            safety: &FixedPolicy,
            verifier: &mut EventVerifier,
            operator: &mut Holding {
                filled,
                calls: calls.clone(),
                release,
            },
            settings: Settings {
                route: Route::BackgroundOnly,
                confirm_live: false,
                timeout: Duration::from_millis(10),
            },
        }
        .run(Step::command(
            "type Grace into Name",
            &SpeechResolver::default(),
        ));
        let mut expected = vec![
            "hold approved=false".to_string(),
            "confirm Delete".into(),
            "hold approved=true".into(),
        ];
        if release {
            expected.push("execute".into());
            assert!(report.approved);
            assert_ne!(report.outcome, StepOutcome::Stopped);
        } else {
            assert_eq!(report.outcome, StepOutcome::Stopped, "nothing ran");
        }
        assert_eq!(*calls.borrow(), expected);
    }
}

mod paste_window {
    use super::*;
    use howlpc::core::contract::{Operator, Planned, Proceed, Scope};
    use std::{cell::Cell, rc::Rc};

    /// A window with a visible Paste button and a paste item in a list. The focused control
    /// is a password field, a plain field, or cannot be read.
    pub struct PasteWindow {
        pub focus: Rc<Cell<Option<bool>>>,
        pub executed: Vec<String>,
        pending: Vec<UiEvent>,
    }

    impl PasteWindow {
        pub fn new(focus: Option<bool>) -> Self {
            Self {
                focus: Rc::new(Cell::new(focus)),
                executed: Vec::new(),
                pending: Vec::new(),
            }
        }
    }

    impl UiReader for PasteWindow {
        fn snapshot(&mut self) -> Snapshot {
            Snapshot {
                version: 1,
                quality: TreeQuality::Usable,
                elements: vec![
                    dialog_window::element(1, 1, Role::Button, "Paste"),
                    dialog_window::element(1, 2, Role::Other, "Paste as plain text"),
                ],
            }
        }

        fn focus_is_password(&mut self) -> Option<bool> {
            self.focus.get()
        }
    }

    impl UiEvents for PasteWindow {
        fn discard_pending(&mut self) {
            self.pending.clear();
        }

        fn next_event(&mut self, _timeout: Duration) -> Option<UiEvent> {
            self.pending.pop()
        }
    }

    impl Scope for PasteWindow {
        fn execute(&mut self, action: &Action, _route: Route) -> Result<Receipt, ActionError> {
            self.executed.push(format!("{:?}", action.operation));
            let expected = UiEvent {
                source: action.target,
                kind: ChangeKind::Invoked,
            };
            self.pending.push(expected);
            Ok(Receipt { expected })
        }
    }

    /// Approves every question and records what was outlined. Outlining can move the
    /// focus, as a real outline window can.
    #[derive(Default)]
    pub struct Outlines {
        pub outlined: usize,
        /// Set, outlining moves the focus to a password field.
        pub focus_moves: Option<Rc<Cell<Option<bool>>>>,
    }

    impl Operator for Outlines {
        fn confirm(&mut self, _planned: &Planned<'_>) -> bool {
            true
        }

        fn about_to_act(&mut self, _planned: &Planned<'_>) -> Proceed {
            self.outlined += 1;
            if let Some(focus) = &self.focus_moves {
                focus.set(Some(true));
            }
            Proceed::Act
        }
    }
}

#[test]
fn a_click_on_paste_is_refused_while_the_focus_is_or_may_be_a_password_field() {
    use howlpc::core::contract::{InstructionLoop, Settings, Step};
    use paste_window::{Outlines, PasteWindow};

    let settings = Settings {
        route: Route::BackgroundOnly,
        confirm_live: false,
        timeout: TIMEOUT,
    };
    let run = |window: &mut PasteWindow, operator: &mut Outlines, command: &str| {
        InstructionLoop {
            scope: window,
            safety: &FixedPolicy,
            verifier: &mut EventVerifier,
            operator,
            settings,
        }
        .run(Step::command(command, &Grammar))
        .outcome
    };

    for focus in [Some(true), None] {
        for command in ["click Paste", "select Paste as plain text"] {
            let mut window = PasteWindow::new(focus);
            let mut operator = Outlines::default();
            assert_eq!(
                run(&mut window, &mut operator, command),
                StepOutcome::PasswordField,
                "{command} with focus {focus:?}"
            );
            assert_eq!(operator.outlined, 0, "nothing was outlined");
            assert!(window.executed.is_empty(), "nothing ran");
        }
    }

    // The focus moves to a password field while the click is outlined.
    let mut window = PasteWindow::new(Some(false));
    let mut operator = Outlines {
        focus_moves: Some(window.focus.clone()),
        ..Outlines::default()
    };
    assert_eq!(
        run(&mut window, &mut operator, "click Paste"),
        StepOutcome::PasswordField
    );
    assert!(window.executed.is_empty(), "nothing ran");

    // A plain field takes the paste.
    let mut window = PasteWindow::new(Some(false));
    let mut operator = Outlines::default();
    assert_eq!(
        run(&mut window, &mut operator, "click Paste"),
        StepOutcome::Completed(Verification::Verified)
    );
    assert_eq!(window.executed, ["Invoke"]);
}
