use super::{
    cli::{CliConfig, TargetSpec, parse_brain_spec},
    driver::{UiDriver, connect_target},
};
use crate::{
    actions::{
        contract::{
            Action, ActionError, ExplorerCommand, NO_FOCUS_SAFE_WAY, Operation, Receipt, Route,
        },
        gesture::GestureWords,
    },
    brain::{
        CredentialStore, ProviderBrain, ProviderConfig,
        contract::{Brain, BrainMode, DecisionContext},
    },
    commands::{
        Grammar,
        contract::{CommandResolver, Resolution},
        normalize_name,
        speech::{SpeechResolver, next_desktop_clause},
    },
    core::contract::{
        InstructionLoop, Operator, Planned, Proceed, Report, Resolved, Scope, Settings,
        SkillOutcome, SkillStop, Step, StepOutcome,
    },
    ocr::contract::{OcrReader, Region},
    overlay::contract::{Hint, HintKind, Overlay, WolfState},
    safety::{
        contract::{Impact, Proposal, SafetyGate},
        secret_field::PASSWORD_REFUSAL,
    },
    skills::{
        AnchorReplayer, FileSkills, MemoryRecorder, capture_verified,
        contract::{ReplayResolution, SkillRecorder, SkillReplayer, SkillStep, SkillStore},
    },
    uia::contract::{
        Element, ElementRef, Role, Snapshot, TreeQuality, UiEvent, UiEvents, UiReader,
    },
    verification::{EventVerifier, contract::Verification},
};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{self, BufRead, IsTerminal, Write},
    process::ExitCode,
    thread,
    time::{Duration, Instant},
};

const POSTCONDITION_POLL: Duration = Duration::from_millis(50);
const INSPECT_LIMIT: usize = 60;

const REMOTE_PRIVACY_WARNING: &str = "Privacy warning: remote providers receive redacted commands and accessible element names, and BYOK providers may bill your account.";

pub trait UserIo {
    fn confirm(&mut self, prompt: &str) -> io::Result<bool>;
    fn println(&mut self, line: &str);
    fn eprintln(&mut self, line: &str);
}

pub struct StdIo;

