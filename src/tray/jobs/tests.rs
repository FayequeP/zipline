use super::*;
use crate::planner::{PointEffect, PressRefused, Spot, Unopened};
use howlpc::{
    actions::{contract::Operation, open::Opening},
    planner::{
        SystemClock,
        fakes::{ScriptedModel, trace},
    },
    uia::contract::{ChangeKind, Role, TreeQuality},
};
use std::{
    cell::RefCell,
    sync::mpsc,
    time::{Duration, Instant},
};

const FORM: &[(Role, &str)] = &[
    (Role::Edit, "Name"),
    (Role::Edit, "Email"),
    (Role::Button, "Send message"),
    (Role::Button, "Colour picker"),
];
/// A control with no UI Automation pattern: only the pointer or keyboard reach it.
const NO_PATTERN: &str = "Colour picker";
const TIMEOUT: Duration = Duration::from_millis(50);

/// A window whose controls act through UI Automation and report each change. It fails
/// the test on any pointer, keyboard, focus or clipboard path: the foreground route,
/// the gesture executor, opening an app or pressing keys.
struct Form {
    version: u64,
    pending: Vec<UiEvent>,
    acted: Vec<String>,
    /// A foreground command may use the foreground route; a job never.
    foreground_allowed: bool,
}

impl Form {
    fn new() -> Self {
        Self {
            version: 0,
            pending: Vec::new(),
            acted: Vec::new(),
            foreground_allowed: false,
        }
    }

    fn name(&self, element: ElementRef) -> Option<&'static str> {
        (element.snapshot == self.version)
            .then(|| FORM.get(element.id as usize - 1).map(|(_, name)| *name))
            .flatten()
    }
}

impl UiReader for Form {
    fn snapshot(&mut self) -> Snapshot {
        self.version += 1;
        Snapshot {
            version: self.version,
            quality: TreeQuality::Usable,
            elements: FORM
                .iter()
                .enumerate()
                .map(|(index, (role, name))| Element {
                    reference: ElementRef {
                        snapshot: self.version,
                        id: index as u64 + 1,
                    },
                    role: *role,
                    name: (*name).into(),
                })
                .collect(),
        }
    }

    fn value(&mut self, element: ElementRef) -> Option<String> {
        self.name(element).map(|_| String::new())
    }

    fn focus_is_password(&mut self) -> Option<bool> {
        Some(false)
    }
}

impl UiEvents for Form {
    fn discard_pending(&mut self) {
        self.pending.clear();
    }

    fn next_event(&mut self, _timeout: Duration) -> Option<UiEvent> {
        self.pending.pop()
    }
}

impl Scope for Form {
    fn execute(&mut self, action: &UiAction, route: Route) -> Result<Receipt, ActionError> {
        assert!(
            self.foreground_allowed || route == Route::BackgroundOnly,
            "a job asked for the pointer, keyboard, focus or clipboard route"
        );
        let name = self.name(action.target).ok_or(ActionError::StaleTarget)?;
        if name == NO_PATTERN && route == Route::BackgroundOnly {
            return Err(ActionError::NeedsForeground);
        }
        let (verb, kind) = match &action.operation {
            Operation::Invoke => ("click", ChangeKind::Invoked),
            Operation::SetValue(_) => ("set", ChangeKind::ValueChanged),
            _ => ("change", ChangeKind::StateChanged),
        };
        self.acted.push(format!("{verb} {name}"));
        let expected = UiEvent {
            source: action.target,
            kind,
        };
        self.pending.push(expected);
        Ok(Receipt { expected })
    }

    fn title(&mut self) -> Option<String> {
        Some("Contact us - Example Shop".into())
    }

    fn gestures(&mut self) -> Option<&mut dyn GestureExecutor> {
        panic!("a job asked for the gesture executor")
    }
}

impl Desk for Form {
    fn scope(&mut self) -> &mut dyn Scope {
        self
    }

    fn opening(&mut self, _app: &str) -> Result<Opening, String> {
        assert!(self.foreground_allowed, "a job looked up an app to open");
        Err("no app opens here".into())
    }

