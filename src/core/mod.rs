pub mod contract;

use crate::{
    actions::{
        contract::{Action, ActionError, Operation, Receipt, Route},
        gesture::{self, Gesture, GestureError, GestureOperator, GestureStop, GestureWords, Guard},
    },
    commands::speech::{SpeechResolver, next_clause},
    safety::{
        assess_resolved_target,
        contract::{Decision, Impact, Proposal},
        secret_field::check_click_into_focus,
        typing_impact, with_typing,
    },
    skills::contract::{ReplayResolution, Skill, SkillReplayer, SkillStep},
    uia::contract::{Bounds, Element, ElementRef, Snapshot, UiEvent, UiEvents, UiReader},
    verification::contract::Verification,
};
use contract::{
    AfterWait, Engine, InstructionLoop, NoOperator, Operator, Planned, Proceed, Report, Resolved,
    Scope, Settings, SkillOutcome, SkillStop, SplitScope, Stage, Step, StepOutcome,
};
use std::time::{Duration, Instant};

const POSTCONDITION_POLL: Duration = Duration::from_millis(50);

impl Engine<'_> {
    pub fn run_step(&mut self, command: &str, timeout: Duration) -> StepOutcome {
        let snapshot = self.reader.snapshot();
        let commands = self.commands;
        self.run_on(snapshot, Step::command(command, commands), timeout)
    }

    /// Execute the final transcript in order, resolving each clause from a fresh
    /// snapshot. Stop unless the current clause was allowed and verified.
    pub fn run_spoken_request(
        &mut self,
        transcript: &str,
        resolver: &SpeechResolver<'_>,
        timeout: Duration,
    ) -> Vec<StepOutcome> {
        let mut outcomes = Vec::new();
        let mut remaining = transcript.trim();
        while !remaining.is_empty() {
            let snapshot = self.reader.snapshot();
            let (clause, tail) = next_clause(remaining, &snapshot);
            let outcome = self.run_on(snapshot, Step::command(clause, resolver), timeout);
            outcomes.push(outcome);
            if outcome != StepOutcome::Completed(Verification::Verified) {
                break;
            }
            remaining = tail;
        }
        outcomes
    }

    /// Replay a saved skill with no model: every action passes safety and must verify,
    /// and every postcondition must hold within `timeout`, or replay stops at that step.
    pub fn run_skill(
        &mut self,
        replayer: &dyn SkillReplayer,
        skill: &Skill,
        parameters: &[(&str, &str)],
        timeout: Duration,
    ) -> SkillOutcome {
        for (index, step) in skill.steps.iter().enumerate() {
            let stop = |reason| SkillOutcome::Stopped {
                step: index,
                reason,
            };
            let (snapshot, resolution) =
                self.resolve_skill_step(replayer, step, parameters, timeout);
            let action = match resolution {
                ReplayResolution::Check(true) => continue,
                ReplayResolution::Check(false) => return stop(SkillStop::PostconditionFailed),
                ReplayResolution::Unresolved => return stop(SkillStop::Unresolved),
                ReplayResolution::Action(_) if matches!(step, SkillStep::CheckPresent(_)) => {
                    return stop(SkillStop::Unresolved);
                }
                ReplayResolution::Action(action) => action,
            };
            let proposal = Proposal {
                action,
                impact: Impact::Routine,
            };
            let step = Step::new(move |_: &Snapshot| Resolved::Proposal(proposal.clone()));
            let reason = match self.run_on(snapshot, step, timeout) {
                StepOutcome::Completed(Verification::Verified) => continue,
                StepOutcome::Completed(Verification::Unknown) => SkillStop::Unverified,
                StepOutcome::NeedsConfirmation(impact) => SkillStop::NeedsConfirmation(impact),
                // The engine outlines nothing, so `Stopped` and `Skipped` cannot come
                // back from it.
                StepOutcome::Blocked
                | StepOutcome::Stopped
                | StepOutcome::Skipped
                | StepOutcome::PasswordField => SkillStop::Blocked,
                StepOutcome::ActionFailed(error) => SkillStop::ActionFailed(error),
                StepOutcome::Unmatched
                | StepOutcome::Ambiguous
                | StepOutcome::Shown
                | StepOutcome::UnreadWindow => SkillStop::Unresolved,
            };
            return stop(reason);
        }
        SkillOutcome::Completed
    }

    fn resolve_skill_step(
        &mut self,
        replayer: &dyn SkillReplayer,
        step: &SkillStep,
        parameters: &[(&str, &str)],
        timeout: Duration,
    ) -> (Snapshot, ReplayResolution) {
        let deadline = Instant::now() + timeout;
        loop {
            let snapshot = self.reader.snapshot();
            let resolution = replayer.resolve_step(step, &snapshot, parameters);
            let now = Instant::now();
            if resolution != ReplayResolution::Check(false) || now >= deadline {
                return (snapshot, resolution);
            }
            std::thread::sleep(POSTCONDITION_POLL.min(deadline - now));
        }
    }

    /// Run one step through the shared instruction loop. The engine asks nobody, so a
    /// sensitive action stops with `NeedsConfirmation`.
    fn run_on(&mut self, snapshot: Snapshot, step: Step<'_>, timeout: Duration) -> StepOutcome {
        let mut scope = SplitScope {
            reader: &mut *self.reader,
            events: &mut *self.events,
            actions: &mut *self.actions,
        };
        InstructionLoop {
            scope: &mut scope,
            safety: self.safety,
            verifier: &mut *self.verifier,
            operator: &mut NoOperator,
            settings: Settings {
                route: Route::BackgroundOnly,
                confirm_live: true,
                timeout,
            },
        }
        .run_on(snapshot, step)
        .outcome
    }
}

