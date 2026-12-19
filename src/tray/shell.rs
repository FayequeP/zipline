use crate::{
    activity_log::Typed,
    guide::{self, GuideFollowUp, Guided, Tour},
};
use howlpc::{
    actions::{
        contract::{Action, ActionError, NO_FOCUS_SAFE_WAY, Operation, Route},
        gesture::{Gesture, GestureWords, MenuSource},
    },
    commands::{
        clarifying_question,
        contract::{CommandResolver, Resolution},
        resolve_clarification,
        speech::{SpeechResolver, next_clause},
    },
    core::contract::{
        AfterWait, InstructionLoop, Operator, Planned, Proceed, Report, Resolved, Scope, Settings,
        Step, StepOutcome,
    },
    safety::{
        FixedPolicy, assess_resolved_target,
        contract::{Decision, Impact, Proposal, SafetyGate},
        secret_field,
    },
    skills::{record::Executed, task::WindowView},
    uia::contract::{Bounds, Element, ElementRef, Role, Snapshot, TreeQuality},
    verification::{EventVerifier, contract::Verification},
};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingClarification {
    pub original_command: String,
    pub spoken: bool,
    pub remaining: String,
    /// Set when this follows a guide answer ("where is X"), whose reply is a guide reply.
    pub guide: Option<Box<GuideFollowUp>>,
    /// The text the command typed before the question, kept out of the log.
    pub typed: Typed,
    /// What the instruction's clauses before the question did.
    pub earlier: Progress,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmationDetail {
    pub impact: Impact,
    pub target: String,
    /// The target's kind, so the log can tell a label from a field's content.
    pub role: Role,
    pub operation: Operation,
    pub clause: String,
    pub remaining: String,
    pub clarification: Option<PendingClarification>,
    /// Set when the question came from a right or double click, drag or menu choice.
    pub gesture: Option<GestureApproval>,
    /// The text the command typed before and in this step, kept out of the log.
    pub typed: Typed,
    /// What the instruction's clauses before the question did.
    pub earlier: Progress,
}

/// What a gesture's approval covers. The approved run resolves the words again and
/// runs only when they name the same gesture on the same controls; each control the
/// user approved is approved once, so one yes never covers two controls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GestureApproval {
    /// The gesture in words, for the question, the log and the terminal.
    pub words: GestureWords,
    /// The gesture as it resolved when it asked.
    pub gesture: Gesture,
    /// The window controls it touched then, by name and role, in `Gesture::touched`
    /// order: its target, both ends of a drag, or a menu's opener.
    pub touched: Vec<(String, Role)>,
    /// Each touched control's identity then (UI Automation's runtime id), in the same
    /// order, when it could be read. Another control with the same name and role is
    /// not the one approved.
    pub identities: Vec<Option<Vec<i32>>>,
    /// Every control the user approved so far, by name and impact, in the order asked.
    pub approved: Vec<(String, Impact)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepResult {
    pub outcome: StepOutcome,
    pub message: String,
    pub clarification: Option<PendingClarification>,
    pub confirmation: Option<ConfirmationDetail>,
    pub executed_any: bool,
    /// The user skipped a step of this instruction in preview. A skip is kept: the
    /// instruction is not run again, nor handed to the planner.
    pub skipped_any: bool,
    /// Where the control this result is about is on screen, when it is still visible.
    pub bounds: Option<Bounds>,
    /// The title of a dialog an action opened, which the instruction followed.
    pub dialog: Option<String>,
    /// A guide answer's steps, for the overlay to annotate.
    pub tour: Option<Tour>,
}

impl StepResult {
    fn simple(outcome: StepOutcome, message: impl Into<String>) -> Self {
        Self {
            outcome,
            message: message.into(),
            clarification: None,
            confirmation: None,
            executed_any: false,
            skipped_any: false,
            bounds: None,
            dialog: None,
            tour: None,
        }
    }
}

/// Ends a skipped step's result when nothing of the instruction ran.
const NOTHING_RUN: &str = " Nothing was run.";

/// What the earlier clauses of an instruction did: how many ran, and whether any was
/// skipped. A question to the user carries it, so the answered run goes on from it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    ran: usize,
    skipped: bool,
}

impl Progress {
    fn after(self, result: &StepResult) -> Self {
        let ran = result.executed_any || matches!(result.outcome, StepOutcome::Completed(_));
        Self {
            ran: self.ran + usize::from(ran),
            skipped: self.skipped || result.skipped_any,
        }
    }

    /// `last` as the whole instruction's result, so it says what ran and what was
    /// skipped across all of its clauses, and a question in it carries them on.
    fn finish(self, mut last: StepResult) -> StepResult {
        if self.ran > 0
            && let Some(head) = last.message.strip_suffix(NOTHING_RUN)
        {
            last.message = match self.ran {
                1 => format!("{head} 1 earlier step ran."),
                ran => format!("{head} {ran} earlier steps ran."),
            };
        }
        last.executed_any |= self.ran > 0;
        last.skipped_any |= self.skipped;
        if let Some(confirmation) = last.confirmation.as_mut() {
            confirmation.earlier = self;
        }
        if let Some(clarification) = last.clarification.as_mut() {
            clarification.earlier = self;
        }
        last
    }
}

/// What Howl is about to do, shown to the user before the action runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub text: String,
    pub bounds: Option<Bounds>,
    /// The user has just approved this exact action.
    pub approved: bool,
}

pub trait Presenter {
    /// Show the action that is about to run. Anything but `Act` keeps it from running:
    /// `Skip` goes on with the next step, `Stop` ends the instruction.
    fn about_to_act(&mut self, preview: &Preview) -> Proceed;

    /// A step of the instruction ended, run or not. `clause` is the words it came from,
    /// and `typed` the text the instruction typed before it.
    fn step_done(&mut self, _clause: &str, _report: &Report, _typed: &Typed) {}

    /// A step ended as for [`Presenter::step_done`], and `clause` and `control` are how
    /// the activity log writes its instruction and names its control, already decided
    /// by the caller. A presenter that wraps another passes them on.
    fn step_done_naming(&mut self, clause: &str, report: &Report, _control: &str) {
        self.step_done(clause, report, &Typed::default());
    }

    /// A task acts in `window`, with its handle, from its next step on, whichever window
    /// is in front; `None` when its window cannot be read.
    fn acting_in(&mut self, _window: Option<(WindowView, usize)>) {}

    /// What the instruction loop reported for one step, with the scope it ran in.
    fn reported(&mut self, _scope: &mut dyn Scope, _report: &Report) {}

    /// A task ran `step`, a key press or an app launch, outside the instruction loop.
    /// `impact` is the class trusted code gave it before it ran, and `outcome` how it
    /// ended.
    fn desk_step(&mut self, _step: &Executed, _outcome: &StepOutcome, _impact: Impact) {}

    /// The user pressed the stop key. A drag checks this while it holds the button.
    /// Required, so a presenter that wraps another one cannot silently drop it.
    fn stopped(&self) -> bool;

    /// The command is paused because the user touched the mouse or keyboard. A drag in
    /// progress cancels on it. Required for the same reason as `stopped`.
    fn paused(&self) -> bool;

    /// How many times this command has waited for the user so far: a Go for a step in
    /// preview, or a Continue after a pause. Required, so a presenter that wraps
    /// another one cannot silently drop the count.
    fn waits(&self) -> u64;

    /// The user turned on Drive mode for this command: text is typed in front, one
    /// character at a time. Off unless a presenter says otherwise; it never changes
    /// what asks first.
    fn drive(&self) -> bool {
        false
    }
}

/// Runs every action without showing it first.
pub struct NoPresenter;

impl Presenter for NoPresenter {
    fn waits(&self) -> u64 {
        0
    }
    fn stopped(&self) -> bool {
        false
    }

    fn paused(&self) -> bool {
        false
    }

    fn about_to_act(&mut self, _preview: &Preview) -> Proceed {
        Proceed::Act
    }
}

/// Run a spoken voice command against a live (or test) UI driver.
/// Sensitive actions return `StepOutcome::NeedsConfirmation` with `ConfirmationDetail`
/// until the user explicitly approves that exact action via `execute_approved`.
pub fn execute_command(
    scope: &mut dyn Scope,
    command: &str,
    spoken: bool,
    pending: Option<&PendingClarification>,
    approved: Option<&ConfirmationDetail>,
    timeout: Duration,
) -> StepResult {
    execute_command_in_window(
        scope,
        &mut NoPresenter,
        command,
        spoken,
        pending,
        approved,
        None,
        timeout,
    )
}

/// Run a typed or spoken instruction through the shared instruction loop. Each clause
/// is one step; a dialog an action opens becomes the scope of the clauses after it.
/// `window_title` names the window when the scope cannot.
#[allow(clippy::too_many_arguments)]
pub fn execute_command_in_window(
    scope: &mut dyn Scope,
    presenter: &mut dyn Presenter,
    command: &str,
    spoken: bool,
    pending: Option<&PendingClarification>,
    approved: Option<&ConfirmationDetail>,
    window_title: Option<&str>,
    timeout: Duration,
) -> StepResult {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return StepResult::simple(StepOutcome::Unmatched, "No speech captured.");
    }

    match guide::intercept(scope, trimmed, spoken, pending) {
        Some(Guided::Shown(result, pointed)) => {
            presenter.step_done(trimmed, &guide_report(&result, pointed), &Typed::default());
            return *result;
        }
        Some(Guided::OpenMenu {
            snapshot,
            proposal,
            menu,
            item,
            bounds,
        }) => {
            let opening = GuidedOpening {
                proposal,
                menu,
                item,
                bounds,
                spoken,
            };
            return open_guided_menu(scope, presenter, snapshot, opening, approved, timeout);
        }
        None => {}
    }

    if let Some(pending) = pending {
        let snapshot = scope.snapshot();
        if let Some(resolution) =
            resolve_clarification(&pending.original_command, trimmed, &snapshot, true)
        {
            let mut typed = approved.map_or_else(
                || pending.typed.clone(),
                |confirmed| confirmed.typed.clone(),
            );
            let mut result = match resolution {
                Resolution::Action(proposal) => {
                    let report = run_step(
                        scope,
                        presenter,
                        trimmed,
                        snapshot,
                        Step::new(move |_: &Snapshot| Resolved::Proposal(proposal.clone())),
                        approved,
                        &mut typed,
                        timeout,
                    );
                    action_result(
                        report,
                        trimmed,
                        &typed,
                        &pending.remaining,
                        Some(PendingClarification {
                            earlier: Progress::default(),
                            original_command: pending.original_command.clone(),
                            spoken: true,
                            remaining: String::new(),
                            guide: None,
                            typed: typed.clone(),
                        }),
                    )
                }
                Resolution::Ambiguous => {
                    let message = clarifying_question(&pending.original_command, &snapshot, true)
                        .unwrap_or_else(|| {
                            "More than one target matched. Be more specific.".into()
                        });
                    StepResult {
                        clarification: Some(pending.clone()),
                        ..StepResult::simple(StepOutcome::Ambiguous, message)
                    }
                }
                Resolution::Unmatched => StepResult::simple(
                    StepOutcome::Unmatched,
                    "No matching control found in the active window.",
                ),
            };
            if goes_on(result.outcome) && !pending.remaining.trim().is_empty() {
                let mut rest = execute_spoken(
                    scope,
                    presenter,
                    &pending.remaining,
                    None,
                    typed,
                    window_title,
                    timeout,
                    pending.earlier.after(&result),
                );
                rest.dialog = rest.dialog.or(result.dialog);
                return rest;
            }
            if matches!(result.outcome, StepOutcome::Completed(_)) {
                result.executed_any = true;
            }
            return pending.earlier.finish(result);
        }
    }

    execute_spoken(
        scope,
        presenter,
        trimmed,
        approved,
        typed_before(approved),
        window_title,
        timeout,
        Progress::default(),
    )
}