    fn open(
        &mut self,
        _app: &str,
        _opening: &Opening,
    ) -> Result<(bool, Option<WindowView>), Unopened> {
        panic!("a job opened an app")
    }

    fn switch(&mut self, _window: &str) -> Result<(bool, String), String> {
        panic!("a job switched windows")
    }

    fn press(&mut self, _chord: &Chord) -> Result<bool, PressRefused> {
        assert!(self.foreground_allowed, "a job pressed keys");
        Ok(true)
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
        panic!("a job moved the pointer")
    }

    fn copy_picture(&mut self, _picture: &Frame) -> Result<(), String> {
        panic!("a job wrote the clipboard")
    }

    fn protected(&self, _program: &str) -> bool {
        false
    }

    fn windows(&mut self) -> Vec<String> {
        vec!["Contact us - Example Shop".into()]
    }

    fn window_in_front(&self) -> bool {
        true
    }

    fn scope_window(&mut self) -> Option<(WindowView, usize)> {
        None
    }

    fn identity(&mut self, element: ElementRef) -> Option<Vec<i32>> {
        self.name(element).map(|_| vec![element.id as i32])
    }

    fn is_password(&mut self, element: ElementRef) -> Option<bool> {
        self.name(element).map(|_| false)
    }

    /// The user works in another window, so the focus in the job's window cannot be
    /// read, which the password guard treats as maybe a password field.
    fn focused_is_password(&mut self) -> Option<bool> {
        None
    }
}

fn model(lines: &[&str]) -> ScriptedModel {
    ScriptedModel::new(&trace()).lines(lines)
}

/// What one job run left behind.
struct Run {
    end: JobEnd,
    acted: Vec<String>,
    questions: Vec<String>,
    log: Vec<String>,
}

fn run(goal: &str, lines: &[&str], answer: Answer) -> Run {
    run_replies(goal, &[lines], answer)
}

/// [`run`] with the model's replies in turns, as when it looks at the window between
/// acting and saying it is done.
fn run_replies(goal: &str, replies: &[&[&str]], answer: Answer) -> Run {
    let model = &mut replies
        .iter()
        .fold(ScriptedModel::new(&trace()), |model, lines| {
            model.lines(lines)
        });
    let mut form = Form::new();
    let mut questions = Vec::new();
    let logged = RefCell::new(Vec::new());
    let end = run_job(
        1,
        goal,
        model,
        &mut form,
        JobPeople {
            ask: &mut |question, _reason| {
                questions.push(question.to_owned());
                Some(answer)
            },
            log: &|entry| logged.borrow_mut().push(entry.line()),
            stopped: &|| false,
            model_on: &|| true,
        },
        &SystemClock::default(),
        TIMEOUT,
    );
    Run {
        end,
        acted: form.acted,
        questions,
        log: logged.into_inner(),
    }
}

#[test]
fn background_goal_finds_the_goal_in_every_wording_and_nothing_else() {
    let cases: &[(&str, Option<&str>)] = &[
        (
            "in the background, fill in the form",
            Some("fill in the form"),
        ),
        (
            "In the background: fill in the form",
            Some("fill in the form"),
        ),
        (
            "IN THE BACKGROUND fill in the form",
            Some("fill in the form"),
        ),
        ("in background - fill in the form", Some("fill in the form")),
        (
            "in the background — fill in the form.",
            Some("fill in the form."),
        ),
        (
            "run in the background, fill in the form",
            Some("fill in the form"),
        ),
        (
            "Run in background: fill in the form",
            Some("fill in the form"),
        ),
        (
            "  in the background,  fill in the form  ",
            Some("fill in the form"),
        ),
        (
            "fill in the form, in the background",
            Some("fill in the form"),
        ),
        (
            "fill in the form, in the background.",
            Some("fill in the form"),
        ),
        (
            "fill in the form - in the background!",
            Some("fill in the form"),
        ),
        ("fill in the form — in background", Some("fill in the form")),
        (
            "fill in the form–in the background",
            Some("fill in the form"),
        ),
        (
            "fill in the form (in the background)",
            Some("fill in the form"),
        ),
        (
            "fill in the form, run in the background",
            Some("fill in the form"),
        ),
        // Not a background job.
        ("fill in the form", None),
        ("set the background colour to blue", None),
        ("click the image in the background", None),
        ("fill in the e-mail in the background", None),
        ("in the backgrounds folder open notes", None),
        ("in the background", None),
        ("in the background, ", None),
        (", in the background", None),
        ("in the background, ...", None),
        ("", None),
    ];
    for (text, goal) in cases {
        assert_eq!(background_goal(text), *goal, "{text:?}");
    }
}