impl UserIo for StdIo {
    fn confirm(&mut self, prompt: &str) -> io::Result<bool> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Ok(false);
        }
        let mut stdout = io::stdout();
        write!(stdout, "{prompt} [y/N]: ")?;
        stdout.flush()?;
        let mut answer = String::new();
        let read = io::stdin().lock().read_line(&mut answer)?;
        if read == 0 {
            return Ok(false);
        }
        let answer = answer.trim().to_ascii_lowercase();
        Ok(matches!(answer.as_str(), "y" | "yes"))
    }

    fn println(&mut self, line: &str) {
        println!("{line}");
    }

    fn eprintln(&mut self, line: &str) {
        eprintln!("{line}");
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepReport {
    Unmatched {
        tree_quality: TreeQuality,
    },
    Ambiguous,
    NeedsConfirmation(Impact),
    Blocked,
    ActionFailed(ActionError),
    Completed {
        verification: Verification,
        target_name: String,
        operation: Operation,
        simulated: bool,
        recorded: bool,
        used_brain: bool,
    },
    /// A right or double click, drag or menu choice ran.
    Gesture {
        verification: Verification,
        words: GestureWords,
        simulated: bool,
    },
    /// A menu opened without an item of the name given (or with several): it was
    /// closed again and nothing was chosen.
    NoSuchItem {
        words: GestureWords,
        several: bool,
    },
}

pub struct AppSession {
    driver: Box<dyn UiDriver>,
    safety: Box<dyn SafetyGate>,
    overlay: Box<dyn Overlay>,
    ocr: Box<dyn OcrReader>,
    brain: Box<dyn Brain>,
    credentials: CredentialStore,
    skills: FileSkills,
    recorder: MemoryRecorder,
    record_params: Vec<(String, String)>,
    route: Route,
    timeout: Duration,
}

impl AppSession {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        driver: Box<dyn UiDriver>,
        safety: Box<dyn SafetyGate>,
        overlay: Box<dyn Overlay>,
        ocr: Box<dyn OcrReader>,
        brain: Box<dyn Brain>,
        credentials: CredentialStore,
        skills: FileSkills,
        route: Route,
        timeout: Duration,
    ) -> Self {
        Self {
            driver,
            safety,
            overlay,
            ocr,
            brain,
            credentials,
            skills,
            recorder: MemoryRecorder::default(),
            record_params: Vec::new(),
            route,
            timeout,
        }
    }

    pub fn driver_label(&self) -> &str {
        self.driver.label()
    }

    pub fn brain_mode(&self) -> BrainMode {
        self.brain.mode()
    }

    pub fn set_brain(&mut self, brain: Box<dyn Brain>) {
        self.brain = brain;
    }

    pub fn set_driver(&mut self, driver: Box<dyn UiDriver>) {
        self.driver = driver;
    }

    pub fn run_command(&mut self, command: &str, io: &mut dyn UserIo) -> StepReport {
        let before = self.driver.snapshot();
        self.run_with_resolver(command, &Grammar, &before, io)
    }

    fn run_explorer(
        &mut self,
        command: ExplorerCommand,
        before: &Snapshot,
        io: &mut dyn UserIo,
    ) -> StepReport {
        #[cfg(windows)]
        {
            use super::driver::ExplorerChange;
            use crate::safety::contract::Decision;

            let result = self
                .driver
                .explorer_folder()
                .ok_or(ActionError::Unavailable)
                .and_then(|folder| ExplorerChange::prepare(folder, command.clone()));
            let change = match result {
                Ok(change) => change,
                Err(error) => return StepReport::ActionFailed(error),
            };
            let operation = Operation::Explorer(command);
            let target_name = change.destination.display().to_string();
            let impact = if change.collision {
                Impact::Delete
            } else {
                Impact::Routine
            };
            let proposal = Proposal {
                action: Action {
                    target: crate::uia::contract::ElementRef {
                        snapshot: before.version,
                        id: 0,
                    },
                    operation,
                },
                impact,
            };
            let description = describe_operation(&proposal.action.operation, &target_name);
            match self.safety.assess(&proposal) {
                Decision::Allow if !change.collision => {}
                Decision::Allow | Decision::Block => return StepReport::Blocked,
                Decision::Confirm(impact) => {
                    self.overlay.show_wolf(
                        WolfState::Asking,
                        Hint {
                            kind: HintKind::ConfirmationRequired,
                            text: "Confirm Explorer file operation.",
                        },
                        None,
                    );
                    let replacement = if change.collision {
                        " This replaces the existing file and cannot be undone in Explorer."
                    } else {
                        ""
                    };
                    if !io.confirm(&format!("Safety confirmation required ({impact:?}) to {description}.{replacement} Proceed?")).unwrap_or(false) {
                        self.show_result(WolfState::NotConfirmed, "Action cancelled.");
                        return StepReport::NeedsConfirmation(impact);
                    }
                }
            }
            let verification = match self.driver.execute_explorer(&change) {
                Ok(true) => Verification::Verified,
                Ok(false) => Verification::Unknown,
                Err(error) => return StepReport::ActionFailed(error),
            };
            StepReport::Completed {
                verification,
                target_name,
                operation: proposal.action.operation,
                simulated: false,
                recorded: false,
                used_brain: false,
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (command, before, io);
            StepReport::ActionFailed(ActionError::Unavailable)
        }
    }

    fn run_with_resolver(
        &mut self,
        command: &str,
        resolver: &dyn CommandResolver,
        before: &Snapshot,
        io: &mut dyn UserIo,
    ) -> StepReport {
        let brain = self.brain.as_mut();
        let step = Step::new(|snapshot: &Snapshot| {
            if let Some(gesture) = Resolved::gesture(command, snapshot) {
                return gesture;
            }
            match resolver.resolve(command, snapshot) {
                Resolution::Unmatched => match suggest_with_brain(brain, command, snapshot) {
                    Some(action) => Resolved::Suggested(action),
                    None => Resolved::Unmatched,
                },
                resolution => resolution.into(),
            }
        });
        let report = run_cli_step(
            self.driver.as_mut(),
            self.safety.as_ref(),
            self.overlay.as_mut(),
            self.route,
            self.timeout,
            io,
            before.clone(),
            step,
        );
        self.finish_step(report)
    }

    pub fn run_skill(
        &mut self,
        name: &str,
        parameters: &[(&str, &str)],
        io: &mut dyn UserIo,
    ) -> Result<SkillOutcome, String> {
        let skill = self
            .skills
            .find(name)
            .cloned()
            .ok_or_else(|| format!("skill '{name}' not found"))?;
        for (index, step) in skill.steps.iter().enumerate() {
            if let SkillStep::SetFromParameter { parameter, .. }
            | SkillStep::AppendFromParameter { parameter, .. } = step
            {
                let mut values = parameters
                    .iter()
                    .filter(|(key, _)| key == parameter)
                    .map(|(_, value)| *value);
                let valid =
                    matches!(values.next(), Some(first) if values.all(|other| other == first));
                if !valid {
                    self.show_result(
                        WolfState::Error,
                        &format!("Skill stopped: missing parameter '{parameter}'."),
                    );
                    return Ok(SkillOutcome::Stopped {
                        step: index,
                        reason: SkillStop::Unresolved,
                    });
                }
            }
        }
        let replayer = AnchorReplayer;
        for (index, step) in skill.steps.iter().enumerate() {
            let stop = |reason| {
                Ok(SkillOutcome::Stopped {
                    step: index,
                    reason,
                })
            };
            let (snapshot, resolution) =
                self.resolve_skill_step(&replayer, step, parameters, self.timeout);
            let action = match resolution {
                ReplayResolution::Check(true) => continue,
                ReplayResolution::Check(false) => {
                    self.show_result(WolfState::Error, "Skill stopped: postcondition failed.");
                    return stop(SkillStop::PostconditionFailed);
                }
                ReplayResolution::Unresolved => {
                    self.show_result(WolfState::Error, "Skill stopped: target unresolved.");
                    return stop(SkillStop::Unresolved);
                }
                ReplayResolution::Action(action) => action,
            };
            let proposal = Proposal {
                action,
                impact: Impact::Routine,
            };
            let report = run_cli_step(
                self.driver.as_mut(),
                self.safety.as_ref(),
                self.overlay.as_mut(),
                self.route,
                self.timeout,
                io,
                snapshot,
                Step::new(move |_: &Snapshot| Resolved::Proposal(proposal.clone())),
            );
            let report = self.finish_step(report);
            let reason = match report {
                StepReport::Completed {
                    verification: Verification::Verified,
                    ..
                } => continue,
                StepReport::Completed {
                    verification: Verification::Unknown,
                    ..
                } => SkillStop::Unverified,
                StepReport::Gesture {
                    verification: Verification::Verified,
                    ..
                } => continue,
                StepReport::Gesture {
                    verification: Verification::Unknown,
                    ..
                } => SkillStop::Unverified,
                StepReport::NeedsConfirmation(impact) => SkillStop::NeedsConfirmation(impact),
                StepReport::Blocked => SkillStop::Blocked,
                StepReport::ActionFailed(error) => SkillStop::ActionFailed(error),
                StepReport::Unmatched { .. }
                | StepReport::Ambiguous
                | StepReport::NoSuchItem { .. } => SkillStop::Unresolved,
            };
            return stop(reason);
        }
        self.show_result(WolfState::Done, &format!("Skill '{name}' completed."));
        Ok(SkillOutcome::Completed)
    }

    pub fn read_ocr(&mut self, region: Region) -> Result<Vec<(Region, String)>, String> {
        self.ocr
            .read_region(region)
            .map(|lines| {
                lines
                    .into_iter()
                    .map(|line| (line.region, line.text))
                    .collect()
            })
            .map_err(|_| {
                "Windows OCR is unavailable (requires an interactive Windows desktop with an installed OCR language)"
                    .into()
            })
    }

    pub fn run_spoken_request(&mut self, transcript: &str, io: &mut dyn UserIo) -> ExitCode {
        if let Some(request) = spoken_skill_request(transcript) {
            let outcome = self.run_spoken_skill(request, io);
            return self.finish_one_shot(outcome);
        }
        let resolver = SpeechResolver::default();
        let mut remaining = transcript.trim();
        while !remaining.is_empty() {
            let before = self.driver.snapshot();
            let (clause, tail) = next_desktop_clause(remaining, &before);
            let report = if let Some(command) = crate::commands::explorer::parse_spoken(clause) {
                self.run_explorer(command, &before, io)
            } else {
                self.run_with_resolver(clause, &resolver, &before, io)
            };
            self.print_report(&report, io);
            if !is_verified(&report) {
                return self.finish_one_shot(false);
            }
            remaining = tail;
        }
        self.finish_one_shot(true)
    }

    fn run_spoken_skill(&mut self, request: &str, io: &mut dyn UserIo) -> bool {
        let candidates = std::iter::once((request, None)).chain(
            spoken_keyword_splits(request, "with")
                .into_iter()
                .map(|(name, rest)| (name, Some(rest))),
        );
        let names: Vec<_> = self
            .skills
            .names()
            .into_iter()
            .map(|name| (name, spoken_identifier(name)))
            .collect();
        let mut matched = None;
        for (name, rest) in candidates {
            let name = spoken_identifier(name);
            for (saved, _) in names.iter().filter(|(_, normalized)| *normalized == name) {
                let skill = self.skills.find(saved).expect("name from skills store");
                let declared: BTreeSet<_> = skill
                    .steps
                    .iter()
                    .filter_map(|step| match step {
                        SkillStep::SetFromParameter { parameter, .. }
                        | SkillStep::AppendFromParameter { parameter, .. } => {
                            Some(parameter.as_str())
                        }
                        _ => None,
                    })
                    .collect();
                let declared: Vec<_> = declared
                    .into_iter()
                    .map(|key| (key, spoken_identifier(key)))
                    .collect();
                let mut unique = |parameters: &[(&str, &str)]| {
                    if matched.is_some() {
                        return false;
                    }
                    matched = Some((
                        (*saved).to_owned(),
                        parameters
                            .iter()
                            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                            .collect::<Vec<_>>(),
                    ));
                    true
                };
                if !visit_spoken_assignments(rest, &declared, &mut Vec::new(), &mut unique) {
                    io.eprintln("More than one saved skill or parameter assignment matches. Can you rephrase the request?");
                    return false;
                }
            }
        }
        let Some((saved_name, parameters)) = matched else {
            io.eprintln("No matching skill.");
            return false;
        };
        let parameters: Vec<_> = parameters
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        self.report_skill_replay(&saved_name, &parameters, io)
    }

    fn report_skill_replay(
        &mut self,
        name: &str,
        parameters: &[(&str, &str)],
        io: &mut dyn UserIo,
    ) -> bool {
        let name_label = sanitize_for_terminal(name);
        match self.run_skill(name, parameters, io) {
            Ok(SkillOutcome::Completed) => {
                io.println(&format!("Skill '{name_label}' completed."));
                true
            }
            Ok(SkillOutcome::Stopped { step, reason }) => {
                io.eprintln(&format!(
                    "Skill '{name_label}' stopped at step {}: {reason:?}",
                    step + 1
                ));
                false
            }
            Err(error) => {
                io.eprintln(&sanitize_for_terminal(&error));
                false
            }
        }
    }

    fn finish_one_shot(&mut self, verified: bool) -> ExitCode {
        self.overlay.hide();
        if verified || self.driver.is_simulated() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }

    pub fn run_script(
        &mut self,
        lines: impl IntoIterator<Item = impl AsRef<str>>,
        io: &mut dyn UserIo,
    ) -> ExitCode {
        for line in lines {
            let trimmed = line.as_ref().trim();
            if trimmed.is_empty() {
                continue;
            }
            if matches!(trimmed, ":quit" | ":exit" | "quit" | "exit") {
                break;
            }
            if trimmed.starts_with(':') {
                self.handle_meta_command(trimmed, io);
                continue;
            }
            let report = self.run_command(trimmed, io);
            self.print_report(&report, io);
        }
        self.overlay.hide();
        ExitCode::SUCCESS
    }

    fn handle_meta_command(&mut self, line: &str, io: &mut dyn UserIo) {
        let owned = match split_meta_args(line) {
            Ok(parts) => parts,
            Err(error) => {
                io.eprintln(&error);
                return;
            }
        };
        let parts: Vec<&str> = owned.iter().map(String::as_str).collect();
        match parts.as_slice() {
            [":inspect"] | [":elements"] => self.cmd_inspect(io),
            [":target", kind, rest @ ..] => self.cmd_target(kind, rest, io),
            [":url", url] => {
                self.overlay.hide();
                match self.driver.navigate(url) {
                    Ok(landed) => {
                        io.println(&format!("Navigated to {}", sanitize_for_terminal(&landed)))
                    }
                    Err(error) => io.eprintln(&format!("Navigation failed: {error}")),
                }
            }
            [":screenshot", path] => match self.driver.screenshot_png() {
                Ok(bytes) => match fs::write(path, bytes) {
                    Ok(()) => io.println(&format!("Saved screenshot to {path}")),
                    Err(error) => io.eprintln(&format!("Could not write {path}: {error}")),
                },
                Err(error) => io.eprintln(&format!("Screenshot failed: {error}")),
            },
            [":ocr", x, y, w, h] => match parse_region(x, y, w, h) {
                Ok(region) => match self.read_ocr(region) {
                    Ok(lines) if lines.is_empty() => io.println("OCR: no text recognized."),
                    Ok(lines) => {
                        for (rect, text) in lines {
                            io.println(&format!(
                                "OCR [{},{},{}x{}]: {}",
                                rect.x,
                                rect.y,
                                rect.width,
                                rect.height,
                                sanitize_for_terminal(&text)
                            ));
                        }
                    }
                    Err(error) => io.eprintln(&error),
                },
                Err(error) => io.eprintln(&error),
            },
            [":record", "start", name, params @ ..] => {
                let parsed = match parse_kv_pairs(params) {
                    Ok(pairs) => pairs,
                    Err(error) => {
                        io.eprintln(&error);
                        return;
                    }
                };
                match self.recorder.start(name) {
                    Ok(()) => {
                        self.record_params = parsed;
                        io.println(&format!(
                            "Recording skill '{name}'. Run verified commands, then :record finish."
                        ));
                    }
                    Err(_) => io.eprintln(
                        "Cannot start recording (already recording or invalid skill name).",
                    ),
                }
            }
            [":record", "finish"] => match self.recorder.finish() {
                Ok(skill) => {
                    let skill_name = skill.name.clone();
                    let steps = skill.steps.len();
                    self.record_params.clear();
                    if self.skills.find(&skill_name).is_some() {
                        let overwrite = io
                            .confirm(&format!(
                                "Skill '{skill_name}' already exists. Overwrite it?"
                            ))
                            .unwrap_or(false);
                        if !overwrite {
                            io.println(&format!(
                                "Kept existing skill '{skill_name}'; discarded recording."
                            ));
                            return;
                        }
                    }
                    self.skills.save(skill);
                    if let Some(error) = self.skills.take_write_error() {
                        io.eprintln(&format!(
                            "Recorded '{skill_name}' in memory, but failed to write {}: {error}",
                            self.skills.path().display()
                        ));
                    } else {
                        io.println(&format!(
                            "Saved skill '{skill_name}' ({steps} step(s)) to {}.",
                            self.skills.path().display()
                        ));
                    }
                }
                Err(_) => io.eprintln(
                    "Nothing to save (start recording and complete at least one verified step first).",
                ),
            },
            [":skills"] => {
                let names = self.skills.names();
                if names.is_empty() {
                    io.println("No skills saved yet.");
                } else {
                    io.println(&format!("Saved skills: {}", names.join(", ")));
                }
            }
            [":skill", "run", name, params @ ..] => {
                let parsed = match parse_kv_pairs(params) {
                    Ok(pairs) => pairs,
                    Err(error) => {
                        io.eprintln(&error);
                        return;
                    }
                };
                let refs: Vec<(&str, &str)> = parsed
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                self.report_skill_replay(name, &refs, io);
            }
            [":brain", rest @ ..] => self.cmd_brain(rest, io),
            _ => io.eprintln(&format!(
                "Unknown script command '{line}'."
            )),
        }
    }

    fn cmd_inspect(&mut self, io: &mut dyn UserIo) {
        let snapshot = self.driver.snapshot();
        if let Some(url) = self.driver.current_url() {
            io.println(&format!(
                "Target: {} ({}) | quality: {:?} | elements: {}",
                self.driver.label(),
                sanitize_for_terminal(&url),
                snapshot.quality,
                snapshot.elements.len()
            ));
        } else {
            io.println(&format!(
                "Target: {} | quality: {:?} | elements: {}",
                self.driver.label(),
                snapshot.quality,
                snapshot.elements.len()
            ));
        }
        let mut counts = HashMap::new();
        let mut unique = Vec::new();
        let mut blanks = 0;
        for element in &snapshot.elements {
            if element.name.trim().is_empty() {
                blanks += 1;
                continue;
            }
            let key = (role_label(element.role), element.name.as_str());
            let count = counts.entry(key).or_insert(0);
            if *count == 0 && unique.len() < INSPECT_LIMIT {
                unique.push(key);
            }
            *count += 1;
        }
        for (idx, (role, name)) in unique.iter().enumerate() {
            let count = counts[&(*role, *name)];
            let duplicates = if count > 1 {
                format!(" ({count} matches)")
            } else {
                String::new()
            };
            io.println(&format!(
                "  {}. [{role}] \"{}\"{duplicates}",
                idx + 1,
                sanitize_for_terminal(name)
            ));
        }
        io.println(&format!(
            "Showing {} of {} unique named entries ({} named elements, {} blank names filtered).",
            unique.len(),
            counts.len(),
            snapshot.elements.len() - blanks,
            blanks
        ));
    }

    fn cmd_target(&mut self, kind: &str, rest: &[&str], io: &mut dyn UserIo) {
        let kind_lower = kind.to_ascii_lowercase();
        if matches!(kind_lower.as_str(), "chrome" | "edge") && self.driver.label() == kind_lower {
            if let Some(url) = rest.first() {
                match self.driver.navigate(url) {
                    Ok(landed) => {
                        io.println(&format!("Navigated to {}", sanitize_for_terminal(&landed)));
                    }
                    Err(error) => io.eprintln(&format!("Navigation failed: {error}")),
                }
            } else {
                io.println(&format!("Already using target {kind_lower}."));
            }
            return;
        }
        let spec = match kind_lower.as_str() {
            "fixture" => TargetSpec::Fixture,
            "chrome" => TargetSpec::Chrome {
                url: rest.first().map(|s| (*s).to_string()),
                headless: false,
                profile_dir: None,
            },
            "edge" => TargetSpec::Edge {
                url: rest.first().map(|s| (*s).to_string()),
                headless: false,
                profile_dir: None,
            },
            "cdp" => {
                let Some(endpoint) = rest.first() else {
                    io.eprintln("Usage: :target cdp <http://127.0.0.1:PORT> [url]");
                    return;
                };
                TargetSpec::Cdp {
                    endpoint: (*endpoint).to_string(),
                    url: rest.get(1).map(|s| (*s).to_string()),
                }
            }
            "desktop" => {
                let pid = match rest.first() {
                    Some(raw) => match raw.parse::<u32>() {
                        Ok(pid) => Some(pid),
                        Err(_) => {
                            io.eprintln(&format!("Invalid PID: {raw}"));
                            return;
                        }
                    },
                    None => None,
                };
                TargetSpec::Desktop { pid }
            }
            other => {
                io.eprintln(&format!(
                    "Unknown target '{other}'. Expected fixture, chrome, edge, cdp, or desktop."
                ));
                return;
            }
        };
        match connect_target(&spec) {
            Ok(driver) => {
                let label = driver.label().to_string();
                self.driver = driver;
                io.println(&format!("Switched target to {label}."));
            }
            Err(error) => io.eprintln(&format!("Could not switch target: {error}")),
        }
    }

    fn cmd_brain(&mut self, args: &[&str], io: &mut dyn UserIo) {
        match args {
            [] | ["status"] => {
                io.println(&format!("Brain mode: {:?}", self.brain.mode()));
            }
            ["off"] | ["disabled"] => {
                self.brain = Box::new(ProviderBrain::default());
                io.println("Brain disabled ($0 deterministic mode).");
            }
            ["local", provider, model, addr @ ..] => {
                let addr = match addr.first() {
                    Some(raw) => match raw.parse() {
                        Ok(parsed) => Some(parsed),
                        Err(_) => {
                            io.eprintln(&format!("Invalid address '{raw}' (expected HOST:PORT)."));
                            return;
                        }
                    },
                    None => None,
                };
                let spec = format!("local:{provider}:{model}");
                match parse_brain_spec(&spec, addr)
                    .and_then(|cfg| {
                        ProviderBrain::new(cfg, self.credentials.clone())
                            .map_err(|err| format!("invalid brain config: {err:?}"))
                    }) {
                    Ok(brain) => {
                        self.brain = Box::new(brain);
                        io.println(&format!("Enabled local CPU brain ({provider}:{model})."));
                    }
                    Err(error) => io.eprintln(&error),
                }
            }
            ["byok", provider, model] => {
                io.println(REMOTE_PRIVACY_WARNING);
                match io.confirm(&format!(
                    "Enable remote BYOK provider '{provider}' with model '{model}'?"
                )) {
                    Ok(true) => {}
                    Ok(false) => {
                        io.println("Remote BYOK provider not enabled.");
                        return;
                    }
                    Err(error) => {
                        io.eprintln(&format!("Confirmation error: {error}"));
                        return;
                    }
                }
                let spec = format!("byok:{provider}:{model}");
                match parse_brain_spec(&spec, None).and_then(|cfg| {
                    ProviderBrain::new(cfg, self.credentials.clone())
                        .map_err(|err| format!("invalid brain config: {err:?}"))
                }) {
                    Ok(brain) => {
                        self.brain = Box::new(brain);
                        io.println(&format!("Enabled remote BYOK brain ({provider}:{model})."));
                    }
                    Err(error) => io.eprintln(&error),
                }
            }
            _ => io.eprintln(
                "Usage: :brain status | off | local <ollama|lmstudio> <model> [host:port] | byok <provider> <model>",
            ),
        }
    }

    /// Hint and record the outcome of a step the instruction loop ran.
    fn finish_step(&mut self, report: Report) -> StepReport {
        let Some(target) = report.target else {
            return match report.outcome {
                StepOutcome::Ambiguous => {
                    self.show_result(WolfState::Idle, "Ambiguous target; be more specific.");
                    StepReport::Ambiguous
                }
                StepOutcome::ActionFailed(error) => StepReport::ActionFailed(error),
                _ => {
                    self.show_result(WolfState::Idle, "No matching control found.");
                    StepReport::Unmatched {
                        tree_quality: report.before.quality,
                    }
                }
            };
        };
        if let Some(gesture) = &report.gesture {
            let words = gesture.words(&report.before);
            let sentence = sanitize_for_terminal(&words.sentence);
            match report.outcome {
                StepOutcome::Unmatched | StepOutcome::Ambiguous => {
                    self.show_result(WolfState::Idle, &format!("Nothing chosen: {sentence}"));
                    return StepReport::NoSuchItem {
                        words,
                        several: report.outcome == StepOutcome::Ambiguous,
                    };
                }
                StepOutcome::Completed(verification) => {
                    let (wolf, hint) = match verification {
                        Verification::Verified => {
                            (WolfState::Done, format!("Verified: {sentence}"))
                        }
                        Verification::Unknown => {
                            (WolfState::Idle, format!("Could not verify: {sentence}"))
                        }
                    };
                    self.show_result(wolf, &hint);
                    return StepReport::Gesture {
                        verification,
                        words,
                        simulated: self.driver.is_simulated(),
                    };
                }
                _ => {}
            }
        }
        let target_name = target.name;
        let operation = report.operation.unwrap_or(Operation::Invoke);
        let op_desc = match &report.gesture {
            Some(gesture) => gesture.doing(&sanitize_for_terminal(&target_name)),
            None => describe_operation(&operation, &target_name),
        };
        let verification = match report.outcome {
            StepOutcome::Completed(verification) => verification,
            StepOutcome::Blocked => {
                self.show_result(
                    WolfState::Stopped,
                    &format!(
                        "Blocked by safety policy: '{}'",
                        sanitize_for_terminal(&target_name)
                    ),
                );
                return StepReport::Blocked;
            }
            StepOutcome::PasswordField => {
                self.show_result(WolfState::Stopped, PASSWORD_REFUSAL);
                return StepReport::Blocked;
            }
            StepOutcome::NeedsConfirmation(impact) => {
                self.show_result(WolfState::NotConfirmed, "Action cancelled.");
                return StepReport::NeedsConfirmation(impact);
            }
            StepOutcome::ActionFailed(error) => {
                self.show_result(WolfState::Error, &format!("Action failed: {error:?}"));
                return StepReport::ActionFailed(error);
            }
            StepOutcome::Stopped
            | StepOutcome::Skipped
            | StepOutcome::Unmatched
            | StepOutcome::Ambiguous
            | StepOutcome::Shown
            | StepOutcome::UnreadWindow => {
                return StepReport::Blocked;
            }
        };

        // A recorded step replays as an element operation, which a gesture is not.
        let recorded = if verification == Verification::Verified
            && report.gesture.is_none()
            && self.recorder.is_recording()
        {
            let after = self.driver.snapshot();
            let param_refs: Vec<(&str, &str)> = self
                .record_params
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let action = Action {
                target: target.reference,
                operation: operation.clone(),
            };
            capture_verified(
                &mut self.recorder,
                &action,
                verification,
                &report.before,
                &after,
                &param_refs,
            )
            .unwrap_or(false)
        } else {
            false
        };

        let (wolf, result_hint) = match verification {
            Verification::Verified => (WolfState::Done, format!("Verified: {op_desc}")),
            Verification::Unknown => (WolfState::Idle, format!("Could not verify: {op_desc}")),
        };
        self.show_result(wolf, &result_hint);

        StepReport::Completed {
            verification,
            target_name,
            operation,
            simulated: self.driver.is_simulated(),
            recorded,
            used_brain: report.suggested,
        }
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
            let snapshot = self.driver.snapshot();
            let resolution = replayer.resolve_step(step, &snapshot, parameters);
            let now = Instant::now();
            if resolution != ReplayResolution::Check(false) || now >= deadline {
                return (snapshot, resolution);
            }
            thread::sleep(POSTCONDITION_POLL.min(deadline - now));
        }
    }

    /// A result hint with the wolf that matches what really happened.
    fn show_result(&mut self, wolf: WolfState, text: &str) {
        let hint = Hint {
            kind: HintKind::Result,
            text,
        };
        self.overlay.show_wolf(wolf, hint, None);
    }

    fn print_report(&self, report: &StepReport, io: &mut dyn UserIo) {
        match report {
            StepReport::Completed {
                verification: Verification::Verified,
                target_name,
                operation,
                simulated: true,
                ..
            } => {
                io.println(&format!(
                    "Verified: {} (simulated; no desktop changes).",
                    describe_past_tense(operation, target_name)
                ));
            }
            StepReport::Completed {
                verification: Verification::Verified,
                target_name,
                operation,
                simulated: false,
                recorded,
                used_brain,
            } => {
                let mut suffix = String::new();
                if *used_brain {
                    suffix.push_str(" [brain]");
                }
                if *recorded {
                    suffix.push_str(" [recorded]");
                }
                io.println(&format!(
                    "Verified: {}.{suffix}",
                    describe_past_tense(operation, target_name)
                ));
            }
            StepReport::Completed {
                verification: Verification::Unknown,
                target_name,
                operation,
                ..
            } => {
                io.println(&format!(
                    "Could not verify: {}. Check the target before retrying.",
                    describe_operation(operation, target_name)
                ));
            }
            StepReport::Unmatched { tree_quality } => {
                if *tree_quality != TreeQuality::Usable {
                    io.println(&format!(
                        "Unmatched (tree quality: {tree_quality:?}). Check that the target is visible and accessible."
                    ));
                } else {
                    io.println(
                        "Unmatched: no accessible control matched that command. Try saying the control's full name.",
                    );
                }
            }
            StepReport::Ambiguous => {
                io.println("Ambiguous: multiple controls matched. Say a more specific name.");
            }
            StepReport::NeedsConfirmation(impact) => {
                io.println(&format!(
                    "Stopped: confirmation required ({impact:?}) and not approved."
                ));
            }
            StepReport::Blocked => {
                io.println("Blocked: action vetoed by safety policy.");
            }
            StepReport::Gesture {
                verification,
                words,
                simulated,
            } => {
                let sentence = sanitize_for_terminal(&words.sentence);
                io.println(&match (verification, simulated) {
                    (Verification::Verified, true) => {
                        format!("Verified: {sentence} (simulated; no desktop changes).")
                    }
                    (Verification::Verified, false) => format!("Verified: {sentence}."),
                    (Verification::Unknown, _) => {
                        format!("Could not verify: {sentence}. Check the target before retrying.")
                    }
                });
            }
            StepReport::NoSuchItem { words, several } => {
                let sentence = sanitize_for_terminal(&words.sentence);
                io.println(&if *several {
                    format!(
                        "Nothing chosen: {sentence}. The menu opened, but more than one item has that name."
                    )
                } else {
                    format!(
                        "Nothing chosen: {sentence}. The menu opened, but no item has that name."
                    )
                });
            }
            StepReport::ActionFailed(error) => {
                io.eprintln(&failure_words(*error));
            }
        }
    }
}