/// Whether `command` chains clauses that the fixed grammar cannot all carry out, judged
/// on the window as it is now, before anything acts. Each clause up to the first one that
/// may change the screen (a click, toggle, select, scroll or gesture, which can open a
/// menu or dialog or bring a control into view) must resolve to a control on the current
/// screen. Each clause after it must resolve on the current screen or be a command the
/// grammar could run on a screen that has the control it names, since that control may
/// appear only then. A single clause never falls short here: the grammar runs it and
/// reports a miss itself. On a window whose tree cannot be read yet, every chain falls
/// short, since nothing shows the grammar can finish it. The answer comes with the
/// quality of the tree it was judged on, so a caller can read a tree that was not ready
/// again.
pub fn grammar_falls_short(scope: &mut dyn Scope, command: &str) -> (TreeQuality, bool) {
    let title = scope.title();
    let snapshot = scope.snapshot();
    let quality = snapshot.quality;
    if quality == TreeQuality::Unavailable {
        return (quality, is_chain(command));
    }
    let resolver = resolver(title.as_deref());
    let mut remaining = command.trim();
    let mut clauses = 0;
    let mut screen_may_change = false;
    let mut covered = true;
    while !remaining.is_empty() {
        let (clause, tail) = next_clause(remaining, &snapshot);
        clauses += 1;
        if screen_may_change {
            covered &= !matches!(
                Step::command(clause, &resolver).resolve(&snapshot),
                Resolved::Unmatched
            ) || runs_somewhere(clause, &resolver);
        } else {
            match Step::command(clause, &resolver).resolve(&snapshot) {
                Resolved::Unmatched => covered = false,
                Resolved::Proposal(proposal)
                    if matches!(
                        proposal.action.operation,
                        Operation::SetValue(_) | Operation::Append(_) | Operation::AppendSpoken(_)
                    ) => {}
                _ => screen_may_change = true,
            }
        }
        if !covered && clauses > 1 {
            return (quality, true);
        }
        remaining = tail;
    }
    (quality, !covered && clauses > 1)
}

/// Whether `command` holds more than one clause, judged without a window to read.
pub fn is_chain(command: &str) -> bool {
    let unread = Snapshot {
        version: 0,
        quality: TreeQuality::Unavailable,
        elements: Vec::new(),
    };
    !next_clause(command, &unread).1.is_empty()
}

/// Whether `clause` is a command the grammar could run on some screen: it resolves on a
/// made-up window where a control of every role carries the clause's own words, so only
/// its wording can make it fail, such as "scroll to the bottom", which names no
/// direction.
fn runs_somewhere(clause: &str, resolver: &dyn CommandResolver) -> bool {
    let elements = [
        Role::Button,
        Role::Edit,
        Role::Checkbox,
        Role::Document,
        Role::Other,
    ]
    .into_iter()
    .enumerate()
    .map(|(id, role)| Element {
        reference: ElementRef {
            snapshot: 0,
            id: id as u64,
        },
        role,
        name: clause.to_owned(),
    })
    .collect();
    let anywhere = Snapshot {
        version: 0,
        quality: TreeQuality::Usable,
        elements,
    };
    !matches!(
        Step::command(clause, resolver).resolve(&anywhere),
        Resolved::Unmatched
    )
}

/// A menu opening a guide answer asked for, and how to find its opener again.
struct GuidedOpening {
    proposal: Proposal,
    menu: String,
    item: String,
    bounds: Bounds,
    spoken: bool,
}

/// Open the menu a guide answer outlined, through the instruction loop: it is outlined
/// and safety-checked like any click. The item inside it is never chosen. When the click
/// needs approval, the approved run repeats "open it" with the guide follow-up, so it
/// lands on the same outlined opener or nowhere.
fn open_guided_menu(
    scope: &mut dyn Scope,
    presenter: &mut dyn Presenter,
    snapshot: Snapshot,
    opening: GuidedOpening,
    approved: Option<&ConfirmationDetail>,
    timeout: Duration,
) -> StepResult {
    let GuidedOpening {
        proposal,
        menu,
        item,
        bounds,
        spoken,
    } = opening;
    let shown_menu = brief(menu.trim(), NAME_LIMIT).replace('&', "");
    let mut typed = typed_before(approved);
    let before = snapshot.clone();
    let report = run_step(
        scope,
        presenter,
        &format!("open the {shown_menu} menu"),
        snapshot,
        Step::new(move |_: &Snapshot| Resolved::Proposal(proposal.clone())),
        approved,
        &mut typed,
        timeout,
    );
    let shown_item = brief(&item, NAME_LIMIT);
    let follow_up = PendingClarification {
        earlier: Progress::default(),
        original_command: OPEN_IT.into(),
        spoken,
        remaining: String::new(),
        guide: Some(Box::new(GuideFollowUp::OpenMenu {
            menu: menu.clone(),
            item: item.clone(),
            bounds,
        })),
        typed: typed.clone(),
    };
    let mut result = action_result(report, OPEN_IT, &typed, "", Some(follow_up));
    if result.outcome == StepOutcome::Completed(Verification::Verified) {
        let item_bounds =
            guide::opened_item(scope, &before, &item, timeout, &|| presenter.stopped());
        if presenter.stopped() {
            return result;
        }
        result.message = if item_bounds.is_some() {
            format!("Opened {shown_menu}. \"{shown_item}\" is in this menu.")
        } else {
            format!("Opened {shown_menu}. \"{shown_item}\" is usually here, but I can't see it.")
        };
        result.tour = guide::opened_menu_tour(&menu, bounds, &item, item_bounds);
    }
    result
}

/// The clause an approval of a guided menu opening runs again: "open it" with the
/// guide follow-up, so the approved click lands on the same outlined opener or nowhere.
const OPEN_IT: &str = "open it";

/// Run a single previously confirmed sensitive action, then resume any remaining
/// spoken clauses without carrying approval forward.
#[cfg_attr(not(test), allow(dead_code))]
pub fn execute_approved(
    scope: &mut dyn Scope,
    confirmed: &ConfirmationDetail,
    timeout: Duration,
) -> StepResult {
    execute_approved_in_window(scope, &mut NoPresenter, confirmed, None, timeout)
}

/// Run a single previously confirmed sensitive action with optional active window
/// title context, then resume any remaining spoken clauses without carrying approval forward.
pub fn execute_approved_in_window(
    scope: &mut dyn Scope,
    presenter: &mut dyn Presenter,
    confirmed: &ConfirmationDetail,
    window_title: Option<&str>,
    timeout: Duration,
) -> StepResult {
    let mut typed = typed_before(Some(confirmed));
    let mut step = if let Some(pending) = &confirmed.clarification {
        let single_pending = PendingClarification {
            earlier: Progress::default(),
            original_command: pending.original_command.clone(),
            spoken: pending.spoken,
            remaining: String::new(),
            guide: pending.guide.clone(),
            typed: pending.typed.clone(),
        };
        execute_command_in_window(
            scope,
            presenter,
            &confirmed.clause,
            true,
            Some(&single_pending),
            Some(confirmed),
            window_title,
            timeout,
        )
    } else {
        let title = scope_title(scope, window_title);
        let snapshot = scope.snapshot();
        execute_clause(
            scope,
            presenter,
            snapshot,
            &resolver(title.as_deref()),
            &confirmed.clause,
            &confirmed.remaining,
            Some(confirmed),
            &mut typed,
            timeout,
        )
    };
    if goes_on(step.outcome) && !confirmed.remaining.trim().is_empty() {
        let mut rest = execute_spoken(
            scope,
            presenter,
            &confirmed.remaining,
            None,
            typed,
            window_title,
            timeout,
            confirmed.earlier.after(&step),
        );
        rest.dialog = rest.dialog.or(step.dialog);
        return rest;
    }
    if matches!(step.outcome, StepOutcome::Completed(_)) {
        step.executed_any = true;
    }
    confirmed.earlier.finish(step)
}

/// The speech resolver for the scope's current window: a dialog the last action opened
/// names itself, so phrases such as "in the save dialog" resolve against it.
fn scope_title(scope: &mut dyn Scope, window_title: Option<&str>) -> Option<String> {
    scope.title().or_else(|| window_title.map(str::to_owned))
}

fn resolver(title: Option<&str>) -> SpeechResolver<'_> {
    match title {
        Some(title) => SpeechResolver::default().with_window_title(title),
        None => SpeechResolver::default(),
    }
}

/// Whether an instruction goes on with its next clause after a step ended this way: the
/// step's change was seen, or the user skipped it.
fn goes_on(outcome: StepOutcome) -> bool {
    matches!(
        outcome,
        StepOutcome::Completed(Verification::Verified) | StepOutcome::Skipped
    )
}

