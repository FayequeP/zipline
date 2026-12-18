use super::*;
use crate::planner::{PointEffect, PressRefused, Spot, Unopened};
use howlpc::planner::{Prompt, boundary::ModelError, fakes::FakeClock};
use howlpc::{
    actions::{contract::Operation, open::Opening},
    planner::{
        SystemClock,
        fakes::{ScriptedModel, trace},
    },
    uia::contract::{ChangeKind, Role, TreeQuality},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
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
    /// Set when an action runs, as a Stop pressed while the step's result is still being
    /// checked.
    stop_on_act: Option<Rc<Cell<bool>>>,
}

impl Form {
    fn new() -> Self {
        Self {
            version: 0,
            pending: Vec::new(),
            acted: Vec::new(),
            foreground_allowed: false,
            stop_on_act: None,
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
        if let Some(stop) = &self.stop_on_act {
            stop.set(true);
        }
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
            limits: JobLimits::default(),
            progress: &Progress::default(),
            changed: &|| {},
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
            limits: JobLimits::default(),
            progress: &Progress::default(),
            changed: &|| {},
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

/// The model's replies, in turns, as a ScriptedModel serves them.
fn turns(replies: &[&[&str]]) -> ScriptedModel {
    replies
        .iter()
        .fold(ScriptedModel::new(&trace()), |model, lines| {
            model.lines(lines)
        })
}

/// A model whose reply arrives just after the user pressed Stop.
struct StoppedWhileReplying {
    inner: ScriptedModel,
    stop: Rc<Cell<bool>>,
}

impl Model for StoppedWhileReplying {
    fn reply<'a>(
        &'a mut self,
        prompt: &Prompt,
    ) -> Box<dyn Iterator<Item = Result<String, ModelError>> + 'a> {
        let reply = self.inner.reply(prompt);
        self.stop.set(true);
        reply
    }
}

/// What a job run with a fake clock and a stop the test controls left behind.
struct Limited {
    end: JobEnd,
    acted: Vec<String>,
    questions: usize,
    log: Vec<String>,
    steps: u32,
}

/// Run a job toward `goal` within `limits`. Each step done moves the clock on by
/// `step_time`.
fn run_limited(goal: &str, replies: &[&[&str]], limits: JobLimits, step_time: Duration) -> Limited {
    let mut form = Form::new();
    let clock = FakeClock::default();
    let progress = Progress::default();
    let counted = Cell::new(0);
    let mut questions = 0;
    let logged = RefCell::new(Vec::new());
    let end = run_job(
        1,
        goal,
        &mut turns(replies),
        &mut form,
        JobPeople {
            ask: &mut |_, _| {
                questions += 1;
                Some(Answer::Approved)
            },
            log: &|entry| logged.borrow_mut().push(entry.line()),
            stopped: &|| false,
            model_on: &|| true,
            limits,
            progress: &progress,
            changed: &|| {
                if progress.steps() > counted.get() {
                    counted.set(progress.steps());
                    clock.advance(step_time);
                }
            },
        },
        &clock,
        TIMEOUT,
    );
    Limited {
        end,
        acted: form.acted,
        questions,
        log: logged.into_inner(),
        steps: progress.steps(),
    }
}

const NAME_THEN_EMAIL: &[&[&str]] = &[
    &[
        r#"{"step":1,"goal":"Name and Email are filled in"}"#,
        r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
    ],
    &[
        r#"{"step":2,"goal":"Email is filled in"}"#,
        r#"{"act":2,"step":2,"do":"type","control":2,"text":"asha@example.test"}"#,
    ],
    &[r#"{"done":"Filled in."}"#],
];

#[test]
fn a_job_that_reaches_its_step_or_time_limit_ends_as_stopped_limit_reached() {
    let minute = Duration::from_secs(60);
    // (case, limits, time each step takes, how it ends, what ran, what it says)
    type Case<'a> = (
        &'a str,
        JobLimits,
        Duration,
        EndKind,
        &'a [&'a str],
        &'a str,
    );
    let cases: &[Case] = &[
        (
            "the step limit",
            JobLimits {
                steps: 1,
                minutes: 10,
            },
            minute,
            EndKind::LimitReached,
            &["set Name"],
            "Stopped: limit reached. The job reached its limit of 1 step after 1 step",
        ),
        (
            "the time limit, on a fake clock",
            JobLimits {
                steps: 30,
                minutes: 10,
            },
            10 * minute,
            EndKind::LimitReached,
            &["set Name"],
            "Stopped: limit reached. The job reached its limit of 10 minutes after 1 step",
        ),
        (
            "a zero step limit, which still allows one step",
            JobLimits {
                steps: 0,
                minutes: 10,
            },
            minute,
            EndKind::LimitReached,
            &["set Name"],
            "limit of 1 step after 1 step",
        ),
        (
            "a job that finishes on its last allowed step",
            JobLimits {
                steps: 2,
                minutes: 10,
            },
            minute,
            EndKind::Finished,
            &["set Name", "set Email"],
            "Done: Filled in.",
        ),
        (
            "a job just inside its time",
            JobLimits {
                steps: 30,
                minutes: 10,
            },
            4 * minute,
            EndKind::Finished,
            &["set Name", "set Email"],
            "Done: Filled in.",
        ),
    ];
    for (case, limits, step_time, kind, acted, message) in cases {
        let run = run_limited("fill in the form", NAME_THEN_EMAIL, *limits, *step_time);
        assert_eq!(run.end.kind, *kind, "{case}: {}", run.end.message);
        assert_eq!(run.acted, *acted, "{case}");
        assert_eq!(run.steps, acted.len() as u32, "{case}");
        assert!(
            run.end.message.contains(message),
            "{case}: {}",
            run.end.message
        );
        assert_eq!(
            run.end.notice(1).0,
            format!("Howl Jr job 1 {}", kind.words()),
            "{case}"
        );
        assert!(
            run.log
                .last()
                .unwrap()
                .contains(&format!("result: {} |", kind.words())),
            "{case}: {:#?}",
            run.log
        );
        for line in &run.log {
            assert!(
                !line.contains("Asha") && !line.contains("asha@"),
                "{case}: {line}"
            );
        }
    }
}