impl InstructionLoop<'_> {
    /// Run one step against a fresh snapshot of the scope. This is the one entry point
    /// the tray, the CLI, the engine, the planner and replay share.
    pub fn run(&mut self, step: Step<'_>) -> Report {
        let snapshot = self.scope.snapshot();
        self.run_on(snapshot, step)
    }

    /// Run one step against `snapshot`, which must come from this scope.
    pub fn run_on(&mut self, snapshot: Snapshot, mut step: Step<'_>) -> Report {
        let mut report = Report {
            outcome: StepOutcome::Unmatched,
            before: snapshot,
            target: None,
            operation: None,
            gesture: None,
            impact: None,
            bounds: None,
            approved: false,
            suggested: false,
            dialog: None,
            menu_opened: false,
            changed_while_waiting: false,
        };
        let (proposal, suggested) = match step.resolve(&report.before) {
            Resolved::Proposal(proposal) => (proposal, false),
            Resolved::Suggested(action) => (
                Proposal {
                    action,
                    impact: Impact::Routine,
                },
                true,
            ),
            Resolved::Gesture(gesture) => return self.run_gesture(report, gesture),
            Resolved::Ambiguous => {
                report.outcome = StepOutcome::Ambiguous;
                return report;
            }
            Resolved::Unmatched => return report,
        };
        self.operator.stage(Stage::Resolved);
        report.suggested = suggested;
        report.operation = Some(proposal.action.operation.clone());
        let require_confirmation =
            suggested || (self.settings.confirm_live && !self.scope.is_simulated());
        let (mut proposal, element) =
            match assess_resolved_target(&report.before, proposal, require_confirmation) {
                Ok((proposal, element)) => (proposal, element.clone()),
                Err(error) => {
                    report.outcome = StepOutcome::ActionFailed(error);
                    return report;
                }
            };
        let mut target = proposal.action.target;
        if self.pastes_into_password(&element, &proposal.action.operation) {
            report.target = Some(element);
            report.outcome = StepOutcome::PasswordField;
            return report;
        }
        let typing = typing_impact(&proposal.action.operation, &mut *self.scope, target);
        proposal.impact = with_typing(proposal.impact, typing);
        report.target = Some(element.clone());
        report.impact = Some(proposal.impact);

        let decision = self.safety.assess(&proposal);
        self.operator.stage(Stage::Checked(decision));
        match decision {
            Decision::Allow => {}
            Decision::Block => {
                report.bounds = self.scope.bounds(target);
                report.outcome = StepOutcome::Blocked;
                return report;
            }
            Decision::Confirm(impact) => {
                let bounds = self.scope.bounds(target);
                let planned = Planned {
                    impact,
                    ..planned(&element, &proposal, bounds, false)
                };
                if !self.operator.confirm(&planned) {
                    report.bounds = bounds;
                    report.outcome = StepOutcome::NeedsConfirmation(impact);
                    return report;
                }
                report.approved = true;
            }
        }

        // The identity of the target, kept so it can be found again when the outline
        // waits for the user, in a preview or a pause, while the screen may change.
        let mut bounds = self.scope.bounds(target);
        let mut fresh_element: Option<Element> = None;
        let shown =
            self.operator
                .about_to_act(&planned(&element, &proposal, bounds, report.approved));
        if let Some(outcome) = held_back(shown) {
            report.bounds = bounds;
            report.outcome = outcome;
            return report;
        }
        // The field may have filled in while the action was outlined, which can add a
        // question even to a step already approved as something else.
        let typing = typing_impact(&proposal.action.operation, &mut *self.scope, target);
        let impact = with_typing(proposal.impact, typing);
        if impact != proposal.impact {
            proposal.impact = impact;
            report.impact = Some(proposal.impact);
            if let Decision::Confirm(impact) = self.safety.assess(&proposal) {
                let planned = Planned {
                    impact,
                    ..planned(&element, &proposal, bounds, false)
                };
                if !self.operator.confirm(&planned) {
                    report.bounds = bounds;
                    report.outcome = StepOutcome::NeedsConfirmation(impact);
                    return report;
                }
                report.approved = true;
                // The user may have paused or stopped the task while the field was
                // read again; an approved step still waits for Continue or Stop.
                let approved = Planned {
                    approved: true,
                    ..planned
                };
                if let Some(outcome) = held_back(self.operator.about_to_act(&approved)) {
                    report.outcome = outcome;
                    return report;
                }
            }
        }
        self.operator.stage(Stage::Outlined);
        // The outline may have waited for the user, in a preview or a pause, while
        // the screen changed under it: find the target again and let the operator
        // judge what it is now before anything runs.
        if self.operator.waits_for_screen() {
            // Read from the screen this step was planned on, still the current one.
            let identity = self.scope.identity(element.reference);
            let fresh = self.scope.snapshot();
            let found = match identity {
                Some(identity) => fresh
                    .elements
                    .iter()
                    .filter(|candidate| candidate.role == element.role)
                    .find(|candidate| {
                        self.scope.identity(candidate.reference) == Some(identity.clone())
                    })
                    .cloned(),
                // Without an identity, one control of the same name and role is
                // taken as the same one; anything else is treated as gone.
                None => match fresh
                    .elements
                    .iter()
                    .filter(|candidate| {
                        candidate.name == element.name && candidate.role == element.role
                    })
                    .collect::<Vec<_>>()
                    .as_slice()
                {
                    [only] => Some((*only).clone()),
                    _ => None,
                },
            };
            let after = self.operator.recheck(
                &planned(&element, &proposal, bounds, report.approved),
                found.as_ref(),
                &fresh,
            );
            match after {
                AfterWait::Act | AfterWait::Approved => {
                    report.approved |= matches!(after, AfterWait::Approved);
                    if let Some(found) = found {
                        proposal.action.target = found.reference;
                        target = found.reference;
                        bounds = self.scope.bounds(target);
                        // The report is of the screen the action ran on, so what it
                        // saved or logged resolves against that screen.
                        report.before = fresh;
                        report.target = Some(found.clone());
                        fresh_element = Some(found);
                    }
                    // The user may have paused or stopped while the new question was
                    // open: an approved action is outlined again, which waits for
                    // Continue and opens the dispatch window again before it is sent.
                    if matches!(after, AfterWait::Approved) {
                        let now: &Element = fresh_element.as_ref().unwrap_or(&element);
                        if let Some(outcome) = held_back(
                            self.operator
                                .about_to_act(&planned(now, &proposal, bounds, true)),
                        ) {
                            report.bounds = bounds;
                            report.outcome = outcome;
                            return report;
                        }
                    }
                }
                AfterWait::Confirm(impact) => {
                    report.bounds = bounds;
                    report.changed_while_waiting = true;
                    report.outcome = StepOutcome::NeedsConfirmation(impact);
                    if let Some(found) = found {
                        // The question and the log are about the control as it is now.
                        report.before = fresh;
                        report.target = Some(found);
                    }
                    return report;
                }
                AfterWait::Stop => {
                    report.bounds = bounds;
                    report.changed_while_waiting = true;
                    report.outcome = StepOutcome::Stopped;
                    return report;
                }
            }
        }
        let element: &Element = fresh_element.as_ref().unwrap_or(&element);
        // The focus may have moved to a password field while the action was outlined.
        if self.pastes_into_password(element, &proposal.action.operation) {
            report.bounds = bounds;
            report.outcome = StepOutcome::PasswordField;
            return report;
        }

        self.scope.before_action(&proposal.action, element);
        self.scope.discard_pending();
        let mut verification = match self.scope.execute(&proposal.action, self.settings.route) {
            Ok(receipt) => {
                self.operator.stage(Stage::Acted);
                let verification =
                    self.verifier
                        .verify(receipt, &mut *self.scope, self.settings.timeout);
                if verification == Verification::Unknown && self.scope.effect_seen() {
                    Verification::Verified
                } else {
                    verification
                }
            }
            Err(error) => {
                report.bounds = self.scope.bounds(target);
                // A click whose handler opens a modal dialog can time out in the
                // executor although it landed: the dialog it opened is the evidence.
                let Some(title) = self.scope.follow_dialog() else {
                    report.outcome = StepOutcome::ActionFailed(error);
                    return report;
                };
                self.operator.stage(Stage::Acted);
                self.operator.stage(Stage::DialogFollowed);
                report.dialog = Some(title);
                self.operator.stage(Stage::Verified(Verification::Verified));
                report.outcome = StepOutcome::Completed(Verification::Verified);
                return report;
            }
        };
        report.bounds = self.scope.bounds(target);
        if let Some(title) = self.scope.follow_dialog() {
            self.operator.stage(Stage::DialogFollowed);
            report.dialog = Some(title);
            verification = Verification::Verified;
        }
        self.operator.stage(Stage::Verified(verification));
        report.outcome = StepOutcome::Completed(verification);
        report
    }
}