#[test]
fn a_job_acts_only_through_ui_automation_and_logs_each_step_labelled_without_typed_text() {
    let run = run(
        "fill in the form with Asha Rao",
        &[
            r#"{"step":1,"goal":"Name is Asha Rao"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha Rao"}"#,
            r#"{"done":"Filled in."}"#,
        ],
        Answer::Approved,
    );
    assert_eq!(run.acted, ["set Name"]);
    assert_eq!(run.end.kind, EndKind::Finished);
    assert_eq!(run.end.message, "Done: Filled in.");
    assert!(run.log.len() >= 3, "{:#?}", run.log);
    for line in &run.log {
        assert!(line.contains("instruction: Howl Jr job 1"), "{line}");
        assert!(!line.contains("Asha"), "typed text in the log: {line}");
    }
    assert!(run.log[0].contains("result: started |"), "{}", run.log[0]);
    assert!(
        run.log.iter().any(|line| line
            .contains("instruction: Howl Jr job 1: Type \"[typed text hidden]\" into")
            && line.contains("action: type 8 characters (text not logged) | result: done")),
        "{:#?}",
        run.log
    );
    assert!(
        run.log.last().unwrap().contains("result: finished |"),
        "{:#?}",
        run.log
    );
}

#[test]
fn every_step_that_needs_the_screen_pauses_the_job_and_names_the_step() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "a control with no UI Automation pattern",
            r#"{"act":1,"step":1,"do":"click","control":4}"#,
            "click \"Colour picker\"",
        ),
        (
            "a key press",
            r#"{"act":1,"step":1,"do":"press","keys":"ctrl+s"}"#,
            "ctrl+s",
        ),
        (
            "a paste, which the password guard would refuse",
            r#"{"act":1,"step":1,"do":"press","keys":"ctrl+v"}"#,
            "ctrl+v",
        ),
        (
            "a typing key, which the password guard would refuse and the log masks",
            r#"{"act":1,"step":1,"do":"press","keys":"a"}"#,
            "press [typed text hidden]",
        ),
        (
            "Enter",
            r#"{"act":1,"step":1,"do":"press","keys":"enter"}"#,
            "enter",
        ),
        (
            "opening an app",
            r#"{"act":1,"step":1,"do":"open","app":"Notepad"}"#,
            "Notepad",
        ),
        (
            "switching to another window, which the log does not name before it is in front",
            r#"{"act":1,"step":1,"do":"switch","window":"Untitled - Notepad"}"#,
            "switch to a window",
        ),
    ];
    for (case, act, step) in cases {
        let run = run(
            "save the form",
            &[
                r#"{"step":1,"goal":"The form is saved"}"#,
                act,
                r#"{"act":2,"step":1,"do":"type","control":1,"text":"Asha"}"#,
                r#"{"done":"Saved."}"#,
            ],
            Answer::Approved,
        );
        assert_eq!(
            run.end.kind,
            EndKind::NeedsScreen,
            "{case}: {}",
            run.end.message
        );
        assert!(run.acted.is_empty(), "{case}: nothing after the pause ran");
        assert!(
            !run.end.message.contains("password"),
            "{case}: a pause, not a password refusal: {}",
            run.end.message
        );
        assert!(
            run.end.message.starts_with("Needs your screen:"),
            "{case}: {}",
            run.end.message
        );
        assert!(
            run.end
                .message
                .to_lowercase()
                .contains(&step.to_lowercase()),
            "{case}: the notice names the step: {}",
            run.end.message
        );
        let last = run.log.last().unwrap();
        assert!(
            last.contains("result: paused, needs your screen |"),
            "{case}: {last}"
        );
        assert!(
            run.log
                .iter()
                .any(|line| line.contains("Needs your screen to")),
            "{case}: {:#?}",
            run.log
        );
    }
}