#[test]
fn a_job_takes_more_plan_steps_than_a_foreground_task_up_to_its_own_step_limit() {
    // A foreground task's plan ends after 16 steps; a job's own limit decides instead.
    // (step limit, steps the model plans, how it ends, steps taken)
    let cases = [
        (20, 25, EndKind::LimitReached, 20),
        (30, 20, EndKind::Finished, 20),
        (200, 17, EndKind::Finished, 17),
    ];
    for (limit, planned, kind, taken) in cases {
        let mut replies: Vec<Vec<String>> = (1..=planned)
            .map(|n| {
                vec![
                    format!(r#"{{"step":{n},"goal":"Name reads Asha {n}"}}"#),
                    format!(
                        r#"{{"act":{n},"step":{n},"do":"type","control":1,"text":"Asha {n}"}}"#
                    ),
                ]
            })
            .collect();
        replies.push(vec![r#"{"done":"Filled in."}"#.to_owned()]);
        let lines: Vec<Vec<&str>> = replies
            .iter()
            .map(|reply| reply.iter().map(String::as_str).collect())
            .collect();
        let replies: Vec<&[&str]> = lines.iter().map(Vec::as_slice).collect();
        let limits = JobLimits {
            steps: limit,
            minutes: 10,
        };
        let run = run_limited("fill in the name", &replies, limits, Duration::ZERO);
        assert_eq!(run.end.kind, kind, "limit {limit}: {}", run.end.message);
        assert_eq!(run.steps, taken, "limit {limit}");
        assert_eq!(run.acted.len(), taken as usize, "limit {limit}");
    }
}

#[test]
fn a_job_at_its_step_limit_asks_no_further_question() {
    let run = run_limited(
        "fill in and send the form",
        &[
            &[
                r#"{"step":1,"goal":"The form is sent"}"#,
                r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
            ],
            &[
                r#"{"step":2,"goal":"The form is sent"}"#,
                r#"{"act":2,"step":2,"do":"click","control":3}"#,
            ],
            &[r#"{"done":"Sent."}"#],
        ],
        JobLimits {
            steps: 1,
            minutes: 10,
        },
        Duration::ZERO,
    );
    assert_eq!(
        run.end.kind,
        EndKind::LimitReached,
        "{} {:?} {} {:#?}",
        run.end.message,
        run.acted,
        run.steps,
        run.log
    );
    assert_eq!(run.acted, ["set Name"]);
    assert_eq!(
        run.questions, 1,
        "only the typing was asked about, never the send"
    );
}

#[test]
fn nothing_that_arrives_after_stop_runs_an_action_or_opens_a_question() {
    const SEND: &[&str] = &[
        r#"{"step":1,"goal":"The message is sent"}"#,
        r#"{"act":1,"step":1,"do":"click","control":3}"#,
    ];
    // (case, Stop pressed while the model replies, while a step's result is checked,
    // while the question is open; the replies; what ran; questions opened)
    type Case<'a> = (
        &'a str,
        bool,
        bool,
        bool,
        &'a [&'a [&'a str]],
        &'a [&'a str],
        usize,
    );
    let cases: &[Case] = &[
        (
            "a model reply that arrives after Stop",
            true,
            false,
            false,
            &[SEND, &[r#"{"done":"Sent."}"#]],
            &[],
            0,
        ),
        (
            "a verification result that arrives after Stop",
            false,
            true,
            false,
            &[
                &[
                    r#"{"step":1,"goal":"The form is filled in and sent"}"#,
                    r#"{"act":1,"step":1,"do":"type","control":1,"text":"Asha"}"#,
                ],
                &[
                    r#"{"step":2,"goal":"The form is sent"}"#,
                    r#"{"act":2,"step":2,"do":"click","control":3}"#,
                ],
                &[r#"{"done":"Sent."}"#],
            ],
            &["set Name"],
            // The typing's own question, before the Stop.
            1,
        ),
        (
            "an approval that arrives after Stop",
            false,
            false,
            true,
            &[SEND, &[r#"{"done":"Sent."}"#]],
            &[],
            1,
        ),
    ];
    for (case, while_replying, while_checking, while_asking, replies, acted, asked) in cases {
        let stop = Rc::new(Cell::new(false));
        let mut form = Form::new();
        if *while_checking {
            form.stop_on_act = Some(stop.clone());
        }
        let scripted = turns(replies);
        let mut wrapped;
        let mut plain;
        let model: &mut dyn Model = if *while_replying {
            wrapped = StoppedWhileReplying {
                inner: scripted,
                stop: stop.clone(),
            };
            &mut wrapped
        } else {
            plain = scripted;
            &mut plain
        };
        let mut questions = 0;
        let changes = Cell::new(0);
        let logged = RefCell::new(Vec::new());
        let end = run_job(
            1,
            "send the contact form",
            model,
            &mut form,
            JobPeople {
                ask: &mut |_, _| {
                    questions += 1;
                    if *while_asking {
                        stop.set(true);
                    }
                    Some(Answer::Approved)
                },
                log: &|entry| logged.borrow_mut().push(entry.line()),
                stopped: &|| stop.get(),
                model_on: &|| true,
                limits: JobLimits::default(),
                progress: &Progress::default(),
                changed: &|| changes.set(changes.get() + 1),
            },
            &FakeClock::default(),
            TIMEOUT,
        );
        assert_eq!(end.kind, EndKind::StoppedByYou, "{case}: {}", end.message);
        assert_eq!(form.acted, *acted, "{case}");
        assert_eq!(questions, *asked, "{case}");
        let log = logged.into_inner();
        assert!(
            log.last().unwrap().contains("result: stopped by you |"),
            "{case}: {log:#?}"
        );
    }
}

#[test]
fn the_job_list_shows_each_jobs_goal_state_steps_and_time_and_updates() {
    const GOAL: &str = "file the R&D receipts from this month's travel to Pune";
    let jobs = Jobs::default();
    let start = Instant::now();
    assert!(jobs.list(start).is_empty());
    let (asking, is_asking) = mpsc::channel();
    let (answer, answered) = mpsc::channel::<()>();
    let (report, ended) = mpsc::channel();
    let number = jobs
        .start(
            GOAL,
            move |context| {
                context.progress().step();
                context.progress().step();
                context.progress().set_asking(true);
                let _ = asking.send(());
                let _ = answered.recv();
                context.progress().set_asking(false);
                finished("Done: filed.")
            },
            |_| {},
            move |number, end| {
                let _ = report.send((number, end));
            },
        )
        .unwrap();
    is_asking.recv_timeout(WAIT).unwrap();
    let rows = jobs.list(start + Duration::from_secs(150));
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.number, number);
    assert_eq!(row.state, JobState::Asking);
    assert!(
        row.goal.len() < GOAL.len(),
        "the goal is shortened for the menu"
    );
    assert_eq!(row.steps, 2);
    assert!(row.elapsed >= Duration::from_secs(149), "{:?}", row.elapsed);
    assert_eq!(
        row.text(),
        format!(
            "Howl Jr job {number}: \"{}\" - waiting for your answer, 2 steps, 2 min",
            shell::brief(GOAL, 40)
        )
    );
    assert!(row.menu_text().contains("R&&D"), "{}", row.menu_text());

    jobs.stop_all();
    assert_eq!(jobs.list(Instant::now())[0].state, JobState::Stopping);
    answer.send(()).unwrap();
    ended.recv_timeout(WAIT).unwrap();
    assert!(jobs.list(Instant::now()).is_empty());
}

#[test]
fn job_rows_name_each_state_and_count_steps_and_time_in_plain_words() {
    let row = |state, steps, seconds| {
        JobRow {
            number: 3,
            goal: "tidy the inbox".into(),
            state,
            steps,
            elapsed: Duration::from_secs(seconds),
        }
        .text()
    };
    let cases: &[(JobState, u32, u64, &str)] = &[
        (JobState::Running, 0, 0, "running, 0 steps, 0 s"),
        (JobState::Running, 1, 59, "running, 1 step, 59 s"),
        (
            JobState::Asking,
            2,
            60,
            "waiting for your answer, 2 steps, 1 min",
        ),
        (
            JobState::NeedsScreen,
            5,
            3599,
            "paused, needs your screen, 5 steps, 59 min",
        ),
        (JobState::Stopping, 5, 7200, "stopping, 5 steps, 120 min"),
    ];
    for (state, steps, seconds, words) in cases {
        assert_eq!(
            row(*state, *steps, *seconds),
            format!("Howl Jr job 3: \"tidy the inbox\" - {words}")
        );
    }
    // The tray's tip keeps to the job, its state and steps: no goal, no time that
    // would be out of date between steps.
    let tip = JobRow {
        number: 3,
        goal: "tidy the inbox".into(),
        state: JobState::Asking,
        steps: 1,
        elapsed: Duration::from_secs(90),
    }
    .tip_text();
    assert_eq!(tip, "Howl Jr job 3: waiting for your answer, 1 step");
}

#[test]
fn stopping_one_job_leaves_the_foreground_command_and_a_newer_job_alone() {
    let controls =
        crate::safety_controls::TaskControls::new(crate::activity_log::ActivityLog::new(None));
    let foreground = controls.stop_check(7);
    let jobs = controls.jobs.clone();
    let (report, ended) = mpsc::channel();
    let runs = Arc::new(AtomicU32::new(0));
    let (running, is_running) = mpsc::channel();
    let body_runs = runs.clone();
    let number = jobs
        .start(
            "tidy the inbox",
            move |context| {
                body_runs.fetch_add(1, Ordering::SeqCst);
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
    assert!(!jobs.stop(number + 1), "no such job: nothing is stopped");
    assert!(jobs.stop(number));
    let (ended_number, end) = ended.recv_timeout(WAIT).unwrap();
    assert_eq!((ended_number, end.kind), (number, EndKind::StoppedByYou));
    assert!(!foreground.stopped(), "the foreground command carries on");
    assert!(!controls.is_stopped(7));

    // A stop that arrives after the job ended, from a menu opened before, never touches
    // a newer job, and the stopped job never runs again.
    let (newer, release, newer_ended) = held_job(&jobs, "file the receipts");
    assert!(!jobs.stop(number));
    assert_eq!(jobs.list(Instant::now())[0].state, JobState::Running);
    release.send(()).unwrap();
    assert_eq!(newer_ended.recv_timeout(WAIT).unwrap().0, newer);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[test]
fn a_job_paused_for_the_screen_stops_alone_and_logs_how_it_ended() {
    let jobs = Jobs::default();
    let (report, ended) = mpsc::channel();
    let number = jobs
        .start(
            "save the form",
            |_| JobEnd {
                kind: EndKind::NeedsScreen,
                message: "Needs your screen.".into(),
            },
            |_| {},
            move |number, end| {
                let _ = report.send((number, end));
            },
        )
        .unwrap();
    ended.recv_timeout(WAIT).unwrap();
    assert_eq!(jobs.list(Instant::now())[0].state, JobState::NeedsScreen);
    let logged = RefCell::new(Vec::new());
    assert!(jobs.stop(number));
    let (released, end) = jobs
        .release_stopped(&|entry| logged.borrow_mut().push(entry.line()))
        .unwrap();
    assert_eq!((released, end.kind), (number, EndKind::StoppedByYou));
    assert!(!jobs.busy());
    let log = logged.into_inner();
    assert!(
        log[0].contains(&format!("Howl Jr job {number}"))
            && log[0].contains("result: stopped by you |"),
        "{log:#?}"
    );
}