/// What the CLI says about a step that failed.
fn failure_words(error: ActionError) -> String {
    match error {
        ActionError::NoFocusSafeWay => NO_FOCUS_SAFE_WAY.to_string(),
        error => format!("Action failed: {error:?}"),
    }
}

/// Run one CLI step through the shared instruction loop.
#[allow(clippy::too_many_arguments)]
fn run_cli_step(
    driver: &mut dyn UiDriver,
    safety: &dyn SafetyGate,
    overlay: &mut dyn Overlay,
    route: Route,
    timeout: Duration,
    io: &mut dyn UserIo,
    before: Snapshot,
    step: Step<'_>,
) -> Report {
    InstructionLoop {
        scope: &mut DriverScope {
            driver,
            navigation: None,
        },
        safety,
        verifier: &mut EventVerifier,
        operator: &mut CliOperator { overlay, io },
        settings: Settings {
            route,
            confirm_live: true,
            timeout,
        },
    }
    .run_on(before, step)
}

/// The CLI's side of the instruction loop: sensitive actions ask on the terminal, and
/// the overlay shows what is about to run.
struct CliOperator<'a> {
    overlay: &'a mut dyn Overlay,
    io: &'a mut dyn UserIo,
}

fn describe_planned(planned: &Planned<'_>) -> String {
    match planned.gesture {
        Some(gesture) => gesture.doing(&sanitize_for_terminal(&planned.target.name)),
        None => describe_operation(planned.operation, &planned.target.name),
    }
}