/// Run each clause of `transcript` in turn, after earlier clauses that did `progress`
/// and typed `typed`.
#[allow(clippy::too_many_arguments)]
fn execute_spoken(
    scope: &mut dyn Scope,
    presenter: &mut dyn Presenter,
    transcript: &str,
    mut approved: Option<&ConfirmationDetail>,
    mut typed: Typed,
    window_title: Option<&str>,
    timeout: Duration,
    mut progress: Progress,
) -> StepResult {
    let mut remaining = transcript.trim();
    let mut dialog = None;
    let mut last = StepResult::simple(StepOutcome::Unmatched, "No speech captured.");
    while !remaining.is_empty() {
        let title = scope_title(scope, window_title);
        let snapshot = scope.snapshot();
        let (clause, tail) = next_clause(remaining, &snapshot);
        let clause_approval = approved.take();
        last = execute_clause(
            scope,
            presenter,
            snapshot,
            &resolver(title.as_deref()),
            clause,
            tail,
            clause_approval,
            &mut typed,
            timeout,
        );
        dialog = last.dialog.take().or(dialog);
        if !goes_on(last.outcome) {
            break;
        }
        remaining = tail;
        if !remaining.is_empty() {
            progress = progress.after(&last);
        }
    }
    last.dialog = dialog;
    progress.finish(last)
}

#[allow(clippy::too_many_arguments)]
fn execute_clause(
    scope: &mut dyn Scope,
    presenter: &mut dyn Presenter,
    snapshot: Snapshot,
    resolver: &dyn CommandResolver,
    clause: &str,
    tail: &str,
    approved: Option<&ConfirmationDetail>,
    typed: &mut Typed,
    timeout: Duration,
) -> StepResult {
    let identities = touched_identities(scope, clause, &snapshot);
    let step = match approved.and_then(|confirmed| confirmed.gesture.as_ref()) {
        Some(approval) => match same_gesture(clause, &snapshot, approval, &identities) {
            Some(gesture) => Step::new(move |_: &Snapshot| Resolved::Gesture(gesture.clone())),
            None => {
                return StepResult::simple(
                    StepOutcome::ActionFailed(ActionError::StaleTarget),
                    format!(
                        "{} no longer matches what you approved. Nothing was run; ask again.",
                        approval.words.sentence
                    ),
                );
            }
        },
        None => Step::command(clause, resolver),
    };
    let report = run_step(
        scope, presenter, clause, snapshot, step, approved, typed, timeout,
    );
    if let (Some(gesture), StepOutcome::Unmatched | StepOutcome::Ambiguous) =
        (&report.gesture, report.outcome)
    {
        return no_menu_item(&report, gesture);
    }
    match report.outcome {
        StepOutcome::Ambiguous => {
            let message = clarifying_question(clause, &report.before, true)
                .unwrap_or_else(|| "More than one target matched. Be more specific.".into());
            StepResult {
                clarification: Some(PendingClarification {
                    earlier: Progress::default(),
                    original_command: clause.to_string(),
                    spoken: true,
                    remaining: tail.trim().to_string(),
                    guide: None,
                    typed: typed.clone(),
                }),
                ..StepResult::simple(StepOutcome::Ambiguous, message)
            }
        }
        StepOutcome::Unmatched => StepResult::simple(
            StepOutcome::Unmatched,
            format!("Heard \"{clause}\". No matching control in the active window."),
        ),
        _ => {
            let earlier = approved.and_then(|confirmed| confirmed.gesture.as_ref());
            gesture_result(
                action_result(report.clone(), clause, typed, tail, None),
                &report,
                earlier,
                &identities,
            )
        }
    }
}

/// The gesture `clause` names in `snapshot`, when it is the gesture `approval` was given
/// for: the same kind, menu item and controls. `None` when the words now name another
/// gesture or other controls, such as a second file with a similar name.
fn same_gesture(
    clause: &str,
    snapshot: &Snapshot,
    approval: &GestureApproval,
    identities: &[(ElementRef, Option<Vec<i32>>)],
) -> Option<Gesture> {
    let Some(Resolved::Gesture(gesture)) = Resolved::gesture(clause, snapshot) else {
        return None;
    };
    let now = identities_of(&gesture, identities);
    let same_controls = approval
        .identities
        .iter()
        .zip(now.iter().chain(std::iter::repeat(&None)))
        .all(|(then, now)| match (then, now) {
            (Some(then), Some(now)) => then == now,
            (Some(_), None) => false,
            (None, _) => true,
        });
    (same_kind(&gesture, &approval.gesture)
        && touched_controls(&gesture, snapshot) == approval.touched
        && same_controls)
        .then_some(gesture)
}

/// The identity of every control the gesture `clause` names in `snapshot`, read now,
/// while `snapshot` is the scope's latest.
fn touched_identities(
    scope: &mut dyn Scope,
    clause: &str,
    snapshot: &Snapshot,
) -> Vec<(ElementRef, Option<Vec<i32>>)> {
    match Resolved::gesture(clause, snapshot) {
        Some(Resolved::Gesture(gesture)) => gesture
            .touched()
            .into_iter()
            .map(|target| (target, scope.identity(target)))
            .collect(),
        _ => Vec::new(),
    }
}

fn identities_of(
    gesture: &Gesture,
    identities: &[(ElementRef, Option<Vec<i32>>)],
) -> Vec<Option<Vec<i32>>> {
    gesture
        .touched()
        .into_iter()
        .map(|target| {
            identities
                .iter()
                .find(|(reference, _)| *reference == target)
                .and_then(|(_, identity)| identity.clone())
        })
        .collect()
}

fn same_kind(a: &Gesture, b: &Gesture) -> bool {
    match (a, b) {
        (Gesture::Click { click: a, .. }, Gesture::Click { click: b, .. }) => a == b,
        (Gesture::Drag { .. }, Gesture::Drag { .. }) => true,
        (Gesture::Slide { to: a, .. }, Gesture::Slide { to: b, .. }) => a == b,
        (Gesture::OpenMenu(a), Gesture::OpenMenu(b)) => same_source(*a, *b),
        (
            Gesture::Choose {
                menu: a,
                item: item_a,
            },
            Gesture::Choose {
                menu: b,
                item: item_b,
            },
        ) => same_source(*a, *b) && item_a == item_b,
        _ => false,
    }
}

fn same_source(a: MenuSource, b: MenuSource) -> bool {
    matches!(
        (a, b),
        (MenuSource::Opener(_), MenuSource::Opener(_))
            | (MenuSource::ContextOf(_), MenuSource::ContextOf(_))
    )
}

fn touched_controls(gesture: &Gesture, snapshot: &Snapshot) -> Vec<(String, Role)> {
    gesture
        .touched()
        .into_iter()
        .map(|target| {
            snapshot
                .elements
                .iter()
                .find(|element| element.reference == target)
                .map_or_else(
                    || (String::new(), Role::Other),
                    |element| (element.name.clone(), element.role),
                )
        })
        .collect()
}

/// A menu that opened without an item of that name, or with several: it was opened
/// and closed again, so this is not "nothing matched" and is not tried again.
fn no_menu_item(report: &Report, gesture: &Gesture) -> StepResult {
    let item = match gesture {
        Gesture::Choose { item, .. } => brief(item, NAME_LIMIT),
        _ => String::new(),
    };
    let opener = report
        .target
        .as_ref()
        .map_or_else(String::new, |target| brief(&target.name, NAME_LIMIT));
    let message = if report.outcome == StepOutcome::Ambiguous {
        format!("Opened \"{opener}\": more than one item is named \"{item}\". Nothing was chosen.")
    } else {
        format!("Opened \"{opener}\": no item named \"{item}\". Nothing was chosen.")
    };
    StepResult {
        executed_any: true,
        bounds: report.bounds,
        ..StepResult::simple(report.outcome, message)
    }
}

/// The name of the control `target` refers to in `snapshot`, or an empty name.
fn control_name(snapshot: &Snapshot, target: ElementRef) -> String {
    snapshot
        .elements
        .iter()
        .find(|element| element.reference == target)
        .map_or_else(String::new, |element| element.name.clone())
}

/// A gesture's result: its question names the gesture and carries every approval so
/// far, so the approved run can complete a gesture with two risky controls.
fn gesture_result(
    mut result: StepResult,
    report: &Report,
    earlier: Option<&GestureApproval>,
    identities: &[(ElementRef, Option<Vec<i32>>)],
) -> StepResult {
    let (Some(gesture), Some(confirmation)) = (&report.gesture, result.confirmation.as_mut())
    else {
        return result;
    };
    let mut approved = earlier
        .filter(|earlier| same_kind(&earlier.gesture, gesture))
        .map(|earlier| earlier.approved.clone())
        .unwrap_or_default();
    approved.push((confirmation.target.clone(), confirmation.impact));
    confirmation.gesture = Some(GestureApproval {
        words: gesture.words(&report.before),
        gesture: gesture.clone(),
        touched: touched_controls(gesture, &report.before),
        identities: identities_of(gesture, identities),
        approved,
    });
    result
}

/// The tray's side of the instruction loop: a sensitive action runs only when the user
/// approved that exact action, and every action is shown on the overlay first.
struct TrayOperator<'a> {
    presenter: &'a mut dyn Presenter,
    approved: Option<&'a ConfirmationDetail>,
    /// A gesture's approvals not yet used in this run. Each covers one control once.
    unused: Vec<(String, Impact)>,
    /// How many times the command had waited for the user when this step's first
    /// outline started: only a wait after that means the screen may have changed under
    /// it. Taken once, because a drag outlines twice.
    waited_at: Option<u64>,
}

impl Operator for TrayOperator<'_> {
    fn confirm(&mut self, planned: &Planned<'_>) -> bool {
        let Some(confirmed) = self.approved else {
            return false;
        };
        match (planned.gesture, &confirmed.gesture) {
            (Some(_), Some(_)) => {
                let Some(index) = self.unused.iter().position(|(name, impact)| {
                    *name == planned.target.name && *impact == planned.impact
                }) else {
                    return false;
                };
                self.unused.remove(index);
                true
            }
            (None, None) => {
                confirmed.impact == planned.impact
                    && confirmed.target == planned.target.name
                    && confirmed.operation == *planned.operation
            }
            _ => false,
        }
    }

    fn about_to_act(&mut self, planned: &Planned<'_>) -> Proceed {
        self.waited_at.get_or_insert_with(|| self.presenter.waits());
        self.presenter.about_to_act(&Preview {
            text: planned_text(planned),
            bounds: planned.bounds,
            approved: planned.approved,
        })
    }

    /// The screen is read again only when the outline waited for the user, in a preview
    /// or a pause: a step that ran straight through acted on the screen it was planned on.
    fn waits_for_screen(&self) -> bool {
        self.waited_at.is_some_and(|at| self.presenter.waits() > at)
    }

    /// The control changed while the outline waited: a risky one ends the step as
    /// needing the user's confirmation of what it is now, which the tray asks about;
    /// a gone or routine one runs nothing.
    fn recheck(
        &mut self,
        planned: &Planned<'_>,
        now: Option<&Element>,
        screen: &Snapshot,
    ) -> AfterWait {
        let Some(now) = now else {
            return AfterWait::Stop;
        };
        if now.name == planned.target.name && now.role == planned.target.role {
            return AfterWait::Act;
        }
        let proposal = Proposal {
            action: Action {
                target: now.reference,
                operation: planned.operation.clone(),
            },
            impact: Impact::Routine,
        };
        let Ok((proposal, _)) = assess_resolved_target(screen, proposal, false) else {
            return AfterWait::Stop;
        };
        match FixedPolicy.assess(&proposal) {
            Decision::Confirm(impact) => AfterWait::Confirm(impact),
            _ => AfterWait::Stop,
        }
    }

    fn stopped(&self) -> bool {
        self.presenter.stopped()
    }

    fn paused(&self) -> bool {
        self.presenter.paused()
    }
}