/// How a step ends when the user did not let its shown action run.
fn held_back(shown: Proceed) -> Option<StepOutcome> {
    match shown {
        Proceed::Act => None,
        Proceed::Skip => Some(StepOutcome::Skipped),
        Proceed::Stop => Some(StepOutcome::Stopped),
    }
}

fn planned<'a>(
    target: &'a Element,
    proposal: &'a Proposal,
    bounds: Option<Bounds>,
    approved: bool,
) -> Planned<'a> {
    Planned {
        target,
        operation: &proposal.action.operation,
        gesture: None,
        words: None,
        impact: proposal.impact,
        bounds,
        approved,
    }
}

/// Each control a gesture touches is checked as a click on it.
const CLICK: Operation = Operation::Invoke;

/// Hands the gesture runner's questions, outlines and stop checks to the loop's
/// operator, and records what was asked in the report.
struct GestureSide<'a, 'b> {
    operator: &'a mut dyn Operator,
    gesture: &'a Gesture,
    words: GestureWords,
    report: &'b mut Report,
    /// Where the menu's opener is. A question about a menu item is answered after the
    /// menu closed, so it points at the opener rather than at where the item was.
    opener_bounds: Option<Bounds>,
    /// The control of the gesture the user chose Skip on when it was shown.
    skipped: Option<ElementRef>,
}