/// What a confirmation is about: for a gesture, the whole gesture and the control that
/// asks.
fn describe_confirmation(planned: &Planned<'_>) -> String {
    match planned.words {
        Some(words) => format!(
            "{} (asking about '{}')",
            sanitize_for_terminal(&words.sentence),
            sanitize_for_terminal(&planned.target.name)
        ),
        None => describe_planned(planned),
    }
}

impl Operator for CliOperator<'_> {
    fn confirm(&mut self, planned: &Planned<'_>) -> bool {
        let impact = planned.impact;
        let op_desc = describe_confirmation(planned);
        self.overlay.show(Hint {
            kind: HintKind::ConfirmationRequired,
            text: &format!("Confirm ({impact:?}): {op_desc}"),
        });
        let preview = confirmation_value_preview(planned.operation);
        self.io
            .confirm(&format!(
                "Safety confirmation required ({impact:?}) to {op_desc}{preview}. Proceed?"
            ))
            .unwrap_or(false)
    }

    fn about_to_act(&mut self, planned: &Planned<'_>) -> Proceed {
        let op_desc = describe_planned(planned);
        self.overlay.show(Hint {
            kind: HintKind::Progress,
            text: &format!("Running: {op_desc}"),
        });
        Proceed::Act
    }
}

/// A CLI target as the instruction loop's scope. Opening a folder in Explorer counts as
/// the effect of the click that opened it.
struct DriverScope<'a> {
    driver: &'a mut dyn UiDriver,
    navigation: Option<(std::path::PathBuf, std::path::PathBuf)>,
}

