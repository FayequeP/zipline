//! Saved tasks in the tray: "remember this as <name>", "what have I saved", "<name>" or
//! "run <name>", "forget <name>", and the tray menu's Saved tasks list. Saved tasks live
//! per user in %LOCALAPPDATA%\HowlPC\skills.txt. Replay runs each step through the
//! shared instruction loop with the one-second outline and the double-Esc stop, and a
//! risky step asks every time; no approval is ever stored.

use crate::{
    activity_log::{ActivityLog, Entry},
    reply_speech,
    shell::{NAME_LIMIT, Presenter, Preview, brief, intent},
    skills_confirm::ask_through,
    voice::{Finished, UpdateKind},
};
use howlpc::{
    actions::{
        NativeDesktop,
        desktop::{DesktopAction, DesktopError, DesktopExecutor, DesktopReport, WindowInfo},
    },
    app::driver::window::WindowScope,
    core::contract::{Planned, Report, Scope, StepOutcome},
    overlay::contract::WolfState,
    safety::{FixedPolicy, secret_field::touches_value, windows::is_password_field},
    skills::{
        FileSkills, TaskStore,
        replay::Confirmation,
        session::{
            self, FieldReading, Journal, REPLAY_TIMEOUT, ReplayDesktop, ReplayEvent, ReplayUi,
            SkillCommand, SkillReply, parse_command, password_evidence,
        },
        task::WindowView,
    },
    verification::contract::Verification,
};
use std::{env, fs, path::PathBuf, time::Instant};
use windows::{
    Win32::{
        Foundation::HWND,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        },
        UI::Accessibility::{
            CUIAutomation8, IUIAutomation, TreeScope_Subtree, UIA_ComboBoxControlTypeId,
            UIA_DocumentControlTypeId, UIA_EditControlTypeId,
        },
        UI::WindowsAndMessaging::{
            AppendMenuW, CreatePopupMenu, HMENU, IDYES, MB_DEFBUTTON2, MB_ICONWARNING,
            MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MF_GRAYED, MF_POPUP, MF_STRING, MessageBoxW,
        },
    },
    core::{PCWSTR, w},
};

/// The first menu id of the Saved tasks submenu: each task takes two ids, Run and Delete.
pub(super) const MENU_FIRST: usize = 0x4000;
const MENU_LIMIT: usize = 200;

fn store_path() -> Option<PathBuf> {
    env::var_os("LOCALAPPDATA").map(|root| PathBuf::from(root).join("HowlPC").join("skills.txt"))
}

fn open_store() -> Result<FileSkills, String> {
    let path = store_path().ok_or("The local settings folder is unavailable.")?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not open saved tasks: {error}."))?;
    }
    FileSkills::open(&path).map_err(|error| format!("Could not open saved tasks: {error}."))
}

/// Names of the saved tasks, sorted, for the tray menu.
pub(super) fn saved_names() -> Vec<String> {
    open_store()
        .map(|store| store.list().iter().map(|task| task.name.clone()).collect())
        .unwrap_or_default()
}