impl GestureOperator for GestureSide<'_, '_> {
    fn confirm(
        &mut self,
        target: &Element,
        impact: Impact,
        _what: &str,
        bounds: Option<Bounds>,
    ) -> bool {
        self.operator
            .stage(Stage::Checked(Decision::Confirm(impact)));
        self.report.target = Some(target.clone());
        self.report.impact = Some(impact);
        let window_control = self
            .report
            .before
            .elements
            .iter()
            .any(|element| element.reference == target.reference);
        self.report.bounds = if window_control {
            bounds
        } else {
            self.opener_bounds
        };
        let approved = self.operator.confirm(&Planned {
            target,
            operation: &CLICK,
            gesture: Some(self.gesture),
            words: Some(&self.words),
            impact,
            bounds,
            approved: false,
        });
        self.report.approved |= approved;
        approved
    }

    fn about_to_act(&mut self, target: &Element, _what: &str, bounds: Option<Bounds>) -> bool {
        let approved = self.report.approved;
        match self.operator.about_to_act(&Planned {
            target,
            operation: &CLICK,
            gesture: Some(self.gesture),
            words: Some(&self.words),
            impact: self.report.impact.unwrap_or(Impact::Routine),
            bounds,
            approved,
        }) {
            Proceed::Act => {
                self.operator.stage(Stage::Outlined);
                true
            }
            Proceed::Skip => {
                self.skipped = Some(target.reference);
                false
            }
            Proceed::Stop => false,
        }
    }