impl UiReader for DriverScope<'_> {
    fn snapshot(&mut self) -> Snapshot {
        self.driver.snapshot()
    }

    fn value(&mut self, element: ElementRef) -> Option<String> {
        self.driver.value(element)
    }

    fn is_save_file_name(&mut self, element: ElementRef) -> bool {
        self.driver.is_save_file_name(element)
    }

    fn focus_is_password(&mut self) -> Option<bool> {
        self.driver.focus_is_password()
    }
}

impl UiEvents for DriverScope<'_> {
    fn discard_pending(&mut self) {
        self.driver.discard_pending();
    }

    fn next_event(&mut self, timeout: Duration) -> Option<UiEvent> {
        self.driver.next_event(timeout)
    }
}

impl Scope for DriverScope<'_> {
    fn execute(&mut self, action: &Action, route: Route) -> Result<Receipt, ActionError> {
        self.driver.execute(action, route)
    }

    fn is_simulated(&self) -> bool {
        self.driver.is_simulated()
    }

    fn before_action(&mut self, action: &Action, target: &Element) {
        self.navigation = matches!(action.operation, Operation::Invoke | Operation::DoubleClick)
            .then(|| self.driver.explorer_folder())
            .flatten()
            .and_then(|folder| {
                expected_explorer_folder(&folder, &target.name).map(|next| (folder, next))
            });
        self.driver.before_action(action);
    }

    fn effect_seen(&mut self) -> bool {
        self.navigation.take().is_some_and(|(before, expected)| {
            self.driver
                .explorer_folder()
                .is_some_and(|after| after != before && after == expected)
        })
    }

    fn follow_dialog(&mut self) -> Option<String> {
        self.driver.follow_dialog()
    }

    fn gestures(&mut self) -> Option<&mut dyn crate::actions::gesture::GestureExecutor> {
        self.driver.gestures()
    }
}