/// Decide, show and run one step. A routine action runs without asking; send, delete,
/// pay, install and permission changes need the user's approval of that exact action
/// first, and administrator or UAC targets are never run. `typed` holds the text the
/// instruction typed before this step, and then this step's too.
#[allow(clippy::too_many_arguments)]
fn run_step(
    scope: &mut dyn Scope,
    presenter: &mut dyn Presenter,
    clause: &str,
    snapshot: Snapshot,
    step: Step<'_>,
    approved: Option<&ConfirmationDetail>,
    typed: &mut Typed,
    timeout: Duration,
) -> Report {
    let drive = presenter.drive();
    if let Some(caption) = scope.title() {
        typed.see_window(&caption);
    }
    let report = InstructionLoop {
        scope: &mut *scope,
        safety: &FixedPolicy,
        verifier: &mut EventVerifier,
        operator: &mut TrayOperator {
            presenter: &mut *presenter,
            approved,
            waited_at: None,
            unused: approved
                .and_then(|confirmed| confirmed.gesture.as_ref())
                .map(|approval| approval.approved.clone())
                .unwrap_or_default(),
        },
        settings: tray_settings(timeout, drive),
    }
    .run_on(snapshot, step);
    presenter.step_done(clause, &report, typed);
    typed.note_outcome(&report.outcome, report.operation.as_ref());
    presenter.reported(scope, &report);
    report
}

/// The text an approved step's command typed before it, so its log lines keep leaving
/// it out after the approval.
fn typed_before(approved: Option<&ConfirmationDetail>) -> Typed {
    approved.map_or_else(Typed::default, |confirmed| confirmed.typed.clone())
}

/// The tray acts in the foreground, typing key by key when the user turned on Drive,
/// and runs routine actions on a live window without asking, after showing them.
pub(crate) fn tray_settings(timeout: Duration, drive: bool) -> Settings {
    Settings {
        route: if drive {
            Route::Drive
        } else {
            Route::ForegroundAllowed
        },
        confirm_live: false,
        timeout,
    }
}

/// What a step that stopped says when its control changed while the user was waited for.
const SCREEN_CHANGED: &str =
    "The screen changed while Howl was waiting. Nothing was run for this step.";

/// What the tray tells the user about a step that resolved to an action.
fn action_result(
    report: Report,
    clause: &str,
    typed: &Typed,
    remaining: &str,
    clarification: Option<PendingClarification>,
) -> StepResult {
    let Some(target) = report.target else {
        let message = match report.outcome {
            StepOutcome::ActionFailed(_) => "The target changed before the action could run.",
            _ if report.changed_while_waiting => SCREEN_CHANGED,
            _ => "No matching control found in the active window.",
        };
        return StepResult::simple(report.outcome, message);
    };
    let operation = report.operation.unwrap_or(Operation::Invoke);
    let shown_name = brief(&target.name, NAME_LIMIT);
    let message = match report.outcome {
        StepOutcome::Blocked => "Blocked: Howl never runs administrator actions.".to_string(),
        StepOutcome::PasswordField => secret_field::PASSWORD_REFUSAL.to_string(),
        StepOutcome::NeedsConfirmation(_) => match &report.gesture {
            Some(gesture) => format!(
                "{}: confirm \"{shown_name}\" to run.",
                gesture.words(&report.before).sentence
            ),
            None => format!("Confirm \"{shown_name}\" to run."),
        },
        StepOutcome::Stopped if report.changed_while_waiting => SCREEN_CHANGED.to_string(),
        StepOutcome::Stopped => format!("Stopped before acting on \"{shown_name}\"."),
        StepOutcome::Skipped => match &report.gesture {
            Some(Gesture::Choose { menu, item }) if report.menu_opened => format!(
                "Opened \"{}\", then skipped \"{}\". Nothing was chosen.",
                brief(&control_name(&report.before, menu.target()), NAME_LIMIT),
                brief(item, NAME_LIMIT)
            ),
            _ => format!("Skipped \"{shown_name}\".{NOTHING_RUN}"),
        },
        StepOutcome::Shown => format!("Here is \"{shown_name}\"."),
        StepOutcome::ActionFailed(ActionError::NoFocusSafeWay) => NO_FOCUS_SAFE_WAY.to_string(),
        StepOutcome::ActionFailed(_) => format!("Could not act on \"{shown_name}\"."),
        StepOutcome::UnreadWindow => {
            "Howl could not read this window yet, so it did nothing. Try again.".to_string()
        }
        StepOutcome::Completed(Verification::Verified) => match &report.gesture {
            Some(gesture) => gesture.done(&shown_name),
            None => verified_summary(&shown_name, &operation),
        },
        StepOutcome::Completed(Verification::Unknown) => {
            format!("Sent to \"{shown_name}\", but no change was confirmed.")
        }
        StepOutcome::Unmatched | StepOutcome::Ambiguous => {
            "No matching control found in the active window.".to_string()
        }
    };
    let confirmation = match report.outcome {
        StepOutcome::NeedsConfirmation(impact) => Some(ConfirmationDetail {
            earlier: Progress::default(),
            impact,
            target: target.name,
            role: target.role,
            operation,
            clause: clause.to_string(),
            remaining: remaining.trim().to_string(),
            clarification,
            gesture: None,
            typed: typed.clone(),
        }),
        _ => None,
    };
    StepResult {
        outcome: report.outcome,
        message,
        clarification: None,
        confirmation,
        executed_any: matches!(report.outcome, StepOutcome::Completed(_)) || report.menu_opened,
        skipped_any: report.outcome == StepOutcome::Skipped,
        bounds: report.bounds,
        dialog: report.dialog,
        tour: None,
    }
}

const PREVIEW_TEXT_LIMIT: usize = 28;
/// A control's name is cut to this many characters in a hint, so the words after it,
/// which say what happened, always fit in the label.
pub(crate) const NAME_LIMIT: usize = 32;

/// A guide answer as a step that ran nothing, so it is logged as shown, never done.
fn guide_report(result: &StepResult, pointed: Option<Element>) -> Report {
    Report {
        outcome: result.outcome,
        before: Snapshot {
            version: 0,
            quality: TreeQuality::Usable,
            elements: Vec::new(),
        },
        target: pointed,
        operation: None,
        gesture: None,
        impact: None,
        bounds: result.bounds,
        approved: false,
        suggested: false,
        dialog: None,
        menu_opened: false,
        changed_while_waiting: false,
    }
}

/// What the overlay says while `operation` on `target` is about to run.
pub(crate) fn preview_text(target: &str, operation: &Operation) -> String {
    intent(&brief(target, NAME_LIMIT), operation)
}

/// What the outline says about the action the loop is about to run: the gesture's own
/// words for a gesture, else what the operation does to its target.
pub(crate) fn planned_text(planned: &Planned<'_>) -> String {
    match planned.gesture {
        Some(gesture) => gesture.doing(&brief(&planned.target.name, NAME_LIMIT)),
        None => preview_text(&planned.target.name, planned.operation),
    }
}

/// What the result says when Stop closed the question about `target`. A step that already
/// acted is said, so the result stays true.
pub(crate) fn stopped_at_question(target: &str, executed_any: bool) -> String {
    if executed_any {
        format!(
            "Stopped after an earlier step ran. \"{}\" was not run.",
            brief(target, NAME_LIMIT)
        )
    } else {
        "Stopped. Nothing was run.".to_owned()
    }
}

pub(crate) fn brief(text: &str, limit: usize) -> String {
    if text.chars().count() > limit {
        let head: String = text.chars().take(limit - 1).collect();
        format!("{}…", head.trim_end())
    } else {
        text.to_string()
    }
}

pub(crate) fn intent(target: &str, operation: &Operation) -> String {
    let shown = |text: &str| brief(text, PREVIEW_TEXT_LIMIT);
    match operation {
        Operation::Invoke => format!("Clicking \"{target}\""),
        Operation::DoubleClick => format!("Double-clicking \"{target}\""),
        Operation::Focus => format!("Focusing \"{target}\""),
        Operation::SetValue(text) if text.is_empty() => format!("Clearing \"{target}\""),
        Operation::SetValue(text) => format!("Typing \"{}\" into \"{target}\"", shown(text)),
        Operation::Append(text) | Operation::AppendSpoken(text) => {
            format!("Adding \"{}\" to \"{target}\"", shown(text))
        }
        Operation::Toggle => format!("Toggling \"{target}\""),
        Operation::Select => format!("Selecting \"{target}\""),
        Operation::Scroll { .. } => format!("Scrolling \"{target}\""),
        Operation::Explorer(_) => format!("Changing \"{target}\""),
    }
}

fn verified_summary(target: &str, operation: &Operation) -> String {
    match operation {
        Operation::Invoke => format!("Done: clicked \"{target}\"."),
        Operation::DoubleClick => format!("Done: double-clicked \"{target}\"."),
        Operation::Focus => format!("Done: focused \"{target}\"."),
        Operation::SetValue(text) if text.is_empty() => format!("Done: cleared \"{target}\"."),
        Operation::SetValue(_) => format!("Done: updated \"{target}\"."),
        Operation::Append(_) | Operation::AppendSpoken(_) => {
            format!("Done: appended to \"{target}\".")
        }
        Operation::Toggle => format!("Done: toggled \"{target}\"."),
        Operation::Select => format!("Done: selected \"{target}\"."),
        Operation::Scroll { .. } => format!("Done: scrolled \"{target}\"."),
        Operation::Explorer(_) => format!("Done: changed \"{target}\"."),
    }
}