/// Add the Saved tasks submenu: each task with Run and Delete. Returns the names in
/// menu order, to read the chosen id back with [`menu_choice`].
pub(super) unsafe fn append_menu(menu: HMENU) -> windows::core::Result<Vec<String>> {
    unsafe {
        let names: Vec<String> = saved_names().into_iter().take(MENU_LIMIT).collect();
        let saved = CreatePopupMenu()?;
        if names.is_empty() {
            AppendMenuW(saved, MF_STRING | MF_GRAYED, 0, w!("No saved tasks yet"))?;
        }
        for (index, name) in names.iter().enumerate() {
            let item = CreatePopupMenu()?;
            let run = MENU_FIRST + index * 2;
            AppendMenuW(item, MF_STRING, run, w!("Run"))?;
            AppendMenuW(item, MF_STRING, run + 1, w!("Delete..."))?;
            let label = wide(&brief(name, 40).replace('&', "&&"));
            AppendMenuW(saved, MF_POPUP, item.0 as usize, PCWSTR(label.as_ptr()))?;
        }
        AppendMenuW(menu, MF_POPUP, saved.0 as usize, w!("Saved tasks"))?;
        Ok(names)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum MenuChoice {
    Run(String),
    Delete(String),
}

/// The Saved tasks entry a menu id stands for.
pub(super) fn menu_choice(id: usize, names: &[String]) -> Option<MenuChoice> {
    let offset = id.checked_sub(MENU_FIRST)?;
    let name = names.get(offset / 2)?.clone();
    Some(if offset % 2 == 0 {
        MenuChoice::Run(name)
    } else {
        MenuChoice::Delete(name)
    })
}

/// Ask, then delete a saved task. Returns what to tell the person. `say` speaks the
/// question as its box opens.
pub(super) fn delete_asking(
    owner: Option<HWND>,
    name: &str,
    say: &mut dyn FnMut(&'static str),
) -> SkillReply {
    let question = format!("Delete the saved task \"{name}\"? This cannot be undone.");
    let delete = reply_speech::ask_aloud(say, reply_speech::DELETE_TASK_QUESTION, || {
        ask_yes_no(owner, &question, w!("Howl · Delete saved task"))
    });
    if !delete {
        return SkillReply {
            message: format!("Kept \"{name}\"."),
            wolf: WolfState::NotConfirmed,
            done: false,
        };
    }
    match open_store() {
        Ok(mut store) => session::delete(&mut store, name),
        Err(message) => SkillReply {
            message,
            wolf: WolfState::Error,
            done: false,
        },
    }
}

fn ask_yes_no(owner: Option<HWND>, question: &str, title: PCWSTR) -> bool {
    let text = wide(question);
    unsafe {
        MessageBoxW(
            owner,
            PCWSTR(text.as_ptr()),
            title,
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST,
        ) == IDYES
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

pub(super) fn finished(reply: SkillReply) -> Finished {
    Finished {
        outcome: Some(if reply.done {
            StepOutcome::Completed(Verification::Verified)
        } else {
            StepOutcome::Stopped
        }),
        detail: reply.message,
        clarification: None,
        confirmation: None,
        bounds: None,
        target: None,
        voice_unavailable: false,
        wolf: Some(reply.wolf),
        question: false,
        executed_any: false,
    }
}

/// Run `text` as a saved-task command when it is one. Runs on the worker thread.
pub(super) fn handle(
    text: &str,
    journal: &mut Journal,
    presenter: &mut dyn Presenter,
    log: &ActivityLog,
    post: &dyn Fn(UpdateKind),
    stopped: &dyn Fn() -> bool,
) -> Option<Finished> {
    let mut store = match open_store() {
        Ok(store) => store,
        Err(message) => {
            return parse_command(text, |_| false).map(|_| {
                finished(SkillReply {
                    message,
                    wolf: WolfState::Error,
                    done: false,
                })
            });
        }
    };
    let command = parse_command(text, |name| session::is_saved(&store, name))?;
    Some(finished(match command {
        SkillCommand::Save(name) => session::save(&mut store, journal, &name),
        SkillCommand::List => session::list(&store),
        SkillCommand::Delete(name) => match store.task(&name) {
            Some(task) => delete_asking(None, &task.name.clone(), &mut |sentence| {
                post(UpdateKind::Say(sentence))
            }),
            None => SkillReply {
                message: format!("No saved task is called \"{name}\"."),
                wolf: WolfState::Error,
                done: false,
            },
        },
        SkillCommand::Replay(name) => {
            return Some(replay(
                &store, &name, journal, presenter, log, post, stopped,
            ));
        }
    }))
}

/// Replay the saved task chosen in the tray menu. Runs on the worker thread.
pub(super) fn replay_by_name(
    name: &str,
    journal: &mut Journal,
    presenter: &mut dyn Presenter,
    log: &ActivityLog,
    post: &dyn Fn(UpdateKind),
    stopped: &dyn Fn() -> bool,
) -> Finished {
    match open_store() {
        Ok(store) => replay(&store, name, journal, presenter, log, post, stopped),
        Err(message) => finished(SkillReply {
            message,
            wolf: WolfState::Error,
            done: false,
        }),
    }
}

/// Replay one saved task by name. Runs on the worker thread.
fn replay(
    store: &dyn TaskStore,
    name: &str,
    journal: &mut Journal,
    presenter: &mut dyn Presenter,
    log: &ActivityLog,
    post: &dyn Fn(UpdateKind),
    stopped: &dyn Fn() -> bool,
) -> Finished {
    let Some(task) = store.task(name).cloned() else {
        return finished(SkillReply {
            message: format!("No saved task is called \"{name}\"."),
            wolf: WolfState::Error,
            done: false,
        });
    };
    journal.clear();
    let mut desktop = NativeReplay(NativeDesktop::new());
    let mut ui = TrayReplay {
        task: &task.name,
        presenter,
        log,
        post,
        stopped,
    };
    let result = session::replay(&task, &mut desktop, &mut ui, &FixedPolicy, REPLAY_TIMEOUT);
    finished(result.reply)
}

/// The live desktop: Win32 window actions and a UI Automation scope per window.
struct NativeReplay(NativeDesktop);

impl ReplayDesktop for NativeReplay {
    fn windows(&mut self) -> Vec<WindowInfo> {
        self.0.windows().unwrap_or_default()
    }

    fn execute(&mut self, action: &DesktopAction) -> Result<DesktopReport, DesktopError> {
        self.0.execute(action)
    }

    fn attach(&mut self, window: &WindowInfo) -> Option<Box<dyn Scope>> {
        WindowScope::attach(HWND(window.window.handle as *mut _), window.title.clone())
            .ok()
            .map(|scope| Box::new(scope) as Box<dyn Scope>)
    }
}

/// The tray's side of a replay: the wolf shows progress, each action is outlined for a
/// second with the stop key live, a risky step asks in a Yes/No box, No by default, and
/// the replay's start, actions and end go to the activity log.
struct TrayReplay<'a> {
    task: &'a str,
    presenter: &'a mut dyn Presenter,
    log: &'a ActivityLog,
    post: &'a dyn Fn(UpdateKind),
    stopped: &'a dyn Fn() -> bool,
}

impl ReplayUi for TrayReplay<'_> {
    fn stopped(&self) -> bool {
        (self.stopped)()
    }

    fn progress(&mut self, text: &str) {
        (self.post)(UpdateKind::Wolf(WolfState::Working, text.to_owned()));
    }

    fn outline(&mut self, planned: &Planned<'_>) -> bool {
        self.presenter.about_to_act(&Preview {
            text: intent(&brief(&planned.target.name, NAME_LIMIT), planned.operation),
            bounds: planned.bounds,
            approved: planned.approved,
        })
    }

    fn announce_action(&mut self, text: &str) -> bool {
        self.presenter.about_to_act(&Preview {
            text: text.to_owned(),
            bounds: None,
            approved: false,
        })
    }

    fn ask(&mut self, request: &Confirmation) -> bool {
        ask_through(self.task, request, self.stopped, &|question| {
            (self.post)(UpdateKind::Confirm(question));
        })
    }

    fn record(&mut self, event: ReplayEvent<'_>) {
        self.log.record(Entry::replay(self.task, &event));
    }
}

/// Notes each step the tray runs in the journal, with the window it ran in, so
/// "remember this as <name>" can save it.
pub(super) struct Recorder<'a> {
    pub inner: &'a mut dyn Presenter,
    pub journal: &'a mut Journal,
    /// The window in front when the step was outlined, and its handle.
    window: Option<(WindowView, usize)>,
}

impl<'a> Recorder<'a> {
    pub fn new(inner: &'a mut dyn Presenter, journal: &'a mut Journal) -> Self {
        Self {
            inner,
            journal,
            window: None,
        }
    }
}

impl Presenter for Recorder<'_> {
    fn stopped(&self) -> bool {
        self.inner.stopped()
    }

    fn paused(&self) -> bool {
        self.inner.paused()
    }

    fn about_to_act(&mut self, preview: &Preview) -> bool {
        self.window = NativeDesktop::new()
            .windows()
            .ok()
            .and_then(|windows| windows.into_iter().next())
            .map(|front| {
                let handle = front.window.handle;
                (
                    WindowView {
                        title: front.title,
                        class: front.class,
                        process: front.process,
                    },
                    handle,
                )
            });
        self.inner.about_to_act(preview)
    }

    fn step_done(&mut self, clause: &str, report: &Report) {
        self.inner.step_done(clause, report);
    }

    fn step_done_naming(&mut self, clause: &str, report: &Report, control: &str) {
        self.inner.step_done_naming(clause, report, control);
    }

    fn reported(&mut self, scope: &mut dyn Scope, report: &Report) {
        let ran = matches!(
            report.outcome,
            StepOutcome::Completed(_) | StepOutcome::ActionFailed(_)
        );
        let Some((window, handle)) = self.window.take().filter(|_| ran) else {
            return;
        };
        let is_password = match (&report.target, &report.operation) {
            (Some(target), Some(operation)) if touches_value(operation) => {
                password_field(handle, &target.name)
            }
            _ => Some(false),
        };
        let after = match report.outcome {
            StepOutcome::Completed(_) => scope.snapshot(),
            _ => report.before.clone(),
        };
        self.journal
            .note(window, report, after, is_password, Instant::now());
    }
}

/// Whether the control named `name` in `window` that text was typed into is a password
/// field, read from UI Automation's `IsPassword` without reading its value. Anything
/// unreadable leaves the answer unknown; see [`password_evidence`].
fn password_field(window: usize, name: &str) -> Option<bool> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
        let root = automation.ElementFromHandle(HWND(window as *mut _)).ok()?;
        let condition = automation.ControlViewCondition().ok()?;
        let list = root.FindAll(TreeScope_Subtree, &condition).ok()?;
        let mut readings = Vec::new();
        for index in 0..list.Length().ok()? {
            let element = list.GetElement(index).ok()?;
            readings.push(FieldReading {
                name: element.CurrentName().ok().map(|name| name.to_string()),
                takes_text: element.CurrentControlType().ok().map(|kind| {
                    kind == UIA_EditControlTypeId
                        || kind == UIA_DocumentControlTypeId
                        || kind == UIA_ComboBoxControlTypeId
                }),
                is_password: is_password_field(&element),
            });
        }
        password_evidence(name, readings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_saved_task_in_the_menu_has_its_own_run_and_delete() {
        let names = vec!["weekly note".to_owned(), "tidy downloads".to_owned()];
        assert_eq!(
            menu_choice(MENU_FIRST, &names),
            Some(MenuChoice::Run("weekly note".into()))
        );
        assert_eq!(
            menu_choice(MENU_FIRST + 3, &names),
            Some(MenuChoice::Delete("tidy downloads".into()))
        );
        assert_eq!(menu_choice(MENU_FIRST + 4, &names), None);
        assert_eq!(menu_choice(MENU_FIRST - 1, &names), None);
    }

    use crate::shell::execute_command_in_window;
    use howlpc::{
        actions::{
            contract::{Action, ActionError, Receipt, Route},
            gesture::{FixtureGestures, FixtureStep, GestureExecutor, MenuSource},
        },
        safety::contract::Impact,
        skills::session::Journal,
        uia::{
            FixtureUi,
            contract::{
                Element, ElementRef, Role, Snapshot, TreeQuality, UiEvent, UiEvents, UiReader,
            },
        },
    };
    use std::{cell::Cell, time::Duration};

    /// A window whose gestures run in memory: File opens a menu with Delete in it.
    struct Desk {
        ui: FixtureUi,
        gestures: FixtureGestures,
    }

    impl Desk {
        fn new() -> Self {
            let reference = |id| ElementRef { snapshot: 7, id };
            let snapshot = Snapshot {
                version: 7,
                quality: TreeQuality::Usable,
                elements: ["File", "Report", "Archive"]
                    .iter()
                    .enumerate()
                    .map(|(id, name)| Element {
                        reference: reference(id as u64),
                        role: Role::Other,
                        name: (*name).into(),
                    })
                    .collect(),
            };
            Self {
                ui: FixtureUi::new(snapshot.clone(), []),
                gestures: FixtureGestures::new(
                    snapshot,
                    vec![(
                        MenuSource::Opener(reference(0)),
                        vec!["Save as".into(), "Delete".into()],
                    )],
                ),
            }
        }
    }

    impl UiReader for Desk {
        fn snapshot(&mut self) -> Snapshot {
            self.ui.snapshot()
        }
    }

    impl UiEvents for Desk {
        fn discard_pending(&mut self) {
            self.ui.discard_pending();
        }

        fn next_event(&mut self, timeout: Duration) -> Option<UiEvent> {
            self.ui.next_event(timeout)
        }
    }

    impl Scope for Desk {
        fn execute(&mut self, _action: &Action, _route: Route) -> Result<Receipt, ActionError> {
            Err(ActionError::Unavailable)
        }

        fn is_simulated(&self) -> bool {
            true
        }

        fn gestures(&mut self) -> Option<&mut dyn GestureExecutor> {
            Some(&mut self.gestures)
        }
    }

    /// The live presenter's controls: the stop key goes down once `stop_after` outlines
    /// were shown, and the pause can be held from the start.
    struct Controls {
        outlines: Cell<usize>,
        stop_after: Option<usize>,
        paused: bool,
    }

    impl Presenter for Controls {
        fn about_to_act(&mut self, _preview: &Preview) -> bool {
            self.outlines.set(self.outlines.get() + 1);
            true
        }

        fn stopped(&self) -> bool {
            self.stop_after
                .is_some_and(|after| self.outlines.get() >= after)
        }

        fn paused(&self) -> bool {
            self.paused
        }
    }

    fn through_recorder(desk: &mut Desk, controls: &mut Controls, command: &str) -> StepOutcome {
        let mut journal = Journal::default();
        let mut recorder = Recorder::new(controls, &mut journal);
        execute_command_in_window(
            desk,
            &mut recorder,
            command,
            false,
            None,
            None,
            None,
            Duration::from_millis(50),
        )
        .outcome
    }

    #[test]
    fn the_recorder_passes_the_stop_key_and_the_pause_through() {
        let mut journal = Journal::default();
        let mut controls = Controls {
            outlines: Cell::new(1),
            stop_after: Some(1),
            paused: true,
        };
        let recorder = Recorder::new(&mut controls, &mut journal);
        assert!(recorder.stopped());
        assert!(recorder.paused());
    }

    #[test]
    fn a_pause_cancels_a_drag_run_through_the_recorder() {
        let mut desk = Desk::new();
        let mut controls = Controls {
            outlines: Cell::new(0),
            stop_after: None,
            paused: true,
        };
        let outcome = through_recorder(&mut desk, &mut controls, "drag Report to Archive");
        assert_eq!(outcome, StepOutcome::Stopped);
        assert!(
            !desk
                .gestures
                .log
                .iter()
                .any(|step| matches!(step, FixtureStep::Dragged(..))),
            "nothing was dropped"
        );
    }

    #[test]
    fn a_stop_after_the_menu_opener_is_outlined_reaches_the_gesture_through_the_recorder() {
        let mut desk = Desk::new();
        let mut controls = Controls {
            outlines: Cell::new(0),
            stop_after: Some(1),
            paused: false,
        };
        let outcome =
            through_recorder(&mut desk, &mut controls, "choose Delete from the File menu");
        assert_eq!(outcome, StepOutcome::Stopped);
        assert_ne!(outcome, StepOutcome::NeedsConfirmation(Impact::Delete));
        assert!(
            !desk
                .gestures
                .log
                .iter()
                .any(|step| matches!(step, FixtureStep::Chose(_))),
            "nothing was chosen"
        );
    }
}