#[test]
fn a_risky_step_asks_with_the_jobs_goal_and_a_no_stops_it() {
    let lines: &[&str] = &[
        r#"{"step":1,"goal":"The message is sent"}"#,
        r#"{"act":1,"step":1,"do":"click","control":3}"#,
        r#"{"done":"Sent."}"#,
    ];
    let declined = run("send the contact form", lines, Answer::Declined);
    assert_eq!(declined.questions.len(), 1);
    let question = &declined.questions[0];
    assert!(
        question.starts_with("Howl Jr job \"send the contact form\" asks:"),
        "{question}"
    );
    assert!(question.contains("Send message"), "{question}");
    assert!(declined.acted.is_empty());
    assert_eq!(declined.end.kind, EndKind::Stopped);
    assert!(
        declined
            .end
            .message
            .starts_with("Stopped: you declined to click \"Send message\""),
        "{}",
        declined.end.message
    );
    assert!(
        declined
            .log
            .iter()
            .any(|line| line.contains("Howl Jr job 1: ") && line.contains("declined")),
        "{:#?}",
        declined.log
    );

    let approved = run_replies(
        "send the contact form",
        &[&lines[..2], &lines[2..]],
        Answer::Approved,
    );
    assert_eq!(approved.acted, ["click Send message"]);
    assert_eq!(
        approved.end.kind,
        EndKind::Finished,
        "{} {:#?}",
        approved.end.message,
        approved.log
    );
}