#[cfg(test)]
#[path = "shell_gestures.rs"]
mod gesture_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use howlpc::{
        actions::{
            FixtureExecutor,
            contract::{Action, ActionError, ActionExecutor, Receipt},
        },
        core::contract::SplitScope,
        uia::{
            FixtureUi,
            contract::{Element, ElementRef, Role, TreeQuality, UiEvents, UiReader},
        },
    };
    use std::{cell::RefCell, rc::Rc};

    const SAVE_BOUNDS: Bounds = Bounds {
        left: 40,
        top: 60,
        right: 140,
        bottom: 92,
    };

    /// What a person watching the screen would see, in order.
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Seen {
        Preview(Preview),
        Acted(Operation),
    }

    type Log = Rc<RefCell<Vec<Seen>>>;

    /// A reader that knows where its controls are, as the live reader does.
    struct PlacedUi(FixtureUi);

    impl UiReader for PlacedUi {
        fn snapshot(&mut self) -> Snapshot {
            self.0.snapshot()
        }

        fn bounds(&mut self, element: ElementRef) -> Option<Bounds> {
            (element.id == 1).then_some(SAVE_BOUNDS)
        }

        fn value(&mut self, element: ElementRef) -> Option<String> {
            match element.id {
                11 => Some("Draft I want to keep".into()),
                _ => self.0.value(element),
            }
        }
    }

    /// An executor that is not flagged as a simulation, so the policy treats it as a
    /// live window.
    struct LiveLike {
        inner: FixtureExecutor,
        log: Log,
    }

    impl ActionExecutor for LiveLike {
        fn execute(&mut self, action: &Action, route: Route) -> Result<Receipt, ActionError> {
            self.log
                .borrow_mut()
                .push(Seen::Acted(action.operation.clone()));
            self.inner.execute(action, route)
        }
    }

    /// Records each preview and stops once \`allow\` actions have been shown.
    struct Watcher {
        log: Log,
        allow: usize,
    }

    impl Presenter for Watcher {
        fn waits(&self) -> u64 {
            0
        }
        fn stopped(&self) -> bool {
            false
        }

        fn paused(&self) -> bool {
            false
        }

        fn about_to_act(&mut self, preview: &Preview) -> Proceed {
            self.log.borrow_mut().push(Seen::Preview(preview.clone()));
            let go = self.allow > 0;
            self.allow = self.allow.saturating_sub(1);
            go.into()
        }
    }

    struct Silent;

    impl UiEvents for Silent {
        fn discard_pending(&mut self) {}

        fn next_event(&mut self, _timeout: Duration) -> Option<howlpc::uia::contract::UiEvent> {
            None
        }
    }

    fn form() -> Snapshot {
        fixture_snapshot(&[
            (1, Role::Button, "Save"),
            (2, Role::Edit, "File name"),
            (3, Role::Button, "Send"),
            (4, Role::Button, "Delete draft"),
            (5, Role::Button, "Pay now"),
            (6, Role::Button, "Install update"),
            (7, Role::Button, "Allow access"),
            (8, Role::Button, "Run as administrator"),
            (9, Role::Button, "Cancel"),
            (
                10,
                Role::Button,
                "Export the quarterly report to the shared finance folder",
            ),
            (11, Role::Edit, "Notes"),
            (12, Role::Edit, "Subject"),
            (13, Role::Button, "Paste"),
        ])
    }

    fn run_live(
        command: &str,
        allow: usize,
        approved: Option<&ConfirmationDetail>,
    ) -> (StepResult, Vec<Seen>) {
        let snapshot = form();
        let log = Log::default();
        let mut reader = PlacedUi(FixtureUi::new(snapshot.clone(), []));
        let mut events = FixtureUi::new(snapshot.clone(), []);
        let mut actions = LiveLike {
            inner: FixtureExecutor::new(snapshot, events.event_sink()),
            log: log.clone(),
        };
        let mut watcher = Watcher {
            log: log.clone(),
            allow,
        };
        let result = match approved {
            Some(confirmed) => execute_approved_in_window(
                &mut SplitScope {
                    reader: &mut reader,
                    events: &mut events,
                    actions: &mut actions,
                },
                &mut watcher,
                confirmed,
                None,
                Duration::from_millis(200),
            ),
            None => execute_command_in_window(
                &mut SplitScope {
                    reader: &mut reader,
                    events: &mut events,
                    actions: &mut actions,
                },
                &mut watcher,
                command,
                false,
                None,
                None,
                None,
                Duration::from_millis(200),
            ),
        };
        let seen = log.borrow().clone();
        (result, seen)
    }

    #[test]
    fn a_routine_action_on_a_live_window_is_outlined_then_runs_without_asking() {
        let (result, seen) = run_live("click Save", usize::MAX, None);
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(result.message, "Done: clicked \"Save\".");
        assert_eq!(result.confirmation, None);
        assert_eq!(result.bounds, Some(SAVE_BOUNDS));
        assert_eq!(
            seen,
            [
                Seen::Preview(Preview {
                    text: "Clicking \"Save\"".into(),
                    bounds: Some(SAVE_BOUNDS),
                    approved: false,
                }),
                Seen::Acted(Operation::Invoke),
            ]
        );

        let (typed, seen) = run_live("type quarterly report into File name", usize::MAX, None);
        assert_eq!(
            typed.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(typed.message, "Done: updated \"File name\".");
        assert_eq!(typed.bounds, None);
        assert_eq!(
            seen,
            [
                Seen::Preview(Preview {
                    text: "Typing \"quarterly report\" into \"File name\"".into(),
                    bounds: None,
                    approved: false,
                }),
                Seen::Acted(Operation::SetValue("quarterly report".into())),
            ]
        );
    }

    #[test]
    fn a_first_pass_command_types_in_front_only_when_the_user_turned_on_drive_and_still_asks_first()
    {
        struct Routes(FixtureExecutor, Rc<RefCell<Vec<Route>>>);
        impl ActionExecutor for Routes {
            fn execute(&mut self, action: &Action, route: Route) -> Result<Receipt, ActionError> {
                self.1.borrow_mut().push(route);
                self.0.execute(action, route)
            }
        }
        struct Driving(bool);
        impl Presenter for Driving {
            fn waits(&self) -> u64 {
                0
            }
            fn stopped(&self) -> bool {
                false
            }
            fn paused(&self) -> bool {
                false
            }
            fn about_to_act(&mut self, _preview: &Preview) -> Proceed {
                Proceed::Act
            }
            fn drive(&self) -> bool {
                self.0
            }
        }
        let run = |command: &str, presenter: &mut dyn Presenter| {
            let snapshot = form();
            let routes = Rc::default();
            let mut reader = PlacedUi(FixtureUi::new(snapshot.clone(), []));
            let mut events = FixtureUi::new(snapshot.clone(), []);
            let mut actions = Routes(
                FixtureExecutor::new(snapshot, events.event_sink()),
                Rc::clone(&routes),
            );
            let result = crate::planner::run_in_grammar(
                &mut SplitScope {
                    reader: &mut reader,
                    events: &mut events,
                    actions: &mut actions,
                },
                presenter,
                command,
                false,
                None,
                Duration::from_millis(200),
                &mut || panic!("a first-pass match"),
            );
            (result.outcome, routes.take())
        };
        let typed = StepOutcome::Completed(Verification::Verified);
        assert_eq!(
            run("type Hello into Subject", &mut NoPresenter),
            (typed, vec![Route::ForegroundAllowed]),
            "Drive is off unless the user turns it on"
        );
        assert_eq!(
            run("type Hello into Subject", &mut Driving(true)),
            (typed, vec![Route::Drive])
        );
        assert_eq!(
            run("type Hello into Notes", &mut Driving(true)),
            (StepOutcome::NeedsConfirmation(Impact::Delete), vec![]),
            "Drive still asks before replacing text"
        );
    }

    #[test]
    fn typing_over_a_field_that_holds_text_asks_as_delete_and_an_empty_field_does_not() {
        let (asked, seen) = run_live("type Hello into Notes", usize::MAX, None);
        assert_eq!(
            asked.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete)
        );
        assert_eq!(seen, [], "the text is not replaced before a yes");
        let detail = asked.confirmation.expect("the exact action to approve");
        let (approved, seen) = run_live("", usize::MAX, Some(&detail));
        assert_eq!(
            approved.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert!(
            matches!(&seen[..], [Seen::Preview(preview), Seen::Acted(Operation::SetValue(text))] if preview.approved && text == "Hello"),
            "{seen:?}"
        );

        let (typed, seen) = run_live("type Hello into Subject", usize::MAX, None);
        assert_eq!(
            typed.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(typed.confirmation, None);
        assert_eq!(
            seen.last(),
            Some(&Seen::Acted(Operation::SetValue("Hello".into())))
        );

        let (cleared, _) = run_live("clear Notes", usize::MAX, None);
        assert_eq!(
            cleared.outcome,
            StepOutcome::Completed(Verification::Verified),
            "clearing is what the user asked for"
        );
    }

    #[test]
    fn text_that_arrives_while_typing_is_outlined_is_asked_about_before_it_is_replaced() {
        type Shared = Rc<RefCell<String>>;
        struct Field(FixtureUi, Shared);
        impl UiReader for Field {
            fn snapshot(&mut self) -> Snapshot {
                self.0.snapshot()
            }
            fn value(&mut self, _element: ElementRef) -> Option<String> {
                Some(self.1.borrow().clone())
            }
        }
        struct LoadsDraft(Shared);
        impl Presenter for LoadsDraft {
            fn waits(&self) -> u64 {
                0
            }
            fn about_to_act(&mut self, _preview: &Preview) -> Proceed {
                *self.0.borrow_mut() = "Draft the app restored".into();
                Proceed::Act
            }
            fn stopped(&self) -> bool {
                false
            }
            fn paused(&self) -> bool {
                false
            }
        }
        let snapshot = fixture_snapshot(&[(1, Role::Edit, "Notes")]);
        let text = Shared::default();
        let log = Log::default();
        let mut reader = Field(FixtureUi::new(snapshot.clone(), []), text.clone());
        let mut events = FixtureUi::new(snapshot.clone(), []);
        let mut actions = LiveLike {
            inner: FixtureExecutor::new(snapshot, events.event_sink()),
            log: log.clone(),
        };
        let result = execute_command_in_window(
            &mut SplitScope {
                reader: &mut reader,
                events: &mut events,
                actions: &mut actions,
            },
            &mut LoadsDraft(text),
            "type Hello into Notes",
            false,
            None,
            None,
            None,
            Duration::from_millis(200),
        );
        assert_eq!(
            result.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete)
        );
        assert_eq!(*log.borrow(), [], "the restored draft is not replaced");
    }

    /// Text typed in a step skipped in preview was never typed, so the steps after it
    /// see the text typed before it, not the skipped text.
    #[test]
    fn a_step_skipped_in_preview_is_not_remembered_as_typed() {
        struct SkipsFirst {
            shown: usize,
            typed: Vec<Typed>,
        }
        impl Presenter for SkipsFirst {
            fn waits(&self) -> u64 {
                0
            }
            fn about_to_act(&mut self, _preview: &Preview) -> Proceed {
                self.shown += 1;
                if self.shown == 1 {
                    Proceed::Skip
                } else {
                    Proceed::Act
                }
            }
            fn stopped(&self) -> bool {
                false
            }
            fn paused(&self) -> bool {
                false
            }
            fn step_done(&mut self, _clause: &str, _report: &Report, typed: &Typed) {
                self.typed.push(typed.clone());
            }
        }
        let snapshot = form();
        let log = Log::default();
        let mut reader = PlacedUi(FixtureUi::new(snapshot.clone(), []));
        let mut events = FixtureUi::new(snapshot.clone(), []);
        let mut actions = LiveLike {
            inner: FixtureExecutor::new(snapshot, events.event_sink()),
            log: log.clone(),
        };
        let mut presenter = SkipsFirst {
            shown: 0,
            typed: Vec::new(),
        };
        execute_command_in_window(
            &mut SplitScope {
                reader: &mut reader,
                events: &mut events,
                actions: &mut actions,
            },
            &mut presenter,
            "type code4417 into Subject, then click Save",
            false,
            None,
            None,
            None,
            Duration::from_millis(200),
        );
        assert_eq!(presenter.typed.len(), 2, "{:?}", log.borrow());
        assert_eq!(presenter.typed[1], Typed::default(), "{:?}", log.borrow());
    }

    #[test]
    fn only_a_save_dialogs_file_name_box_is_typed_over_without_asking() {
        struct Held {
            ui: FixtureUi,
            save_dialog: bool,
        }
        impl UiReader for Held {
            fn snapshot(&mut self) -> Snapshot {
                self.ui.snapshot()
            }
            fn value(&mut self, _element: ElementRef) -> Option<String> {
                Some("Quarterly report.txt".into())
            }
            fn is_save_file_name(&mut self, _element: ElementRef) -> bool {
                self.save_dialog
            }
        }
        for (save_dialog, outcome) in [
            (true, StepOutcome::Completed(Verification::Verified)),
            (false, StepOutcome::NeedsConfirmation(Impact::Delete)),
        ] {
            let snapshot = fixture_snapshot(&[(1, Role::Edit, "File name")]);
            let mut reader = Held {
                ui: FixtureUi::new(snapshot.clone(), []),
                save_dialog,
            };
            let mut events = FixtureUi::new(snapshot.clone(), []);
            let mut actions = FixtureExecutor::new(snapshot, events.event_sink());
            let result = execute_command(
                &mut SplitScope {
                    reader: &mut reader,
                    events: &mut events,
                    actions: &mut actions,
                },
                "type notes.txt into File name",
                true,
                None,
                None,
                Duration::from_millis(200),
            );
            assert_eq!(result.outcome, outcome, "save dialog: {save_dialog}");
        }
    }

    #[test]
    fn send_delete_pay_install_and_permissions_ask_first_and_admin_stays_blocked() {
        for (name, impact) in [
            ("Send", Impact::Send),
            ("Delete draft", Impact::Delete),
            ("Pay now", Impact::Pay),
            ("Install update", Impact::Install),
            ("Allow access", Impact::Permissions),
        ] {
            let (asked, seen) = run_live(&format!("click {name}"), usize::MAX, None);
            assert_eq!(
                asked.outcome,
                StepOutcome::NeedsConfirmation(impact),
                "{name}"
            );
            assert_eq!(seen, [], "{name} must not be shown as running or be run");
            let detail = asked.confirmation.expect("the exact action to approve");
            assert_eq!(detail.target, name);

            let (approved, seen) = run_live("", usize::MAX, Some(&detail));
            assert_eq!(
                approved.outcome,
                StepOutcome::Completed(Verification::Verified),
                "{name}"
            );
            assert!(
                matches!(&seen[..], [Seen::Preview(preview), Seen::Acted(Operation::Invoke)] if preview.approved),
                "{name}: {seen:?}"
            );
        }

        let (blocked, seen) = run_live("click Run as administrator", usize::MAX, None);
        assert_eq!(blocked.outcome, StepOutcome::Blocked);
        assert_eq!(
            blocked.message,
            "Blocked: Howl never runs administrator actions."
        );
        assert_eq!(seen, []);
    }

    /// Notes what the loop reported for each step, as the tray's saved-task journal does.
    struct Reports(Vec<(StepOutcome, Option<String>)>);

    impl Presenter for Reports {
        fn waits(&self) -> u64 {
            0
        }
        fn stopped(&self) -> bool {
            false
        }

        fn paused(&self) -> bool {
            false
        }

        fn about_to_act(&mut self, _preview: &Preview) -> Proceed {
            Proceed::Act
        }

        fn reported(&mut self, _scope: &mut dyn Scope, report: &Report) {
            self.0.push((
                report.outcome,
                report.target.as_ref().map(|target| target.name.clone()),
            ));
        }
    }

    #[test]
    fn every_step_the_tray_runs_is_reported_once_with_its_target() {
        let snapshot = form();
        let mut reader = PlacedUi(FixtureUi::new(snapshot.clone(), []));
        let mut events = FixtureUi::new(snapshot.clone(), []);
        let mut actions = LiveLike {
            inner: FixtureExecutor::new(snapshot, events.event_sink()),
            log: Log::default(),
        };
        let mut reports = Reports(Vec::new());
        let result = execute_command_in_window(
            &mut SplitScope {
                reader: &mut reader,
                events: &mut events,
                actions: &mut actions,
            },
            &mut reports,
            "click Save and click Delete draft",
            false,
            None,
            None,
            None,
            Duration::from_millis(200),
        );
        assert_eq!(
            result.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete)
        );
        assert_eq!(
            reports.0,
            [
                (
                    StepOutcome::Completed(Verification::Verified),
                    Some("Save".into())
                ),
                (
                    StepOutcome::NeedsConfirmation(Impact::Delete),
                    Some("Delete draft".into())
                ),
            ]
        );
    }

    #[test]
    fn a_long_control_name_is_shortened_so_the_result_still_reads() {
        let (result, seen) = run_live(
            "click Export the quarterly report to the shared finance folder",
            usize::MAX,
            None,
        );
        assert_eq!(
            result.message,
            "Done: clicked \"Export the quarterly report to…\"."
        );
        assert!(
            matches!(&seen[..], [Seen::Preview(preview), Seen::Acted(Operation::Invoke)]
                if preview.text == "Clicking \"Export the quarterly report to…\""),
            "{seen:?}"
        );
    }

    #[test]
    fn a_question_stopped_after_a_step_ran_says_that_it_ran() {
        let (result, _) = run_live("click Save and click Delete draft", 2, None);
        assert!(matches!(result.outcome, StepOutcome::NeedsConfirmation(_)));
        assert!(result.executed_any);
        let target = &result.confirmation.as_ref().unwrap().target;
        assert_eq!(
            stopped_at_question(target, result.executed_any),
            "Stopped after an earlier step ran. \"Delete draft\" was not run."
        );
        assert_eq!(
            stopped_at_question("Delete", false),
            "Stopped. Nothing was run."
        );
    }

    #[test]
    fn a_blocked_later_step_does_not_deny_the_earlier_one() {
        let (result, _) = run_live(
            "click Save then click Run as administrator",
            usize::MAX,
            None,
        );
        assert_eq!(result.outcome, StepOutcome::Blocked);
        assert!(result.executed_any, "Save ran before the block: {result:?}");
        let said = crate::reply_speech::sentence(
            Some(result.outcome),
            crate::reply_speech::step_outcome(result.outcome, result.executed_any),
            false,
        );
        assert_eq!(said, crate::reply_speech::ADMIN_AFTER_RUN);
        assert!(!said.contains("Nothing was run"), "{said}");
    }

    #[test]
    fn a_typed_blocked_later_step_is_spoken_through_the_grammar_path() {
        // The typed path delivers the step's sentence, then the task's reply, which
        // the grammar path leaves empty: that empty reply must not wipe the sentence.
        let said = |command: &str| {
            let (result, _) = run_live(command, usize::MAX, None);
            let step = crate::reply_speech::step_outcome(result.outcome, result.executed_any);
            let delivered = crate::reply_speech::delivered(step, None);
            crate::reply_speech::sentence(Some(result.outcome), delivered, false)
        };
        let chained = said("click Save then click Run as administrator");
        assert_eq!(chained, crate::reply_speech::ADMIN_AFTER_RUN);
        assert!(!chained.contains("Nothing was run"), "{chained}");
        assert_eq!(
            said("click Run as administrator"),
            crate::reply_speech::ADMIN,
            "a single administrator click says the administrator reason"
        );
    }

    #[test]
    fn stopping_while_an_action_is_only_shown_means_it_never_runs() {
        let (stopped, seen) = run_live("click Save", 0, None);
        assert_eq!(stopped.outcome, StepOutcome::Stopped);
        assert_eq!(stopped.message, "Stopped before acting on \"Save\".");
        assert!(!stopped.executed_any);
        assert!(matches!(&seen[..], [Seen::Preview(_)]), "{seen:?}");

        let (midway, seen) = run_live("click Save and click Cancel", 1, None);
        assert_eq!(midway.outcome, StepOutcome::Stopped);
        assert_eq!(midway.message, "Stopped before acting on \"Cancel\".");
        assert!(midway.executed_any);
        assert!(
            matches!(
                &seen[..],
                [
                    Seen::Preview(_),
                    Seen::Acted(Operation::Invoke),
                    Seen::Preview(_)
                ]
            ),
            "{seen:?}"
        );
    }

    #[test]
    fn a_typed_click_on_paste_is_refused_with_the_password_wording_when_the_focus_is_unknown() {
        let (refused, seen) = run_live("click Paste", usize::MAX, None);
        assert_eq!(refused.outcome, StepOutcome::PasswordField);
        assert_eq!(refused.message, secret_field::PASSWORD_REFUSAL);
        assert!(!refused.executed_any);
        assert!(seen.is_empty(), "nothing was outlined or run: {seen:?}");
    }

    #[test]
    fn an_action_the_app_does_not_confirm_is_reported_as_sent_not_done() {
        let snapshot = form();
        let mut reader = FixtureUi::new(snapshot.clone(), []);
        let sink = FixtureUi::new(snapshot.clone(), []);
        let mut actions = FixtureExecutor::new(snapshot, sink.event_sink());
        let result = execute_command_in_window(
            &mut SplitScope {
                reader: &mut reader,
                events: &mut Silent,
                actions: &mut actions,
            },
            &mut NoPresenter,
            "click Save",
            false,
            None,
            None,
            None,
            Duration::from_millis(50),
        );
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Unknown)
        );
        assert_eq!(
            result.message,
            "Sent to \"Save\", but no change was confirmed."
        );
        assert!(result.executed_any);
    }

    #[test]
    fn a_long_typed_value_is_shortened_in_the_preview() {
        let text = intent(
            "Notes",
            &Operation::SetValue("the quick brown fox jumps over the lazy dog".into()),
        );
        assert_eq!(
            text,
            "Typing \"the quick brown fox jumps o…\" into \"Notes\""
        );
        assert_eq!(
            intent("Notes", &Operation::SetValue(String::new())),
            "Clearing \"Notes\""
        );
    }

    fn fixture_snapshot(items: &[(u64, Role, &str)]) -> Snapshot {
        Snapshot {
            version: 1,
            quality: TreeQuality::Usable,
            elements: items
                .iter()
                .map(|&(id, role, name)| Element {
                    reference: ElementRef { snapshot: 1, id },
                    role,
                    name: name.into(),
                })
                .collect(),
        }
    }

    fn run_fixture(
        snapshot: Snapshot,
        command: &str,
        pending: Option<&PendingClarification>,
        approved: Option<&ConfirmationDetail>,
    ) -> StepResult {
        let mut reader = FixtureUi::new(snapshot.clone(), []);
        let mut events = FixtureUi::new(snapshot.clone(), []);
        let mut actions = FixtureExecutor::new(snapshot, events.event_sink());
        execute_command(
            &mut SplitScope {
                reader: &mut reader,
                events: &mut events,
                actions: &mut actions,
            },
            command,
            true,
            pending,
            approved,
            Duration::from_millis(200),
        )
    }

    #[test]
    fn a_typed_click_on_the_format_menu_runs_but_formatting_a_disk_asks() {
        let notepad = fixture_snapshot(&[
            (1, Role::Other, "Format"),
            (2, Role::Other, "Format Painter"),
        ]);
        for command in ["click Format", "click Format Painter"] {
            let result = run_fixture(notepad.clone(), command, None, None);
            assert_eq!(
                result.outcome,
                StepOutcome::Completed(Verification::Verified),
                "{command}"
            );
            assert_eq!(result.confirmation, None, "{command}");
        }
        let explorer = fixture_snapshot(&[
            (1, Role::Other, "Format..."),
            (2, Role::Button, "Format USB Drive (E:)"),
            (3, Role::Button, "Format Code (E:)"),
        ]);
        let format_prompt = fixture_snapshot(&[
            (1, Role::Button, "Yes"),
            (2, Role::Other, "Format?"),
            (3, Role::Other, "USB Drive (E:)"),
        ]);
        let result = run_fixture(format_prompt, "click Yes", None, None);
        assert_eq!(
            result.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete)
        );
        let disks_and_volumes = fixture_snapshot(&[(1, Role::Button, "Format")]);
        let result = run_fixture(disks_and_volumes, "click Format", None, None);
        assert_eq!(
            result.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete)
        );
        for command in [
            "click Format...",
            "click Format USB Drive",
            "click Format Code",
        ] {
            let result = run_fixture(explorer.clone(), command, None, None);
            assert_eq!(
                result.outcome,
                StepOutcome::NeedsConfirmation(Impact::Delete),
                "{command}"
            );
        }
    }

    #[test]
    fn tray_dictation_keeps_explorer_phrases_in_the_value() {
        let snapshot = fixture_snapshot(&[(1, Role::Edit, "Notes")]);
        for text in [
            "meeting notes then create a checklist",
            "meeting notes then create folder Receipts",
        ] {
            let result = run_fixture(snapshot.clone(), &format!("type {text}"), None, None);
            assert_eq!(
                result.outcome,
                StepOutcome::Completed(Verification::Verified)
            );
            assert_eq!(next_clause(&format!("type {text}"), &snapshot).1, "");
        }
    }

    #[test]
    fn runs_spoken_steps_by_partial_name_and_asks_clarifying_question_when_ambiguous() {
        let wiki = fixture_snapshot(&[
            (1, Role::Edit, "Search Wikipedia"),
            (2, Role::Button, "Save response"),
        ]);
        let result = run_fixture(wiki, "search Rust", None, None);
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert!(result.message.contains("Search Wikipedia"));
        assert!(result.clarification.is_none());

        let ambiguous = fixture_snapshot(&[
            (1, Role::Edit, "Address and search bar"),
            (2, Role::Edit, "Search Wikipedia"),
            (3, Role::Button, "Save"),
        ]);
        let ask = run_fixture(ambiguous.clone(), "search Rust", None, None);
        assert_eq!(ask.outcome, StepOutcome::Ambiguous);
        assert_eq!(
            ask.message,
            "Which one: \"Address and search bar\" or \"Search Wikipedia\"?"
        );
        let pending = ask.clarification.expect("stores pending clarification");
        let resolved = run_fixture(ambiguous, "Wikipedia", Some(&pending), None);
        assert_eq!(
            resolved.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert!(resolved.message.contains("Search Wikipedia"));
        assert!(resolved.clarification.is_none());

        // Resuming remaining spoken clauses after clarifying an earlier ambiguous clause.
        let chained = fixture_snapshot(&[
            (1, Role::Button, "Search Wikipedia"),
            (2, Role::Button, "Search docs"),
            (3, Role::Button, "Save"),
        ]);
        let ask_chained = run_fixture(chained.clone(), "click Search and click Save", None, None);
        assert_eq!(ask_chained.outcome, StepOutcome::Ambiguous);
        let pending_chained = ask_chained
            .clarification
            .expect("stores pending clarification with remaining clause");
        assert_eq!(pending_chained.remaining, "click Save");
        let resumed = run_fixture(chained, "Wikipedia", Some(&pending_chained), None);
        assert_eq!(
            resumed.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert!(resumed.message.contains("Save"));
        assert!(resumed.executed_any);
        assert!(resumed.clarification.is_none());
    }

    #[test]
    fn spoken_sensitive_actions_require_explicit_approval_and_blocked_stay_blocked() {
        let snap = fixture_snapshot(&[
            (1, Role::Button, "Delete draft"),
            (2, Role::Button, "Delete all"),
            (3, Role::Button, "Run as administrator"),
            (4, Role::Button, "Save"),
        ]);
        let unapproved = run_fixture(
            snap.clone(),
            "click Delete draft and click Delete all",
            None,
            None,
        );
        assert_eq!(
            unapproved.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete)
        );
        let detail = unapproved
            .confirmation
            .expect("returns confirmation detail for spoken sensitive action");
        assert_eq!(detail.target, "Delete draft");
        assert_eq!(detail.impact, Impact::Delete);
        assert_eq!(detail.remaining, "click Delete all");

        // Approving the first sensitive action must NOT approve the second sensitive action.
        let mut reader = FixtureUi::new(snap.clone(), []);
        let mut events = FixtureUi::new(snap.clone(), []);
        let mut actions = FixtureExecutor::new(snap.clone(), events.event_sink());
        let after_first = execute_approved(
            &mut SplitScope {
                reader: &mut reader,
                events: &mut events,
                actions: &mut actions,
            },
            &detail,
            Duration::from_millis(200),
        );
        assert_eq!(
            after_first.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete)
        );
        assert!(after_first.executed_any);
        let second = after_first
            .confirmation
            .expect("second sensitive clause asks for its own confirmation");
        assert_eq!(second.target, "Delete all");

        // A later unmatched clause marks executed_any so callers do not retry earlier verified steps.
        let partial_miss = run_fixture(snap.clone(), "click Save and click Missing", None, None);
        assert_eq!(partial_miss.outcome, StepOutcome::Unmatched);
        assert!(partial_miss.executed_any);

        let blocked = run_fixture(snap, "click run as administrator", None, Some(&detail));
        assert_eq!(blocked.outcome, StepOutcome::Blocked);
    }

    #[test]
    fn tray_executes_spoken_edit_targeting_active_notepad_window_even_when_misheard() {
        let snap = fixture_snapshot(&[(1, Role::Edit, "Text Editor"), (2, Role::Button, "File")]);
        let mut reader = FixtureUi::new(snap.clone(), []);
        let mut events = FixtureUi::new(snap.clone(), []);
        let mut actions = FixtureExecutor::new(snap, events.event_sink());
        let result = execute_command_in_window(
            &mut SplitScope {
                reader: &mut reader,
                events: &mut events,
                actions: &mut actions,
            },
            &mut NoPresenter,
            "type hello world inside the not bad",
            true,
            None,
            None,
            Some("Untitled - Notepad"),
            Duration::from_millis(200),
        );
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert!(result.message.contains("Text Editor"), "{}", result.message);

        // Approved sensitive action (and remaining spoken clause) retains the active window title.
        let sensitive_snap = fixture_snapshot(&[
            (1, Role::Edit, "Text Editor"),
            (2, Role::Button, "Delete draft"),
        ]);
        let mut reader = FixtureUi::new(sensitive_snap.clone(), []);
        let mut events = FixtureUi::new(sensitive_snap.clone(), []);
        let mut actions = FixtureExecutor::new(sensitive_snap.clone(), events.event_sink());
        let pending = execute_command_in_window(
            &mut SplitScope {
                reader: &mut reader,
                events: &mut events,
                actions: &mut actions,
            },
            &mut NoPresenter,
            "click Delete draft and type hello world inside the not bad",
            true,
            None,
            None,
            Some("Untitled - Notepad"),
            Duration::from_millis(200),
        );
        assert_eq!(
            pending.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete)
        );
        let detail = pending.confirmation.expect("returns confirmation detail");
        let mut reader = FixtureUi::new(sensitive_snap.clone(), []);
        let mut events = FixtureUi::new(sensitive_snap.clone(), []);
        let mut actions = FixtureExecutor::new(sensitive_snap, events.event_sink());
        let resumed = execute_approved_in_window(
            &mut SplitScope {
                reader: &mut reader,
                events: &mut events,
                actions: &mut actions,
            },
            &mut NoPresenter,
            &detail,
            Some("Untitled - Notepad"),
            Duration::from_millis(200),
        );
        assert_eq!(
            resumed.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert!(
            resumed.message.contains("Text Editor"),
            "{}",
            resumed.message
        );
    }

    /// A window whose "Clean up" button opens a standard delete-confirmation dialog. It
    /// notes each call the instruction loop makes on it, apart from reading.
    struct CleanUpWindow {
        in_dialog: bool,
        opening: bool,
        pending: Vec<howlpc::uia::contract::UiEvent>,
        calls: Vec<String>,
    }

    impl CleanUpWindow {
        fn new() -> Self {
            Self {
                in_dialog: false,
                opening: false,
                pending: Vec::new(),
                calls: Vec::new(),
            }
        }
    }

    impl UiReader for CleanUpWindow {
        fn snapshot(&mut self) -> Snapshot {
            if self.in_dialog {
                let mut dialog = fixture_snapshot(&[
                    (1, Role::Other, "These 3 files will be permanently deleted."),
                    (2, Role::Button, "OK"),
                    (3, Role::Button, "Cancel"),
                ]);
                dialog.version = 2;
                for element in &mut dialog.elements {
                    element.reference.snapshot = 2;
                }
                dialog
            } else {
                fixture_snapshot(&[(1, Role::Button, "Clean up"), (2, Role::Button, "Save")])
            }
        }

        fn bounds(&mut self, element: ElementRef) -> Option<Bounds> {
            self.calls.push(format!("bounds {}", element.id));
            None
        }
    }

    impl UiEvents for CleanUpWindow {
        fn discard_pending(&mut self) {
            self.calls.push("discard_pending".into());
            self.pending.clear();
        }

        fn next_event(&mut self, _timeout: Duration) -> Option<howlpc::uia::contract::UiEvent> {
            self.pending.pop()
        }
    }

    impl Scope for CleanUpWindow {
        fn execute(&mut self, action: &Action, _route: Route) -> Result<Receipt, ActionError> {
            let current = self.snapshot();
            let element = current
                .elements
                .iter()
                .find(|element| element.reference == action.target)
                .ok_or(ActionError::StaleTarget)?;
            self.calls.push(format!("execute {}", element.name));
            self.opening = !self.in_dialog && element.name == "Clean up";
            let expected = howlpc::uia::contract::UiEvent {
                source: action.target,
                kind: howlpc::uia::contract::ChangeKind::Invoked,
            };
            self.pending.push(expected);
            Ok(Receipt { expected })
        }

        fn title(&mut self) -> Option<String> {
            Some(if self.in_dialog { "Clean up" } else { "Files" }.into())
        }

        fn before_action(&mut self, _action: &Action, target: &Element) {
            self.calls.push(format!("before_action {}", target.name));
        }

        fn follow_dialog(&mut self) -> Option<String> {
            self.calls.push("follow_dialog".into());
            if std::mem::take(&mut self.opening) {
                self.in_dialog = true;
                return Some("Clean up".into());
            }
            None
        }
    }

    #[test]
    fn the_tray_follows_a_dialog_its_click_opened_and_asks_for_its_risky_ok() {
        let mut window = CleanUpWindow::new();
        let log = Log::default();
        let mut watcher = Watcher {
            log: log.clone(),
            allow: usize::MAX,
        };
        let asked = execute_command_in_window(
            &mut window,
            &mut watcher,
            "click Clean up and click OK",
            false,
            None,
            None,
            None,
            Duration::from_millis(200),
        );
        assert_eq!(
            asked.outcome,
            StepOutcome::NeedsConfirmation(Impact::Delete),
            "{}",
            asked.message
        );
        assert!(asked.executed_any);
        assert_eq!(asked.dialog.as_deref(), Some("Clean up"));
        assert_eq!(asked.message, "Confirm \"OK\" to run.");
        let detail = asked.confirmation.expect("OK in the dialog asks first");
        assert_eq!(detail.target, "OK");
        assert_eq!(
            log.borrow().as_slice(),
            [Seen::Preview(Preview {
                text: "Clicking \"Clean up\"".into(),
                bounds: None,
                approved: false,
            })]
        );

        let approved = execute_approved_in_window(
            &mut window,
            &mut watcher,
            &detail,
            None,
            Duration::from_millis(200),
        );
        assert_eq!(
            approved.outcome,
            StepOutcome::Completed(Verification::Verified)
        );
        assert_eq!(approved.message, "Done: clicked \"OK\".");
        assert_eq!(
            window.calls.iter().filter(|c| *c == "execute OK").count(),
            1
        );
    }

    /// The tray runs its steps through the core instruction loop, not a copy of it: the
    /// scope sees exactly the calls the loop makes when it is run directly.
    #[test]
    fn the_tray_and_the_core_loop_make_the_same_calls_on_the_window() {
        let mut through_tray = CleanUpWindow::new();
        let result = execute_command(
            &mut through_tray,
            "click Clean up",
            false,
            None,
            None,
            Duration::from_millis(200),
        );
        assert_eq!(
            result.outcome,
            StepOutcome::Completed(Verification::Verified)
        );

        let mut through_core = CleanUpWindow::new();
        let resolver = SpeechResolver::default().with_window_title("Files");
        let report = InstructionLoop {
            scope: &mut through_core,
            safety: &FixedPolicy,
            verifier: &mut EventVerifier,
            operator: &mut howlpc::core::contract::NoOperator,
            settings: tray_settings(Duration::from_millis(200), false),
        }
        .run(Step::command("click Clean up", &resolver));
        assert_eq!(report.outcome, result.outcome);
        assert_eq!(report.dialog, result.dialog);
        assert_eq!(through_tray.calls, through_core.calls);
        assert!(
            through_tray.calls.contains(&"follow_dialog".to_string()),
            "{:?}",
            through_tray.calls
        );
    }

    fn falls_short(snapshot: Snapshot, command: &str) -> bool {
        let mut reader = FixtureUi::new(snapshot.clone(), []);
        let mut events = FixtureUi::new(snapshot.clone(), []);
        let mut actions = FixtureExecutor::new(snapshot, events.event_sink());
        grammar_falls_short(
            &mut SplitScope {
                reader: &mut reader,
                events: &mut events,
                actions: &mut actions,
            },
            command,
        )
        .1
    }

    fn notepad() -> Snapshot {
        fixture_snapshot(&[
            (1, Role::Edit, "Text Editor"),
            (2, Role::Other, "File"),
            (3, Role::Other, "Edit"),
            (4, Role::Other, "Format"),
            (5, Role::Other, "View"),
            (6, Role::Other, "Help"),
        ])
    }

    #[test]
    fn a_chain_with_a_clause_the_grammar_cannot_reach_falls_short_before_anything_acts() {
        assert!(falls_short(
            notepad(),
            "type Hello from Howl, then click Word Wrap"
        ));
        assert!(falls_short(
            notepad(),
            "type Hello from Howl, then open the Insert menu and choose Table"
        ));
        assert!(falls_short(notepad(), "click Frobnicate then click Format"));
        // After a click the next control may appear, but no screen can run wording the
        // grammar does not have.
        assert!(falls_short(
            notepad(),
            "click Format, then scroll to the bottom"
        ));
        assert!(falls_short(
            notepad(),
            "click Format, then set the font size"
        ));
    }

    #[test]
    fn a_chain_the_grammar_can_carry_stays_with_the_grammar() {
        assert!(!falls_short(
            notepad(),
            "type Hello from Howl into Text Editor, then click Format"
        ));
        assert!(!falls_short(
            notepad(),
            "type Hello from Howl, then open the Format menu and choose Font"
        ));
        // A click may open the dialog that holds the next clause's control.
        let saving = fixture_snapshot(&[(1, Role::Button, "Save as"), (2, Role::Edit, "Notes")]);
        assert!(!falls_short(
            saving,
            "click Save as, then type todo.txt into File name"
        ));
        assert!(!falls_short(
            notepad(),
            "type Hello from Howl, then open the Format menu, then choose Font"
        ));
        assert!(!falls_short(
            notepad(),
            "click Format, then click Word Wrap"
        ));
        // A scroll can bring the next control into view.
        assert!(!falls_short(
            notepad(),
            "scroll down in Text Editor, then click Quarterly report"
        ));
        // On a tree that cannot be read yet, only a single clause is the grammar's.
        let unread = Snapshot {
            quality: TreeQuality::Unavailable,
            ..notepad()
        };
        assert!(falls_short(
            unread.clone(),
            "type Hello from Howl, then click Word Wrap"
        ));
        assert!(!falls_short(unread, "click Save"));
        // One clause is the grammar's to run and report.
        assert!(!falls_short(notepad(), "select all the text and delete it"));
        assert!(!falls_short(notepad(), "click Frobnicate"));
    }

    #[test]
    fn a_clause_after_a_click_that_resolves_on_the_screen_stays_with_the_grammar() {
        let editor = fixture_snapshot(&[
            (1, Role::Button, "Save"),
            (2, Role::Edit, "Text Editor"),
            (3, Role::Button, "+"),
        ]);
        assert!(!falls_short(editor.clone(), "click Save, then click +"));
        assert!(!falls_short(
            editor,
            "click Save, then ty hi into Text Editor"
        ));
        let calculator = fixture_snapshot(&[
            (1, Role::Button, "7"),
            (2, Role::Button, "+"),
            (3, Role::Button, "3"),
            (4, Role::Button, "="),
        ]);
        assert!(!falls_short(
            calculator,
            "click 7, then click +, then click 3, then click ="
        ));
    }
    #[test]
    fn a_refused_background_typing_says_it_would_take_the_screen() {
        struct Refusing;

        impl ActionExecutor for Refusing {
            fn execute(&mut self, _: &Action, _: Route) -> Result<Receipt, ActionError> {
                Err(ActionError::NoFocusSafeWay)
            }
        }

        let snapshot = form();
        let mut reader = PlacedUi(FixtureUi::new(snapshot.clone(), []));
        let mut events = FixtureUi::new(snapshot.clone(), []);
        let mut actions = Refusing;
        let mut watcher = Watcher {
            log: Log::default(),
            allow: usize::MAX,
        };
        let result = execute_command_in_window(
            &mut SplitScope {
                reader: &mut reader,
                events: &mut events,
                actions: &mut actions,
            },
            &mut watcher,
            "append \"draft\" to Notes",
            false,
            None,
            None,
            None,
            Duration::from_millis(200),
        );
        assert_eq!(
            result.outcome,
            StepOutcome::ActionFailed(ActionError::NoFocusSafeWay)
        );
        assert_eq!(
            result.message,
            "Howl can't type here without taking over your screen."
        );
    }
}