fn suggest_with_brain(brain: &mut dyn Brain, command: &str, snapshot: &Snapshot) -> Option<Action> {
    let mode = brain.mode();
    if mode == BrainMode::Disabled || snapshot.quality == TreeQuality::Unavailable {
        return None;
    }
    let redacted_command;
    let redacted_elements: Vec<Element>;
    let (cmd_ref, elem_slice): (&str, &[Element]) = if mode == BrainMode::RemoteOptIn {
        redacted_command = redact_for_remote(command);
        redacted_elements = snapshot
            .elements
            .iter()
            .map(|element| Element {
                reference: element.reference,
                role: element.role,
                name: redact_for_remote(&element.name),
            })
            .collect();
        (&redacted_command, &redacted_elements)
    } else {
        (command, &snapshot.elements)
    };
    brain.suggest(DecisionContext {
        command: cmd_ref,
        changed_elements: elem_slice,
    })
}

pub(super) fn spoken_skill_request(transcript: &str) -> Option<&str> {
    let (run, rest) = transcript.trim().split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    let (skill, request) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    (run.eq_ignore_ascii_case("run") && skill.eq_ignore_ascii_case("skill"))
        .then_some(request.trim())
}

fn spoken_keyword_splits<'a>(text: &'a str, keyword: &str) -> Vec<(&'a str, &'a str)> {
    let mut splits = Vec::new();
    let mut start = 0;
    for part in text.split_inclusive(char::is_whitespace) {
        if part.trim_end().eq_ignore_ascii_case(keyword) {
            splits.push((text[..start].trim(), text[start + part.len()..].trim()));
        }
        start += part.len();
    }
    splits
}