#[test]
fn a_model_question_ends_the_job_with_the_question_and_how_to_answer() {
    let run = run(
        "fill in the form",
        &[r#"{"ask":"Which name should I use?"}"#],
        Answer::Approved,
    );
    assert_eq!(run.end.kind, EndKind::DidNotFinish);
    assert!(
        run.end.message.starts_with("Which name should I use?"),
        "{}",
        run.end.message
    );
    assert!(
        !run.end.message.contains("Type your answer"),
        "{}",
        run.end.message
    );
}

fn finished(message: &str) -> JobEnd {
    JobEnd {
        kind: EndKind::Finished,
        message: message.into(),
    }
}

/// Start a job that waits until the returned sender releases it; its end arrives on
/// the returned receiver.
fn held_job(jobs: &Jobs, goal: &str) -> (u64, mpsc::Sender<()>, mpsc::Receiver<(u64, JobEnd)>) {
    let (release, held) = mpsc::channel::<()>();
    let (report, ended) = mpsc::channel();
    let number = jobs
        .start(
            goal,
            move |_| {
                let _ = held.recv();
                finished("Done: held job.")
            },
            |_| {},
            move |number, end| {
                let _ = report.send((number, end));
            },
        )
        .expect("the first job starts");
    (number, release, ended)
}

const WAIT: Duration = Duration::from_secs(10);

#[test]
fn a_foreground_command_runs_to_the_end_while_a_job_is_held_open() {
    let jobs = Jobs::default();
    let (number, release, ended) = held_job(&jobs, "tidy the inbox");
    assert!(jobs.busy());

    let started = Instant::now();
    let mut form = Form {
        foreground_allowed: true,
        ..Form::new()
    };
    let foreground = planner::run(
        &mut planner::task("type Asha"),
        &mut model(&[
            r#"{"step":1,"goal":"Name is Asha"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            r#"{"done":"Typed."}"#,
        ]),
        &mut form,
        People {
            presenter: &mut shell::NoPresenter,
            ask: &mut |_| Some(Answer::Approved),
            log: &|_| {},
            stopped: &|| false,
            model_on: &|| true,
        },
        &mut crate::correction::CorrectionLine::default(),
        &crate::correction::CorrectionLine::default(),
        &SystemClock::default(),
        TIMEOUT,
    );
    assert_eq!(form.acted, ["set Name"]);
    assert!(matches!(
        foreground.result.outcome,
        StepOutcome::Completed(_)
    ));
    assert!(started.elapsed() < WAIT);
    assert!(jobs.busy(), "the job is still held open");
    assert!(ended.try_recv().is_err());

    release.send(()).unwrap();
    let (ended_number, end) = ended.recv_timeout(WAIT).unwrap();
    assert_eq!(ended_number, number);
    assert_eq!(end.kind, EndKind::Finished);
    assert!(!jobs.busy());
}

#[test]
fn a_second_job_is_refused_and_the_running_job_carries_on() {
    let jobs = Jobs::default();
    let (number, release, ended) = held_job(&jobs, "tidy the inbox");
    let ran = Arc::new(AtomicBool::new(false));
    let second_ran = ran.clone();
    let refused = jobs
        .start(
            "file the receipts",
            move |_| {
                second_ran.store(true, Ordering::Relaxed);
                finished("Done.")
            },
            |_| {},
            |_, _| {},
        )
        .unwrap_err();
    assert!(refused.contains("\"tidy the inbox\""), "{refused}");
    assert!(
        refused.contains("One background job runs at a time"),
        "{refused}"
    );
    assert!(jobs.busy());

    release.send(()).unwrap();
    let (ended_number, end) = ended.recv_timeout(WAIT).unwrap();
    assert_eq!((ended_number, end.kind), (number, EndKind::Finished));
    assert!(!ran.load(Ordering::Relaxed), "the refused job never ran");

    let (next, release, ended) = held_job(&jobs, "file the receipts");
    assert_eq!(next, number + 1);
    release.send(()).unwrap();
    ended.recv_timeout(WAIT).unwrap();
}

#[test]
fn a_paused_job_keeps_its_place_until_the_user_stops_it() {
    let jobs = Jobs::default();
    let (report, ended) = mpsc::channel();
    let number = jobs
        .start(
            "save the form",
            |_| JobEnd {
                kind: EndKind::NeedsScreen,
                message: "Needs your screen: Howl did not press ctrl+s.".into(),
            },
            |_| {},
            move |number, end| {
                let _ = report.send((number, end));
            },
        )
        .unwrap();
    let (_, end) = ended.recv_timeout(WAIT).unwrap();
    assert_eq!(end.kind, EndKind::NeedsScreen);
    assert!(jobs.busy(), "a paused job holds its place");
    let refused = jobs
        .start("tidy", |_| finished("Done."), |_| {}, |_, _| {})
        .unwrap_err();
    assert!(
        refused.contains("is paused because it needs your screen"),
        "{refused}"
    );

    let lines = RefCell::new(Vec::new());
    let log = |entry: Entry| lines.borrow_mut().push(entry.line());
    assert_eq!(jobs.release_stopped(&log), None, "not stopped yet");
    jobs.stop_all();
    let (released, end) = jobs.release_stopped(&log).unwrap();
    assert_eq!(released, number);
    assert_eq!(end.kind, EndKind::StoppedByYou);
    assert_eq!(
        end.notice(number).0,
        format!("Howl Jr job {number} stopped by you")
    );
    assert!(!jobs.busy());
    assert_eq!(jobs.release_stopped(&log), None);
    let lines = lines.into_inner();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(&format!("instruction: Howl Jr job {number} |"))
            && lines[0].contains("stopped by you"),
        "{lines:?}"
    );
}