    fn stopped(&self) -> bool {
        self.operator.stopped()
    }

    fn paused(&self) -> bool {
        self.operator.paused()
    }

    /// The drag's ends were outlined and may have waited for the user: read the ends
    /// and the screen again, and let the operator judge each end as it is now. The
    /// drag then runs on the current controls, because the old references belong to
    /// the snapshot the fresh read replaced.
    fn recheck_ends(
        &mut self,
        executor: &mut dyn gesture::GestureExecutor,
        ends: &[ElementRef],
    ) -> Result<Option<Vec<ElementRef>>, GestureStop> {
        if !self.operator.waits_for_screen() {
            return Ok(None);
        }
        // Read what each end is before reading the screen again: a fresh read
        // replaces the snapshot the ends are from.
        let identities: Vec<_> = ends.iter().map(|end| executor.identity(*end)).collect();
        let Some(screen) = executor.screen() else {
            return Ok(None);
        };
        let mut fresh = Vec::new();
        for (end, identity) in ends.iter().zip(identities) {
            let Some(old) = self
                .report
                .before
                .elements
                .iter()
                .find(|element| element.reference == *end)
                .cloned()
            else {
                return Err(GestureStop::Failed(GestureError::StaleTarget));
            };
            let found = match &identity {
                Some(identity) => screen
                    .elements
                    .iter()
                    .find(|candidate| {
                        candidate.role == old.role
                            && executor.identity(candidate.reference).as_ref() == Some(identity)
                    })
                    .cloned(),
                // Without an identity, one control of the same name and role is
                // taken as the same one; anything else is treated as gone.
                None => match screen
                    .elements
                    .iter()
                    .filter(|candidate| candidate.name == old.name && candidate.role == old.role)
                    .collect::<Vec<_>>()
                    .as_slice()
                {
                    [only] => Some((*only).clone()),
                    _ => None,
                },
            };
            let after = self.operator.recheck(
                &Planned {
                    target: &old,
                    operation: &CLICK,
                    gesture: Some(self.gesture),
                    words: Some(&self.words),
                    impact: Impact::Routine,
                    bounds: None,
                    approved: false,
                },
                found.as_ref(),
                &screen,
            );
            match after {
                AfterWait::Act | AfterWait::Approved => {}
                AfterWait::Confirm(impact) => return Err(GestureStop::Declined(impact)),
                AfterWait::Stop => return Err(GestureStop::Failed(GestureError::Stopped)),
            }
            let Some(found) = found else {
                return Err(GestureStop::Failed(GestureError::Stopped));
            };
            fresh.push(found.reference);
        }
        Ok(Some(fresh))
    }
}