fn visit_spoken_assignments<'a>(
    input: Option<&'a str>,
    declared: &[(&'a str, String)],
    assigned: &mut Vec<(&'a str, &'a str)>,
    accept: &mut impl FnMut(&[(&'a str, &'a str)]) -> bool,
) -> bool {
    if assigned.len() == declared.len() {
        return input.is_some() || accept(assigned);
    }
    let Some(input) = input else {
        return true;
    };
    for (name, value) in spoken_keyword_splits(input, "as") {
        let name = spoken_identifier(name);
        for (key, _) in declared.iter().filter(|(_, spoken)| *spoken == name) {
            if assigned.iter().any(|(used, _)| used == key) {
                continue;
            }
            let values = std::iter::once((value, None)).chain(
                spoken_keyword_splits(value, "with")
                    .into_iter()
                    .map(|(value, rest)| (value, Some(rest))),
            );
            for (value, rest) in values.filter(|(value, _)| !value.is_empty()) {
                assigned.push((key, value));
                let keep_searching = visit_spoken_assignments(rest, declared, assigned, accept);
                assigned.pop();
                if !keep_searching {
                    return false;
                }
            }
        }
    }
    true
}

fn spoken_identifier(name: &str) -> String {
    normalize_name(&name.replace(['_', '-'], " "))
}

fn is_verified(report: &StepReport) -> bool {
    matches!(
        report,
        StepReport::Completed {
            verification: Verification::Verified,
            ..
        } | StepReport::Gesture {
            verification: Verification::Verified,
            ..
        }
    )
}

/// Redacts obvious personal/secret tokens before sending text to an opt-in remote Brain.
pub fn redact_for_remote(input: &str) -> String {
    input
        .split_whitespace()
        .map(redact_token)
        .collect::<Vec<_>>()
        .join(" ")
}

fn redact_token(token: &str) -> String {
    if let Some((prefix, value)) = token.split_once('=') {
        let redacted_value = redact_atom(value);
        if redacted_value != value {
            return format!("{prefix}={redacted_value}");
        }
    }
    if let Some((prefix, value)) = token.split_once(':') {
        let redacted_value = redact_atom(value);
        if redacted_value != value {
            return format!("{prefix}:{redacted_value}");
        }
    }
    redact_atom(token).to_string()
}

fn redact_atom(token: &str) -> &str {
    let trimmed = token.trim_matches(|c: char| {
        !c.is_alphanumeric() && c != '@' && c != '-' && c != '_' && c != '.'
    });
    if trimmed.contains('@') && trimmed.contains('.') {
        "[REDACTED_EMAIL]"
    } else if trimmed.starts_with("sk-")
        || trimmed.starts_with("AIza")
        || trimmed.starts_with("ghp_")
        || trimmed.starts_with("xoxb-")
        || trimmed.contains("sk-")
        || trimmed.contains("AIza")
        || trimmed.contains("ghp_")
    {
        "[REDACTED_KEY]"
    } else if trimmed.chars().filter(|c| c.is_ascii_digit()).count() >= 12 {
        "[REDACTED_NUMBER]"
    } else {
        token
    }
}

/// Escapes terminal control characters in untrusted UI labels, URLs, or OCR output.
pub fn sanitize_for_terminal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
        {
            for escaped in ch.escape_default() {
                out.push(escaped);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Splits a meta-command line while respecting single- and double-quoted arguments.
pub fn split_meta_args(line: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    for ch in line.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
            }
            Some(_) => {
                current.push(ch);
                in_token = true;
            }
            None if ch == '"'
                || (ch == '\''
                    && current
                        .chars()
                        .last()
                        .is_none_or(|prev| !prev.is_alphanumeric())) =>
            {
                quote = Some(ch);
                in_token = true;
            }
            None if ch.is_whitespace() => {
                if in_token {
                    args.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            None => {
                current.push(ch);
                in_token = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated quote in command".into());
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}

pub fn build_provider_brain(
    config: &CliConfig,
    credentials: CredentialStore,
    io: &mut dyn UserIo,
) -> Result<Box<dyn Brain>, String> {
    if matches!(
        config.brain,
        ProviderConfig::Byok { .. } | ProviderConfig::ChatGpt { .. }
    ) {
        io.eprintln(REMOTE_PRIVACY_WARNING);
    }
    ProviderBrain::new(config.brain.clone(), credentials)
        .map(|brain| Box::new(brain) as Box<dyn Brain>)
        .map_err(|error| format!("invalid brain configuration: {error:?}"))
}

fn expected_explorer_folder(folder: &std::path::Path, target: &str) -> Option<std::path::PathBuf> {
    let name = std::path::Path::new(target);
    if !matches!(
        name.components().collect::<Vec<_>>().as_slice(),
        [std::path::Component::Normal(_)]
    ) || name.as_os_str() != target
    {
        return None;
    }
    let next = folder.join(name);
    next.is_dir().then_some(next)
}

fn describe_operation(operation: &Operation, target_name: &str) -> String {
    let target_name = sanitize_for_terminal(target_name);
    match operation {
        Operation::Explorer(ExplorerCommand::CreateFolder(_)) => {
            format!("create folder '{target_name}'")
        }
        Operation::Explorer(ExplorerCommand::Rename { item, .. }) => format!(
            "rename '{}' to '{target_name}'",
            sanitize_for_terminal(item)
        ),
        Operation::Explorer(ExplorerCommand::Move { item, .. }) => {
            format!("move '{}' to '{target_name}'", sanitize_for_terminal(item))
        }
        Operation::Invoke => format!("invoke '{target_name}'"),
        Operation::DoubleClick => format!("double-click '{target_name}'"),
        Operation::Focus => format!("focus '{target_name}'"),
        Operation::SetValue(value) if value.is_empty() => format!("clear '{target_name}'"),
        Operation::SetValue(_) => format!("set value in '{target_name}'"),
        Operation::Append(_) | Operation::AppendSpoken(_) => format!("append to '{target_name}'"),
        Operation::Toggle => format!("toggle '{target_name}'"),
        Operation::Select => format!("select '{target_name}'"),
        Operation::Scroll { lines } => format!("scroll '{target_name}' by {lines} lines"),
    }
}

fn confirmation_value_preview(operation: &Operation) -> String {
    const MAX_VALUE_CHARS: usize = 80;

    let (preposition, value) = match operation {
        Operation::SetValue(value) => ("to", value),
        Operation::Append(value) | Operation::AppendSpoken(value) => ("with", value),
        _ => return String::new(),
    };
    if value.is_empty() {
        return String::new();
    }
    let mut chars = value.chars();
    let prefix: String = chars.by_ref().take(MAX_VALUE_CHARS).collect();
    let marker = if chars.next().is_some() {
        " [truncated]"
    } else {
        ""
    };
    let escaped = sanitize_for_terminal(&prefix.replace('\\', "\\\\").replace('"', "\\\""));
    format!(" {preposition} \"{escaped}\"{marker}")
}

fn describe_past_tense(operation: &Operation, target_name: &str) -> String {
    let target_name = sanitize_for_terminal(target_name);
    match operation {
        Operation::Explorer(ExplorerCommand::CreateFolder(_)) => {
            format!("created folder {target_name}")
        }
        Operation::Explorer(ExplorerCommand::Rename { .. }) => {
            format!("renamed item to {target_name}")
        }
        Operation::Explorer(ExplorerCommand::Move { .. }) => format!("moved item to {target_name}"),
        Operation::Invoke => format!("invoked {target_name}"),
        Operation::DoubleClick => format!("double-clicked {target_name}"),
        Operation::Focus => format!("focused {target_name}"),
        Operation::SetValue(value) if value.is_empty() => format!("cleared {target_name}"),
        Operation::SetValue(_) => format!("updated {target_name}"),
        Operation::Append(_) | Operation::AppendSpoken(_) => format!("appended to {target_name}"),
        Operation::Toggle => format!("toggled {target_name}"),
        Operation::Select => format!("selected {target_name}"),
        Operation::Scroll { lines } => format!("scrolled {target_name} ({lines} lines)"),
    }
}

fn role_label(role: Role) -> &'static str {
    match role {
        Role::Button => "button",
        Role::Edit => "edit",
        Role::Checkbox => "checkbox",
        Role::Document => "document",
        Role::Other => "other",
    }
}

fn parse_region(x: &str, y: &str, w: &str, h: &str) -> Result<Region, String> {
    let x = x.parse::<i32>().map_err(|_| format!("invalid x: {x}"))?;
    let y = y.parse::<i32>().map_err(|_| format!("invalid y: {y}"))?;
    let width = w
        .parse::<u32>()
        .map_err(|_| format!("invalid width: {w}"))?;
    let height = h
        .parse::<u32>()
        .map_err(|_| format!("invalid height: {h}"))?;
    Ok(Region {
        x,
        y,
        width,
        height,
    })
}

fn parse_kv_pairs(raw: &[&str]) -> Result<Vec<(String, String)>, String> {
    let mut pairs = Vec::with_capacity(raw.len());
    for item in raw {
        let Some((key, value)) = item.split_once('=') else {
            return Err(format!("invalid parameter '{item}' (expected key=value)"));
        };
        if key.trim().is_empty() {
            return Err(format!("parameter key must not be empty in '{item}'"));
        }
        pairs.push((key.trim().to_string(), value.to_string()));
    }
    Ok(pairs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uia::contract::ChangeKind;
    use std::path::PathBuf;

    struct Explorer {
        folder: PathBuf,
        opened: PathBuf,
        dispatched: bool,
    }

    impl UiDriver for Explorer {
        fn label(&self) -> &str {
            "explorer-test"
        }

        fn snapshot(&mut self) -> Snapshot {
            Snapshot {
                version: 1,
                quality: TreeQuality::Partial,
                elements: vec![Element {
                    reference: ElementRef { snapshot: 1, id: 1 },
                    role: Role::Other,
                    name: "Inbox".into(),
                }],
            }
        }

        fn discard_pending(&mut self) {}

        fn next_event(&mut self, _: Duration) -> Option<UiEvent> {
            None
        }

        fn execute(&mut self, action: &Action, _: Route) -> Result<Receipt, ActionError> {
            self.dispatched = true;
            Ok(Receipt {
                expected: UiEvent {
                    source: action.target,
                    kind: ChangeKind::Invoked,
                },
            })
        }

        fn explorer_folder(&mut self) -> Option<PathBuf> {
            Some(
                if self.dispatched {
                    &self.opened
                } else {
                    &self.folder
                }
                .clone(),
            )
        }
    }

    #[test]
    fn a_double_click_that_navigates_gets_a_fresh_look() {
        let root = std::env::temp_dir().join(format!("howl-double-{}", std::process::id()));
        let inbox = root.join("Inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let target = Element {
            reference: ElementRef { snapshot: 1, id: 1 },
            role: Role::Other,
            name: "Inbox".into(),
        };
        let mut driver = Explorer {
            folder: root.clone(),
            opened: inbox,
            dispatched: false,
        };
        let mut scope = DriverScope {
            driver: &mut driver,
            navigation: None,
        };
        let action = Action {
            target: target.reference,
            operation: Operation::DoubleClick,
        };
        scope.before_action(&action, &target);
        scope.execute(&action, Route::BackgroundOnly).unwrap();
        assert!(
            scope.effect_seen(),
            "the folder change is the double click's effect"
        );
        std::fs::remove_dir_all(root).ok();
    }
    #[test]
    fn cli_says_it_cannot_type_without_taking_the_screen() {
        assert_eq!(
            failure_words(ActionError::NoFocusSafeWay),
            "Howl can't type here without taking over your screen."
        );
        assert_eq!(
            failure_words(ActionError::Unavailable),
            "Action failed: Unavailable"
        );
    }
}