#[test]
fn a_job_stopped_as_it_pauses_reports_a_stop_not_a_pause() {
    let jobs = Jobs::default();
    let (report, ended) = mpsc::channel();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let logged = lines.clone();
    let number = jobs
        .start(
            "save the form",
            |context| {
                // Stop lands while the step that needs the screen is being refused.
                context.stop().store(true, Ordering::SeqCst);
                JobEnd {
                    kind: EndKind::NeedsScreen,
                    message: "Needs your screen: Howl did not press ctrl+s.".into(),
                }
            },
            move |entry: Entry| logged.lock().unwrap().push(entry.line()),
            move |number, end| {
                let _ = report.send((number, end));
            },
        )
        .unwrap();
    let (_, end) = ended.recv_timeout(WAIT).unwrap();
    assert_eq!(end.kind, EndKind::StoppedByYou);
    assert_eq!(
        end.notice(number).0,
        format!("Howl Jr job {number} stopped by you")
    );
    assert!(
        !end.message.contains("Needs your screen"),
        "{}",
        end.message
    );
    assert!(!jobs.busy(), "a stopped job holds no place");
    assert_eq!(jobs.release_stopped(&|_| {}), None, "it was reported once");
    let lines = lines.lock().unwrap();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(&format!("instruction: Howl Jr job {number} |"))
            && lines[0].contains("stopped by you"),
        "{lines:?}"
    );
}

#[test]
fn stop_ends_a_running_job_which_reports_its_own_end() {
    let controls =
        crate::safety_controls::TaskControls::new(crate::activity_log::ActivityLog::new(None));
    let jobs = controls.jobs.clone();
    let (report, ended) = mpsc::channel();
    let (running, is_running) = mpsc::channel();
    jobs.start(
        "tidy the inbox",
        move |context| {
            let _ = running.send(());
            while !context.stopped() {
                thread::sleep(Duration::from_millis(5));
            }
            JobEnd {
                kind: EndKind::StoppedByYou,
                message: "Stopped. 0 steps done.".into(),
            }
        },
        |_| {},
        move |number, end| {
            let _ = report.send((number, end));
        },
    )
    .unwrap();
    is_running.recv_timeout(WAIT).unwrap();
    // The existing Stop: the Stop bar, Esc twice or the tray menu.
    controls.request_stop();
    assert_eq!(
        jobs.release_stopped(&|_| {}),
        None,
        "a running job reports its own end"
    );
    let (_, end) = ended.recv_timeout(WAIT).unwrap();
    assert_eq!(end.kind, EndKind::StoppedByYou);
    assert!(!jobs.busy());
}

#[test]
fn a_job_stopped_during_its_run_ends_as_stopped_by_you() {
    let mut form = Form::new();
    let logged = RefCell::new(Vec::new());
    let end = run_job(
        1,
        "fill in the form",
        &mut model(&[
            r#"{"step":1,"goal":"Name is Asha"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
        ]),
        &mut form,
        JobPeople {
            ask: &mut |_, _| Some(Answer::Approved),
            log: &|entry| logged.borrow_mut().push(entry.line()),
            stopped: &|| true,
            model_on: &|| true,
        },
        &SystemClock::default(),
        TIMEOUT,
    );
    assert_eq!(end.kind, EndKind::StoppedByYou);
    assert!(form.acted.is_empty());
    let log = logged.into_inner();
    assert!(
        log.last().unwrap().contains("result: stopped by you |"),
        "{log:#?}"
    );
}

#[test]
fn a_pause_after_typing_never_echoes_the_typed_text() {
    // The job types a word that is also in the next control's name; the pause on that
    // control must name it in the log's masked words, as the log itself does.
    let run = run(
        "pick a colour",
        &[
            r#"{"step":1,"goal":"A colour is picked"}"#,
            r#"{"act":1,"step":1,"do":"type","control":1,"text":"Colour"}"#,
            r#"{"act":2,"step":1,"do":"click","control":4}"#,
            r#"{"done":"Picked."}"#,
        ],
        Answer::Approved,
    );
    assert_eq!(run.end.kind, EndKind::NeedsScreen, "{}", run.end.message);
    assert!(
        !run.end.message.contains("Colour"),
        "the notice echoed typed text: {}",
        run.end.message
    );
    for line in &run.log {
        assert!(
            !line.contains("Colour"),
            "the log echoed typed text: {line}"
        );
    }
}