impl InstructionLoop<'_> {
    /// A click, toggle or select on a control that puts text into the focused control,
    /// such as a Paste button, while that control is or may be a password field. The
    /// same rule as a menu gesture's paste item and a Ctrl+V key press.
    fn pastes_into_password(&mut self, target: &Element, operation: &Operation) -> bool {
        check_click_into_focus(&target.name, operation, || self.scope.focus_is_password()).is_err()
    }

    /// Run a gesture: each control it touches is checked as a click (and asked about
    /// when the policy says so), outlined, then acted on; the gesture's own effect check
    /// verifies it, and a dialog it opened becomes the scope.
    fn run_gesture(&mut self, mut report: Report, gesture: Gesture) -> Report {
        self.operator.stage(Stage::Resolved);
        report.gesture = Some(gesture.clone());
        report.operation = Some(CLICK);
        let first = gesture.touched()[0];
        let Some(element) = report
            .before
            .elements
            .iter()
            .find(|element| element.reference == first)
            .cloned()
        else {
            report.outcome = StepOutcome::ActionFailed(ActionError::StaleTarget);
            return report;
        };
        report.target = Some(element.clone());
        report.impact = Some(Impact::Routine);
        let require_confirmation = self.settings.confirm_live && !self.scope.is_simulated();
        self.scope.before_action(
            &Action {
                target: first,
                operation: CLICK,
            },
            &element,
        );
        self.scope.discard_pending();
        let snapshot = report.before.clone();
        let opener_bounds = match &gesture {
            Gesture::Choose { menu, .. } => self.scope.bounds(menu.target()),
            _ => None,
        };
        let foreground = self.settings.route.allows_foreground();
        let InstructionLoop {
            scope,
            safety,
            operator,
            ..
        } = self;
        let Some(executor) = scope.gestures() else {
            report.outcome = StepOutcome::ActionFailed(ActionError::Unavailable);
            return report;
        };
        executor.allow_foreground(foreground);
        // A gesture that may take the foreground keeps UI Automation's focus
        // following on, as main had it, and gives it back when it ends.
        #[cfg(windows)]
        let _foreground_focus = if foreground {
            executor.foreground_focus()
        } else {
            None
        };
        let (result, skipped) = {
            let mut side = GestureSide {
                operator: &mut **operator,
                gesture: &gesture,
                words: gesture.words(&snapshot),
                report: &mut report,
                opener_bounds,
                skipped: None,
            };
            let result = gesture::run(
                executor,
                &snapshot,
                &gesture,
                Guard {
                    gate: *safety,
                    require_confirmation,
                    operator: &mut side,
                },
            );
            (result, side.skipped)
        };
        let menu_opened = match (&gesture, skipped) {
            (Gesture::Choose { menu, .. }, Some(at)) => at != menu.target(),
            _ => false,
        };
        let target = report
            .target
            .as_ref()
            .map_or(first, |target| target.reference);
        report.outcome = match result {
            Ok(done) => {
                self.operator.stage(Stage::Acted);
                let mut verification = done.verification();
                report.bounds = self.scope.bounds(target).or(report.bounds);
                if let Some(title) = self.scope.follow_dialog() {
                    self.operator.stage(Stage::DialogFollowed);
                    report.dialog = Some(title);
                    verification = Verification::Verified;
                }
                self.operator.stage(Stage::Verified(verification));
                StepOutcome::Completed(verification)
            }
            Err(stop) => {
                report.bounds = report.bounds.or_else(|| self.scope.bounds(target));
                match stop {
                    GestureStop::Blocked => {
                        self.operator.stage(Stage::Checked(Decision::Block));
                        StepOutcome::Blocked
                    }
                    GestureStop::Declined(impact) => StepOutcome::NeedsConfirmation(impact),
                    GestureStop::NoSuchItem { .. } => StepOutcome::Unmatched,
                    GestureStop::AmbiguousItem => StepOutcome::Ambiguous,
                    GestureStop::Failed(GestureError::Stopped) if skipped.is_some() => {
                        report.menu_opened = menu_opened;
                        StepOutcome::Skipped
                    }
                    GestureStop::Failed(GestureError::Stopped) => StepOutcome::Stopped,
                    GestureStop::Failed(GestureError::StaleTarget) => {
                        StepOutcome::ActionFailed(ActionError::StaleTarget)
                    }
                    GestureStop::PasswordField(_) => StepOutcome::PasswordField,
                    GestureStop::Failed(
                        GestureError::Unavailable
                        | GestureError::TimedOut
                        | GestureError::InputStuck,
                    ) => StepOutcome::ActionFailed(ActionError::Unavailable),
                    GestureStop::Failed(GestureError::Interrupted | GestureError::NothingMoved) => {
                        StepOutcome::ActionFailed(ActionError::Interrupted)
                    }
                }
            }
        };
        report
    }
}

impl UiReader for SplitScope<'_> {
    fn snapshot(&mut self) -> Snapshot {
        self.reader.snapshot()
    }

    fn bounds(&mut self, element: ElementRef) -> Option<Bounds> {
        self.reader.bounds(element)
    }

    fn identity(&mut self, element: ElementRef) -> Option<Vec<i32>> {
        self.reader.identity(element)
    }

    fn value(&mut self, element: ElementRef) -> Option<String> {
        self.reader.value(element)
    }

    fn is_save_file_name(&mut self, element: ElementRef) -> bool {
        self.reader.is_save_file_name(element)
    }

    fn focus_is_password(&mut self) -> Option<bool> {
        self.reader.focus_is_password()
    }
}

impl UiEvents for SplitScope<'_> {
    fn discard_pending(&mut self) {
        self.events.discard_pending();
    }

    fn next_event(&mut self, timeout: Duration) -> Option<UiEvent> {
        self.events.next_event(timeout)
    }
}

impl Scope for SplitScope<'_> {
    fn execute(&mut self, action: &Action, route: Route) -> Result<Receipt, ActionError> {
        self.actions.execute(action, route)
    }

    fn is_simulated(&self) -> bool {
        self.actions.is_simulated()
    }
}
