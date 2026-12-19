//! A local, text-only record of what Howl did: when, the instruction, the control,
//! the action, the result and any approval. It holds no screenshots and never the text
//! Howl typed: a typed value is hidden from the instruction and the control too, so a
//! password or other secret typed through Howl never reaches the file. A text field's
//! name is not written either, since some fields report what they hold as their name.

use crate::shell::ConfirmationDetail;
use howlpc::{
    actions::{
        contract::{ActionError, Operation},
        desktop::{Chord, Key, Modifiers},
        gesture::Gesture,
        open,
    },
    commands::speech::is_dictation,
    core::contract::{Report, StepOutcome},
    skills::{
        replay::{DesktopOperation, ReplayOutcome, StopReason},
        session::{ReplayEvent, fixed_reason, stopped_by_user},
        task::{TaskStep, process_stem},
    },
    uia::contract::{Element, Role, Snapshot, TreeQuality},
    verification::contract::Verification,
};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

pub const HEADER: &str =
    "Howl activity log. Text only: no screenshots, and text Howl types is never written here.";
/// The header of a log written before the app was renamed from Zipline to Howl.
const ZIPLINE_HEADER: &str = "Zipline activity log. Text only: no screenshots, and text Zipline types is never written here.";
/// Shown in place of a typed value inside an instruction.
pub const HIDDEN_TEXT: &str = "[typed text hidden]";
/// The action of a key press that types a character, which could spell out text.
pub const CHARACTER_KEY: &str = "press 1 character key (key not logged)";
/// Words so common in a note that hiding them would garble every label; any other word
/// of a note, whatever its length, is hidden.
const COMMON_WORDS: &[&str] = &[
    "a", "i", "an", "and", "am", "as", "at", "be", "by", "do", "for", "if", "in", "is", "it", "me",
    "my", "no", "of", "on", "or", "so", "the", "to", "up", "us", "we",
];

/// Whether `c` is written in Chinese, Japanese or Korean, which put no space between
/// words.
fn is_cjk(c: char) -> bool {
    // Hangul Jamo 1100-11FF; CJK Radicals Supplement 2E80-2EFF; Kangxi Radicals
    // 2F00-2FDF; the ideographic letters of CJK Symbols and Punctuation (々〆〇,
    // Hangzhou numerals, kana repeat marks, 〸〹〺〻〼); Hiragana and Katakana
    // 3040-30FF; Hangul Compatibility Jamo 3130-318F; Kanbun 3190-319F; CJK Strokes
    // 31C0-31EF; Katakana Phonetic Extensions 31F0-31FF; Enclosed CJK Letters and
    // Months 3200-32FF; CJK Compatibility 3300-33FF; CJK Unified Ideographs
    // Extension A 3400-4DBF; CJK Unified Ideographs 4E00-9FFF; Hangul Jamo
    // Extended-A A960-A97F; Hangul Syllables AC00-D7AF; Hangul Jamo Extended-B
    // D7B0-D7FF; CJK Compatibility Ideographs F900-FAFF; halfwidth Katakana and
    // Hangul FF65-FFDC; Ideographic Symbols and Punctuation 16FE0-16FFF; Kana
    // Extended-B 1AFF0-1AFFF; Kana Supplement 1B000-1B0FF; Kana Extended-A
    // 1B100-1B12F; Small Kana Extension 1B130-1B16F; Enclosed Ideographic
    // Supplement 1F200-1F2FF; the Supplementary and Tertiary Ideographic Planes
    // 20000-3FFFF (Extensions B to J and CJK Compatibility Ideographs Supplement).
    matches!(
        c,
        '\u{1100}'..='\u{11ff}'
            | '\u{2e80}'..='\u{2fdf}'
            | '\u{3005}'..='\u{3007}'
            | '\u{3021}'..='\u{3029}'
            | '\u{3031}'..='\u{3035}'
            | '\u{3038}'..='\u{303c}'
            | '\u{3040}'..='\u{30ff}'
            | '\u{3130}'..='\u{319f}'
            | '\u{31c0}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{a960}'..='\u{a97f}'
            | '\u{ac00}'..='\u{d7ff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{ff65}'..='\u{ffdc}'
            | '\u{16fe0}'..='\u{16fff}'
            | '\u{1aff0}'..='\u{1b16f}'
            | '\u{1f200}'..='\u{1f2ff}'
            | '\u{20000}'..='\u{3ffff}'
    )
}

/// Quote marks a model may put around a target or label.
const QUOTES: &str = "\"'\u{2018}\u{2019}\u{201c}\u{201d}\u{ab}\u{bb}`";
/// Shown in place of words that came from the user's notes or recent tasks.
pub const NOTE_TEXT: &str = "[from your notes]";
/// Shown in place of an instruction that may hold typed text Howl could not pick out.
pub const HIDDEN_INSTRUCTION: &str = "[instruction hidden: it may contain typed text]";
/// Shown in place of an instruction Howl did not understand. Any text in it, a
/// password or a search included, cannot be told apart from the rest, so none is kept.
pub const NOT_UNDERSTOOD: &str = "[instruction not understood: not logged]";
/// The instruction of a guide answer, which points at a control and runs nothing.
pub const GUIDE_QUESTION: &str = "[where-is question]";
/// Words that introduce text to type, or a sign-in that carries a secret. An instruction
/// that resolved to a click or other action without typing is still hidden when it uses
/// one, since the text in it cannot be told apart.
const TYPING_WORDS: &[&str] = &[
    "type", "typed", "types", "typing", "ty", "enter", "write", "input", "paste", "fill", "put",
    "add", "append", "set", "key", "dictate",
];
/// Words that name a sign-in or a secret, whose text is hidden even where some typed
/// value was picked out of the instruction.
const SECRET_WORDS: &[&str] = &[
    "password",
    "passcode",
    "passphrase",
    "pin",
    "secret",
    "login",
    "logon",
    "signin",
    "credentials",
];
/// Two-word sign-in phrases, such as "log in as ... with ...".
const SIGN_IN: &[(&str, &str)] = &[
    ("log", "in"),
    ("log", "on"),
    ("log", "into"),
    ("sign", "in"),
    ("sign", "on"),
    ("sign", "into"),
];
/// Words that may stand between the two words of a sign-in, as in "sign me in".
const SIGN_IN_OBJECTS: &[&str] = &["me", "us", "him", "her", "them"];
const FIELD_LIMIT: usize = 160;
/// When the file grows past this, the oldest half is dropped.
const MAX_BYTES: u64 = 512 * 1024;

/// What the user answered when Howl asked before an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Approved,
    Declined,
    /// Nobody answered in time, which counts as no.
    TimedOut,
    /// The user stopped the request while it asked, which counts as no.
    Stopped,
}

/// How the log records a question that Stop closed or kept from opening.
pub const STOPPED_ANSWER: &str = "stopped by you, counted as no";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub at: SystemTime,
    pub instruction: String,
    pub control: String,
    pub action: String,
    pub result: String,
    pub approval: String,
}

impl Entry {
    /// One step the instruction loop ran, or tried to.
    pub fn step(clause: &str, report: &Report) -> Self {
        Self::step_after(clause, report, &Typed::default())
    }

    /// [`Entry::step`] for a step of a task, replay or command that typed `typed` before
    /// it.
    pub fn step_after(clause: &str, report: &Report, typed: &Typed) -> Self {
        let operation = report.operation.as_ref();
        let approval = match (report.outcome, report.approved) {
            (_, true) => "approved by you".to_string(),
            (StepOutcome::NeedsConfirmation(impact), _) => format!("asked first ({impact:?})"),
            _ => "not needed".to_string(),
        };
        let instruction = match report.outcome {
            StepOutcome::Shown => GUIDE_QUESTION.to_string(),
            _ => instruction_after(clause, operation, typed),
        };
        let (control, action) = match &report.gesture {
            Some(gesture) => {
                let touched = gesture.touched();
                let controls = report
                    .before
                    .elements
                    .iter()
                    .filter(|element| touched.contains(&element.reference))
                    .cloned();
                (
                    gesture_controls(gesture, controls, typed, &instruction),
                    gesture.words(&report.before).action.to_string(),
                )
            }
            None => (
                report.target.as_ref().map_or_else(
                    || "-".to_string(),
                    |target| {
                        control_text(&target.name, target.role, operation, typed, &instruction)
                    },
                ),
                operation.map_or_else(|| "-".to_string(), action_text),
            ),
        };
        Self {
            at: SystemTime::now(),
            instruction,
            control,
            action,
            result: if report.menu_opened {
                "menu opened, then skipped by you in preview; nothing was chosen"
            } else {
                outcome_text(report.outcome)
            }
            .to_string(),
            approval,
        }
    }

    /// The user's answer to a confirmation box.
    pub fn answer(detail: &ConfirmationDetail, answer: Answer, limit_seconds: u64) -> Self {
        let instruction = instruction_after(&detail.clause, Some(&detail.operation), &detail.typed);
        let target = control_text(
            &detail.target,
            detail.role,
            Some(&detail.operation),
            &detail.typed,
            &instruction,
        );
        let (control, action) = match &detail.gesture {
            Some(approval) => {
                let controls = approval
                    .gesture
                    .touched()
                    .into_iter()
                    .zip(&approval.touched)
                    .map(|(reference, (name, role))| Element {
                        reference,
                        role: *role,
                        name: name.clone(),
                    });
                (
                    format!(
                        "{} (asked about {target})",
                        gesture_controls(&approval.gesture, controls, &detail.typed, &instruction)
                    ),
                    approval.words.action.to_string(),
                )
            }
            None => (target, action_text(&detail.operation)),
        };
        Self::answered(instruction, control, action, answer, limit_seconds)
    }

    /// The user's answer to a question about one step of a multi-step task.
    /// `instruction`, `control` and `action` must already hold no typed text.
    pub fn answered(
        instruction: String,
        control: String,
        action: String,
        answer: Answer,
        limit_seconds: u64,
    ) -> Self {
        Self {
            at: SystemTime::now(),
            instruction,
            control,
            action,
            result: match answer {
                Answer::Approved => "will run",
                Answer::Declined | Answer::TimedOut | Answer::Stopped => {
                    "canceled, nothing was run"
                }
            }
            .to_string(),
            approval: match answer {
                Answer::Approved => "approved by you".to_string(),
                Answer::Declined => "declined by you".to_string(),
                Answer::TimedOut => format!("no answer in {limit_seconds} s, counted as no"),
                Answer::Stopped => STOPPED_ANSWER.to_string(),
            },
        }
    }

    /// A step of a multi-step task that ran outside the instruction loop, such as a key
    /// press or opening an app. `instruction`, `control` and `action` must already hold
    /// no typed text.
    pub fn window_step(
        instruction: String,
        control: String,
        action: String,
        outcome: StepOutcome,
        approved: bool,
    ) -> Self {
        Self {
            at: SystemTime::now(),
            instruction,
            control,
            action,
            result: outcome_text(outcome).to_string(),
            approval: if approved {
                "approved by you"
            } else {
                "not needed"
            }
            .to_string(),
        }
    }

    /// A screenshot of one window sent to the cloud model with a planner request: the
    /// window as [`window_label`] names it and the size only, never its title or pixels.
    pub fn screenshot(window: String, width: u32, height: u32) -> Self {
        Self {
            at: SystemTime::now(),
            instruction: window,
            control: "-".into(),
            action: "screenshot sent to the model".into(),
            result: format!("{width}x{height} pixels of this window only"),
            approval: "-".into(),
        }
    }

    /// A planner step question that Stop closed. The question's own words are left out,
    /// since they can quote text the model meant to type.
    pub fn stopped_step_question() -> Self {
        Self {
            at: SystemTime::now(),
            instruction: "-".into(),
            control: "-".into(),
            action: "step question".into(),
            result: "canceled, nothing was run".into(),
            approval: STOPPED_ANSWER.into(),
        }
    }

    /// The user picked Go for a step shown in preview. The step's own entry follows it.
    pub fn preview_go() -> Self {
        Self {
            action: "preview".into(),
            ..Self::note("Go by you; the next entry is how the step went")
        }
    }

    /// A correction the user gave a running task, typed or spoken. None of its words
    /// are kept: it can quote a window's caption, a field's contents or text the task
    /// is about to type, which the log never holds.
    pub fn correction() -> Self {
        Self::note("Correction received")
    }

    /// Something the user did to a running command, such as stopping or pausing it.
    pub fn note(result: &str) -> Self {
        Self {
            at: SystemTime::now(),
            instruction: "-".into(),
            control: "-".into(),
            action: "-".into(),
            result: result.into(),
            approval: "-".into(),
        }
    }

    /// One thing a saved-task replay did. A step is named by its number, never by its
    /// saved description, which can hold the text it types; a window is named by its
    /// program, never by its title, which can hold a filled-in parameter. `typed` holds
    /// the text the replay typed before, and notes any this event typed.
    pub fn replay(task: &str, event: &ReplayEvent<'_>, typed: &mut Typed) -> Self {
        let replay = format!("replay \"{}\"", open::for_log(task));
        let step = |index: usize| format!("{replay}, step {}", index + 1);
        match event {
            ReplayEvent::Started => Self {
                result: "started".into(),
                ..Self::note_for(replay)
            },
            ReplayEvent::Acted {
                step: index,
                report,
            } => {
                let entry = Self {
                    instruction: step(*index),
                    ..Self::step_after("", report, typed)
                };
                typed.note_outcome(&report.outcome, report.operation.as_ref());
                entry
            }
            ReplayEvent::Desktop {
                step: index,
                operation,
                approved,
                verification,
                sent,
            } => {
                match operation {
                    DesktopOperation::Press { chord, .. } if *sent => typed.note_key(chord),
                    _ if verification.is_some() => typed.note(None),
                    _ if *sent => typed.note_unsure_step(),
                    _ => {}
                }
                Self {
                    instruction: step(*index),
                    action: desktop_action(operation, typed),
                    result: match verification {
                        Some(verification) => outcome_text(StepOutcome::Completed(*verification)),
                        None => "could not act",
                    }
                    .into(),
                    approval: if *approved {
                        "approved by you"
                    } else {
                        "not needed"
                    }
                    .into(),
                    ..Self::note_for(step(*index))
                }
            }
            ReplayEvent::Passed {
                step: index,
                task_step,
            } => passed(task_step, step(*index), typed),
            ReplayEvent::Skipped { step: index } => Self {
                result: outcome_text(StepOutcome::Skipped).into(),
                ..Self::note_for(step(*index))
            },
            ReplayEvent::Shown { step: index, found } => Self {
                result: if *found {
                    "shown in preview, nothing was run"
                } else {
                    "shown in preview, not on screen now, nothing was run"
                }
                .into(),
                ..Self::note_for(step(*index))
            },
            ReplayEvent::Ended(outcome) => Self {
                result: ended_text(outcome),
                ..Self::note_for(replay)
            },
        }
    }

    fn note_for(instruction: String) -> Self {
        Self {
            instruction,
            ..Self::note("-")
        }
    }

    pub fn line(&self) -> String {
        format!(
            "{} | instruction: {} | control: {} | action: {} | result: {} | approval: {}",
            timestamp(self.at),
            field(&self.instruction),
            field(&self.control),
            field(&self.action),
            whole(&self.result),
            field(&self.approval),
        )
    }
}

/// [`instruction_after`] for a request that typed nothing before.
#[cfg(test)]
fn instruction_text(clause: &str, operation: Option<&Operation>) -> String {
    instruction_after(clause, operation, &Typed::default())
}

/// The instruction as it may be written down: any value Howl was asked to type is
/// replaced, and an instruction whose typed text cannot be picked out is hidden whole.
/// Text the request typed before, in `typed`, is hidden from the user's words too, as
/// [`Typed::hide`] hides it.
/// A mail draft or a link's query is hidden first, and an instruction that names a window
/// the run acted in is hidden whole.
fn instruction_after(clause: &str, operation: Option<&Operation>, typed: &Typed) -> String {
    if typed.names_a_window(clause) {
        return HIDDEN_INSTRUCTION.to_string();
    }
    let instruction = typed_hidden(clause.trim(), operation, typed);
    let (parts, _) = typed.split(operation.and_then(typed_text));
    if leaks(&instruction, &parts) {
        return HIDDEN_INSTRUCTION.to_string();
    }
    instruction
}

/// `clause` with the value `operation` types, and the text in `typed`, hidden, as
/// [`instruction_after`] hides them before a mail draft or a link's query.
fn typed_hidden(clause: &str, operation: Option<&Operation>, typed: &Typed) -> String {
    let (parts, words) = typed.split(None);
    let earlier = || hide(clause, &parts, &words).0;
    match operation.and_then(typed_text).map(str::trim) {
        Some(value) if !value.is_empty() => match hide(clause, &[known(value)], &[]).1 {
            true => {
                let parts: Vec<Vec<Glyph>> = parts.iter().cloned().chain([known(value)]).collect();
                hide(clause, &parts, &words).0
            }
            false => HIDDEN_INSTRUCTION.to_string(),
        },
        Some(_) => earlier(),
        None if operation.is_none() => NOT_UNDERSTOOD.to_string(),
        None if is_dictation(clause) || mentions_typing(clause) => HIDDEN_INSTRUCTION.to_string(),
        None => earlier(),
    }
}

/// An instruction as Howl may keep it in memory for the next task's model. It fails
/// closed: it is hidden whole when it names a sign-in or a secret, and when, after every
/// span is hidden, any value typed so far, or any four characters in a row of one, is
/// still in it, or a short value inside a longer word. The spans are found on the
/// instruction as the user wrote it and merged where they overlap, then hidden in one
/// pass: each value in `typed` (one of three or more characters wherever it occurs, a
/// shorter one as a whole word, as [`Typed::hide`] finds them), and a mail draft or a
/// link's query from where [`open::for_log`] starts hiding it. One that asks to type
/// and holds no typed value is hidden whole too, since its text cannot be told apart,
/// whatever draft or query was hidden.
pub fn remembered_instruction(clause: &str, typed: &Typed) -> String {
    if mentions_sign_in(clause) {
        return HIDDEN_INSTRUCTION.to_string();
    }
    let clause = clause.trim();
    let (parts, words) = typed.split(None);
    let (kept, typed_found) = hide(clause, &parts, &words);
    let values: Vec<Vec<Glyph>> = parts.into_iter().chain(words).collect();
    let rest = [HIDDEN_TEXT, open::DRAFT_HIDDEN, open::QUERY_HIDDEN]
        .iter()
        .fold(kept.clone(), |rest, mark| rest.replace(mark, "\0"));
    let still_typed = leaks(&kept, &values)
        || values.iter().any(|value| {
            let found = |value: &[Glyph]| {
                rest.char_indices()
                    .any(|(at, _)| prefix_match(&rest[at..], value).is_some())
            };
            found(value) || value.len() >= 4 && value.windows(4).any(found)
        });
    match typed_found {
        _ if still_typed => HIDDEN_INSTRUCTION.to_string(),
        false if is_dictation(clause) || mentions_typing(clause) => HIDDEN_INSTRUCTION.to_string(),
        _ => kept,
    }
}

/// A control's name as it may be written down, beside `instruction` as it is written
/// down. A text field (an edit box, document or editable combo box) is named by its
/// kind, since its name can be what it holds. Any other control can be a read-only combo
/// box, slider or spinner whose name is its value, so its name is kept only when the
/// instruction, as the log line writes it, already says it as a whole word or phrase;
/// a button's or checkbox's name is a label. The value Howl typed in this step, and as
/// a whole word or phrase any in `typed` before it, is replaced in every name that is
/// kept.
pub fn control_text(
    name: &str,
    role: Role,
    operation: Option<&Operation>,
    typed: &Typed,
    instruction: &str,
) -> String {
    if typed.names_a_window(name) {
        return window_label(None, typed);
    }
    let label = typed.hide_with(name, operation.and_then(typed_text));
    match role {
        Role::Edit => "edit box".into(),
        Role::Document => "document".into(),
        Role::Button | Role::Checkbox => label,
        Role::Other if label.trim().is_empty() || says(instruction, label.trim()) => label,
        Role::Other => "control".into(),
    }
}

/// The controls a gesture touched, each named as [`control_text`] names it. A gesture
/// types nothing itself, so only text in `typed` is left out.
fn gesture_controls(
    gesture: &Gesture,
    touched: impl IntoIterator<Item = Element>,
    typed: &Typed,
    instruction: &str,
) -> String {
    let labels = Snapshot {
        version: 0,
        quality: TreeQuality::Usable,
        elements: touched
            .into_iter()
            .map(|element| Element {
                name: control_text(&element.name, element.role, None, typed, instruction),
                ..element
            })
            .collect(),
    };
    gesture.words(&labels).controls
}

/// The text a task, replay or command has typed so far, so text an app shows later,
/// such as a label or a title that repeats it, is logged without it. A run of character
/// key presses counts as one typed value. It also keeps the captions of the windows the
/// run acted in, which a control's name or the instruction may repeat but the log never
/// names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Typed {
    values: Vec<Vec<Glyph>>,
    /// The captions of the windows the run acted in.
    windows: Vec<String>,
    /// The values that are runs of key presses the next character key extends.
    open: Vec<usize>,
    /// A step that may have moved the focus came after the open runs: the next character
    /// key extends copies of them, leaving them as they were, and starts a run of its own.
    fork: bool,
}

impl Typed {
    /// Remember `caption`, a window the run acts in, so the log never names it.
    pub fn see_window(&mut self, caption: &str) {
        if !caption.trim().is_empty() && !self.windows.iter().any(|seen| seen == caption) {
            self.windows.push(caption.to_owned());
        }
    }

    /// Whether `text` repeats or holds a window caption this run acted in, as
    /// [`names_a_window`] judges it.
    pub fn names_a_window(&self, text: &str) -> bool {
        names_a_window(&self.windows, text)
    }

    /// Remember the text `operation` types, if any. Any action ends a run of keys.
    pub fn note(&mut self, operation: Option<&Operation>) {
        self.end_runs();
        if let Some(value) = operation.and_then(typed_text).map(str::trim)
            && !value.is_empty()
        {
            self.values.push(known(value));
        }
    }

    /// Remember the text `operation` may have typed in a step that ended with `outcome`:
    /// all of it when the step ran, and every start of it when Windows took only part of
    /// it. A step that sent nothing is not remembered, so it ends no run of keys. One
    /// that typed nothing and may have sent its input may or may not have moved the
    /// focus, so the keys around it are remembered both joined and apart.
    pub fn note_outcome(&mut self, outcome: &StepOutcome, operation: Option<&Operation>) {
        match outcome {
            StepOutcome::Completed(_) => self.note(operation),
            StepOutcome::ActionFailed(ActionError::Interrupted) => {
                match operation.and_then(typed_text).map(str::trim) {
                    Some(text) if !text.is_empty() => {
                        self.end_runs();
                        let value = known(text);
                        for end in 1..=value.len() {
                            self.values.push(value[..end].to_vec());
                        }
                    }
                    _ => self.note_unsure_step(),
                }
            }
            _ => {}
        }
    }

    /// Remember that a step which typed nothing may have sent its input, so the focus
    /// may or may not have moved: the keys around it count both joined and apart.
    pub fn note_unsure_step(&mut self) {
        self.fork = !self.open.is_empty();
    }

    fn end_runs(&mut self) {
        self.open.clear();
        self.fork = false;
    }

    /// Remember the character `keys` type, if they type one, as part of every open run,
    /// or of a new run when none is open or the focus may have moved.
    pub fn note_key(&mut self, keys: &str) {
        let Some(typed) = keys.parse().ok().as_ref().and_then(typed_char) else {
            self.end_runs();
            return;
        };
        if std::mem::take(&mut self.fork) {
            let copies = self
                .open
                .iter()
                .map(|&run| self.values[run].clone())
                .collect::<Vec<_>>();
            self.open.clear();
            for copy in copies {
                self.open.push(self.values.len());
                self.values.push(copy);
            }
            self.open.push(self.values.len());
            self.values.push(Vec::new());
        } else if self.open.is_empty() {
            self.open.push(self.values.len());
            self.values.push(Vec::new());
        }
        for &run in &self.open {
            self.values[run].push(typed);
        }
    }

    /// `text`, which an app or the model wrote, as the log may hold it: every value typed
    /// so far replaced, one of three or more characters wherever it occurs, a shorter one
    /// where it stands as a whole word, so a single letter never garbles the words around
    /// it; and a mail draft or a link's query hidden, as [`open::for_log`] hides it. All of
    /// them are found on `text` as written and hidden in one pass. When a trace of either
    /// is still left, [`leaks`], the whole text is hidden.
    pub fn hide(&self, text: &str) -> String {
        self.hide_with(text, None)
    }

    /// [`Typed::hide`], with `current` typed too.
    pub fn hide_with(&self, text: &str, current: Option<&str>) -> String {
        let (parts, words) = self.split(current);
        let (hidden, _) = hide(text, &parts, &words);
        if leaks(&hidden, &parts) {
            return HIDDEN_TEXT.to_string();
        }
        hidden
    }

    /// The values typed so far and `current`, split into those [`Typed::hide`] hides
    /// wherever they occur and those it hides only as whole words. A value with no
    /// known character, such as one shifted key, would match any text and is left out.
    fn split(&self, current: Option<&str>) -> (Vec<Vec<Glyph>>, Vec<Vec<Glyph>>) {
        self.values
            .iter()
            .cloned()
            .chain(current.map(|value| known(value.trim())))
            .filter(|value| {
                value
                    .iter()
                    .any(|typed| matches!(typed, Glyph::Known(c) if *c != ' '))
            })
            .partition(|value| value.len() >= 3)
    }
}

/// One character of typed text, or one typed by a key whose character depends on the
/// keyboard layout and so matches any character. Text typed as a value is all known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    Known(char),
    Unknown,
}

/// `text`, every character of it known.
fn known(text: &str) -> Vec<Glyph> {
    text.chars().map(Glyph::Known).collect()
}

/// The character a key chord types, if it types one. Ctrl+Alt counts, as AltGr types
/// characters on many layouts. What AltGr makes of any key, or Shift of a key other
/// than a letter, depends on the layout, so it is [`Glyph::Unknown`].
pub fn typed_char(chord: &Chord) -> Option<Glyph> {
    let Modifiers { ctrl, alt, shift } = chord.modifiers;
    if ctrl != alt {
        return None;
    }
    let typed = match chord.key {
        Key::Letter(letter) if !alt => return Some(Glyph::Known(letter)),
        Key::Letter(letter) => letter,
        Key::Digit(digit) => char::from_digit(u32::from(digit), 10)?,
        Key::Space => ' ',
        Key::Plus => '+',
        Key::Minus => '-',
        Key::Comma => ',',
        Key::Period => '.',
        _ => return None,
    };
    Some(if shift || alt {
        Glyph::Unknown
    } else {
        Glyph::Known(typed)
    })
}

/// Whether `keys` name a chord that types a character.
pub fn types_a_character(keys: &str) -> bool {
    keys.parse::<Chord>()
        .is_ok_and(|chord| typed_char(&chord).is_some())
}

fn typed_text(operation: &Operation) -> Option<&str> {
    match operation {
        Operation::SetValue(text) | Operation::Append(text) | Operation::AppendSpoken(text) => {
            Some(text)
        }
        _ => None,
    }
}

fn mentions_typing(clause: &str) -> bool {
    let words: Vec<&str> = clause
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let typing = |word: &&str| {
        TYPING_WORDS
            .iter()
            .any(|typing| word.eq_ignore_ascii_case(typing))
    };
    words.iter().any(typing) || mentions_sign_in(clause)
}

/// `text` lowercased one character at a time, as [`prefix_match`] compares text, so
/// both sides of a comparison fold alike (a final sigma included).
fn fold(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// The double quotes that open or close a quoted name.
const DOUBLE_QUOTES: &str = "\"\u{201c}\u{201d}";

/// `name` folded with [`fold`], without what is never part of a name: spaces, quotes
/// and brackets around it, and a closing backslash, possessive 's or sentence mark.
fn name_form(name: &str) -> String {
    let mut name = fold(name);
    loop {
        let trimmed = name
            .trim()
            .trim_matches(|c: char| QUOTES.contains(c) || "()".contains(c))
            .trim_end_matches(|c: char| ".,;:!?\\".contains(c));
        let trimmed = ["'s", "\u{2019}s"]
            .into_iter()
            .find_map(|mark| trimmed.strip_suffix(mark))
            .unwrap_or(trimmed);
        if trimmed.len() == name.len() {
            return name;
        }
        name = trimmed.to_owned();
    }
}

/// The byte ranges of `text` from each double quote to the one that closes it, marks
/// included; a last quote that nothing closes, such as the inch mark in 27", is text.
fn quoted_spans(text: &str) -> Vec<(usize, usize)> {
    let marks: Vec<(usize, usize)> = text
        .char_indices()
        .filter(|(_, c)| DOUBLE_QUOTES.contains(*c))
        .map(|(at, c)| (at, at + c.len_utf8()))
        .collect();
    marks
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[open, close]| (open.0, close.1))
        .collect()
}

/// The names `text` writes: each quoted span whole, and each run of the rest between
/// spaces, all in [`name_form`].
fn operands(text: &str) -> Vec<String> {
    let text = fold(text);
    let spans = quoted_spans(&text);
    let mut names = Vec::new();
    let mut at = 0;
    for &(start, end) in spans.iter().chain([&(text.len(), text.len())]) {
        names.extend(text[at..start].split_whitespace().map(name_form));
        names.push(name_form(&text[start..end]));
        at = end;
    }
    names.retain(|name| !name.is_empty());
    names
}

/// `text`, a target or label a model wrote or a control's name, as the activity log
/// may hold it when the model was shown `noted` (the user's About me and app notes).
/// - Replaced whole by [`NOTE_TEXT`] when a note's path or name (see [`note_names`]) is
///   inside it or it is inside one, whatever the user typed or the screen shows.
/// - Otherwise each word of a note (see [`note_words`]) is replaced where it stands
///   whole, and any Chinese, Japanese or Korean character of a note wherever it stands.
pub fn hide_noted(text: &str, noted: &[String]) -> String {
    // Privacy first: a target that shares a path or name with a note, either one
    // inside the other, is never logged, even when the user typed it too or the
    // screen shows it. A path is matched anywhere in the target, a name only as a
    // whole word.
    let target = name_form(text);
    let inside = |outer: &str, inner: &str| {
        if inner.contains(|c: char| c.is_ascii_punctuation()) {
            outer.contains(inner)
        } else {
            let inner = self::known(inner);
            outer
                .char_indices()
                .any(|(at, _)| whole_match(outer, at, &inner, "").is_some())
        }
    };
    let overlaps = !target.is_empty()
        && noted
            .iter()
            .flat_map(|note| note_names(note))
            .any(|name| inside(&target, &name) || inside(&name, &target));
    if overlaps {
        return NOTE_TEXT.to_string();
    }
    let mut note_words: Vec<Vec<Glyph>> = Vec::new();
    // A name can be shown with the spaces run together, as "PriyaRaman" for "Priya
    // Raman", so glued words are hidden too. Every word counts, a lowercase particle
    // included, since "MariadoCarmo" glues "Maria do Carmo"; the run is measured in
    // characters, as the label's own are counted. Only each adjacent pair is needed:
    // a longer run is those pairs one after another, and hide_as merges spans that
    // touch, so hiding the pairs hides exactly the run's text. A pair longer than the
    // label can never match it.
    let mut glued: Vec<Vec<Glyph>> = Vec::new();
    let limit = text.chars().count();
    for note in noted {
        let every = self::note_words(note, false);
        let mut run = String::new();
        for pair in every.windows(2) {
            run.clear();
            run.push_str(&pair[0]);
            run.push_str(&pair[1]);
            if run.chars().count() <= limit {
                glued.push(self::known(&run));
            }
        }
        note_words.extend(
            self::note_words(note, true)
                .into_iter()
                .map(|word| self::known(&word)),
        );
    }
    // Chinese, Japanese and Korean text has no spaces between words, so every
    // character of it counts as a word wherever it stands.
    let note_chars: Vec<Vec<Glyph>> = noted
        .iter()
        .flat_map(|note| note.chars().filter(|c| is_cjk(*c)))
        .map(|c| vec![Glyph::Known(c)])
        .collect();
    let parts: Vec<Vec<Glyph>> = note_chars.into_iter().chain(glued).collect();
    hide_as(text, &parts, &note_words, NOTE_TEXT).0
}

/// The paths and names `note` writes, as [`operands`] finds them. A [`COMMON_WORDS`]
/// word counts too wherever the note capitalises it, as in "An Nguyen" or "Do".
fn note_names(note: &str) -> Vec<String> {
    let capitalised: Vec<String> = note
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.starts_with(char::is_uppercase))
        .map(fold)
        .collect();
    operands(note)
        .into_iter()
        .filter(|name| !COMMON_WORDS.contains(&name.as_str()) || capitalised.contains(name))
        .collect()
}

/// The words of `note`, split at every character that is not a letter or digit, but
/// for a drive letter, as in C:\ or C:/. With `skip_common`, a [`COMMON_WORDS`] word
/// the note writes in lowercase outside a path is left out.
fn note_words(note: &str, skip_common: bool) -> Vec<String> {
    let mut words = Vec::new();
    let mut rest = note;
    while let Some(start) = rest.find(char::is_alphanumeric) {
        let word_and_after = &rest[start..];
        let end = word_and_after
            .find(|c: char| !c.is_alphanumeric())
            .unwrap_or(word_and_after.len());
        let (word, after) = word_and_after.split_at(end);
        let drive = word.len() == 1
            && word.as_bytes()[0].is_ascii_alphabetic()
            && (after.starts_with(":\\") || after.starts_with(":/"));
        let at = note.len() - word_and_after.len();
        let common = skip_common && COMMON_WORDS.contains(&word) && !in_a_path(note, at, at + end);
        if !drive && !common {
            words.push(word.to_owned());
        }
        rest = after;
    }
    words
}

/// Whether the word at `start..end` of `note` lies inside a path: inside a quoted
/// span that holds a \ or /, or in or after a run holding one on its line.
fn in_a_path(note: &str, start: usize, end: usize) -> bool {
    let has_separator = |text: &str| text.contains(['\\', '/']);
    let quoted = quoted_spans(note)
        .into_iter()
        .chain(single_quoted_spans(note))
        .any(|(open, close)| open < start && end < close && has_separator(&note[open..close]));
    let line_start = note[..start].rfind('\n').map_or(0, |at| at + 1);
    let run_end = note[end..]
        .find(char::is_whitespace)
        .map_or(note.len(), |at| end + at);
    quoted || has_separator(&note[line_start..run_end])
}

/// The byte ranges of `text` from each single quote that opens a run to the next one
/// that closes a run, marks included.
fn single_quoted_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut open = None;
    let mut previous = ' ';
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let next = chars.peek().map_or(' ', |&(_, next)| next);
        match open {
            None if "'\u{2018}".contains(c) && !previous.is_alphanumeric() => open = Some(at),
            Some(from) if "'\u{2019}".contains(c) && !next.is_alphanumeric() => {
                spans.push((from, at + c.len_utf8()));
                open = None;
            }
            _ => {}
        }
        previous = c;
    }
    spans
}

/// Whether `clause` names a sign-in or a secret, such as a password or PIN.
fn mentions_sign_in(clause: &str) -> bool {
    let words: Vec<&str> = clause
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let secret = |word: &&str| {
        SECRET_WORDS
            .iter()
            .any(|secret| word.eq_ignore_ascii_case(secret))
    };
    let is = |word: &str, wanted: &str| word.eq_ignore_ascii_case(wanted);
    let signs_in = |at: usize| {
        let next = |n: usize| words.get(at + n).copied().unwrap_or_default();
        let (verb, then) = match SIGN_IN_OBJECTS.iter().any(|object| is(next(1), object)) {
            true => (words[at], next(2)),
            false => (words[at], next(1)),
        };
        SIGN_IN.iter().any(|(a, b)| is(verb, a) && is(then, b))
    };
    words.iter().any(secret) || (0..words.len()).any(signs_in)
}

/// Marks that join the letters or digits on either side into one word or number, as
/// in 12,000, 12-3 or 12.5, when judging whether the user named a control.
const JOINERS: &str = ",.-/:_'";

/// Whether `instruction`, as the log line writes it, holds `name` as a whole word or
/// phrase. The match must lie in the part the line keeps, but whether it is whole is
/// judged on the full wording, so a cut never turns "120" into "12…".
fn says(instruction: &str, name: &str) -> bool {
    let wording = whole(instruction);
    let kept = match wording.char_indices().nth(FIELD_LIMIT) {
        Some(_) => wording
            .char_indices()
            .nth(FIELD_LIMIT - 1)
            .map_or(wording.len(), |(cut, _)| wording[..cut].trim_end().len()),
        None => wording.len(),
    };
    wording.char_indices().any(|(at, _)| {
        whole_match(&wording, at, &known(name), JOINERS).is_some_and(|length| at + length <= kept)
    })
}

/// The byte length of `name` at byte `at` of `text`, ignoring case, when it stands
/// there whole: on a side where `name` ends in a letter or digit, `text` has none
/// beside it, directly or across one of `joiners`.
fn whole_match(text: &str, at: usize, name: &[Glyph], joiners: &str) -> Option<usize> {
    let length = prefix_match(&text[at..], name)?;
    let before = joined(name.first(), text[..at].chars().rev(), joiners);
    let after = joined(name.last(), text[at + length..].chars(), joiners);
    (!before && !after).then_some(length)
}

/// Whether `edge`, a letter or digit or a character only known to be typed, joins the
/// characters `beside` it into one word.
fn joined(edge: Option<&Glyph>, mut beside: impl Iterator<Item = char>, joiners: &str) -> bool {
    edge.is_some_and(|edge| match edge {
        Glyph::Known(edge) => edge.is_alphanumeric(),
        Glyph::Unknown => true,
    }) && match beside.next() {
        Some(c) if c.is_alphanumeric() => true,
        Some(c) => joiners.contains(c) && beside.next().is_some_and(char::is_alphanumeric),
        None => false,
    }
}

/// Replace in `clause` every case-insensitive occurrence of any of `parts`, and of any
/// of `words` where no letter or digit is joined to it, the longest first where they
/// overlap, and a mail draft or a link's query from where [`open::private_part`] finds
/// it, all found on `clause` as written and hidden in one pass, so a replacement is
/// never searched again and a typed value that runs into the draft or query hides it
/// too. Also returns whether any typed value occurs, so the caller can hide the whole
/// instruction when it does not.
fn hide(clause: &str, parts: &[Vec<Glyph>], words: &[Vec<Glyph>]) -> (String, bool) {
    hide_as(clause, parts, words, HIDDEN_TEXT)
}

/// The patterns to find, grouped by the first character each can match, so a position
/// of the text is only tried against the patterns that can start there.
struct Starts<'a> {
    by_first: HashMap<char, Vec<&'a [Glyph]>>,
    any: Vec<&'a [Glyph]>,
}

impl<'a> Starts<'a> {
    fn new(patterns: &'a [Vec<Glyph>]) -> Self {
        let mut by_first: HashMap<char, Vec<&'a [Glyph]>> = HashMap::new();
        let mut any = Vec::new();
        for pattern in patterns {
            match pattern.first() {
                Some(Glyph::Known(c)) => {
                    by_first
                        .entry(first_folded(*c))
                        .or_default()
                        .push(pattern.as_slice());
                }
                Some(Glyph::Unknown) => any.push(pattern.as_slice()),
                None => {}
            }
        }
        Self { by_first, any }
    }

    /// The patterns that can match at a position of the text holding `c`: those that
    /// start with the character [`prefix_match`] compares first, and those that match
    /// any character.
    fn at(&self, c: char) -> impl Iterator<Item = &'a [Glyph]> + '_ {
        self.by_first
            .get(&first_folded(c))
            .into_iter()
            .flatten()
            .copied()
            .chain(self.any.iter().copied())
    }
}

/// The first character [`prefix_match`] compares for `c`: the first of its folded form,
/// taken the same way for a pattern and for the text, so no real match is ever skipped.
fn first_folded(c: char) -> char {
    folded(c).next().unwrap_or(c)
}

#[cfg(test)]
thread_local! {
    /// The part matches a test has tried, counted for the long-label cost test.
    static MATCH_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`prefix_match`] at `at` of `clause`, counting the attempt in test builds so the
/// long-label cost test can bound the work without a clock.
fn attempt_match(clause: &str, at: usize, pattern: &[Glyph]) -> Option<usize> {
    #[cfg(test)]
    MATCH_ATTEMPTS.with(|attempts| attempts.set(attempts.get() + 1));
    prefix_match(&clause[at..], pattern)
}

/// [`hide`], with `marker` in place of each value.
fn hide_as(
    clause: &str,
    parts: &[Vec<Glyph>],
    words: &[Vec<Glyph>],
    marker: &str,
) -> (String, bool) {
    let private = open::private_part(clause);
    let cut = private.map_or(clause.len(), |(at, _)| at);
    let part_starts = Starts::new(parts);
    let word_starts = Starts::new(words);
    let mut spans: Vec<(usize, usize)> = clause
        .char_indices()
        .flat_map(|(at, c)| {
            part_starts
                .at(c)
                .filter_map(move |part| attempt_match(clause, at, part))
                .chain(
                    word_starts
                        .at(c)
                        .filter_map(move |word| whole_match(clause, at, word, "")),
                )
                .filter(|length| *length > 0)
                .map(move |length| (at, at + length))
        })
        .collect();
    let found = !spans.is_empty();
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    let mut hidden = String::with_capacity(clause.len());
    let mut at = 0;
    for (start, end) in merged.into_iter().take_while(|(start, _)| *start < cut) {
        hidden.push_str(&clause[at..start]);
        hidden.push_str(marker);
        at = end;
    }
    if at < cut {
        hidden.push_str(&clause[at..cut]);
    }
    if let Some((_, private)) = private {
        hidden.push_str(private);
    }
    (hidden, found)
}

/// Whether `logged`, without the marks that stand for hidden text, still holds a trace of
/// what the log never keeps: a mail draft or a link's query, or four characters in a
/// row, with no space among them, of any of `values`.
fn leaks(logged: &str, values: &[Vec<Glyph>]) -> bool {
    let left = [HIDDEN_TEXT, open::DRAFT_HIDDEN, open::QUERY_HIDDEN]
        .iter()
        .fold(logged.to_owned(), |left, mark| left.replace(mark, " "));
    if open::private_part(&left).is_some_and(|(at, _)| !left[at..].trim().is_empty()) {
        return true;
    }
    let left = left.to_lowercase();
    values.iter().any(|value| {
        value.windows(4).any(|run| {
            let run: Option<String> = run
                .iter()
                .map(|glyph| match glyph {
                    Glyph::Known(c) if !c.is_whitespace() => {
                        Some(c.to_lowercase().collect::<String>())
                    }
                    _ => None,
                })
                .collect();
            run.is_some_and(|run| left.contains(&run))
        })
    })
}

/// The byte length of the start of `haystack` that equals `needle`, ignoring case and
/// compatibility width (see [`folded`]). A [`Glyph::Unknown`] in `needle` matches any
/// one character.
fn prefix_match(haystack: &str, needle: &[Glyph]) -> Option<usize> {
    let mut wanted = needle
        .iter()
        .flat_map(|glyph| match glyph {
            Glyph::Known(c) => folded(*c).map(Glyph::Known).collect::<Vec<_>>(),
            Glyph::Unknown => vec![Glyph::Unknown],
        })
        .peekable();
    let mut length = 0;
    for character in haystack.chars() {
        if wanted.peek().is_none() {
            break;
        }
        length += character.len_utf8();
        if wanted.next_if_eq(&Glyph::Unknown).is_some() {
            continue;
        }
        for lower in folded(character) {
            if wanted.next() != Some(Glyph::Known(lower)) {
                return None;
            }
        }
    }
    wanted.peek().is_none().then_some(length)
}

/// One character as [`prefix_match`] compares it: the compatibility form NFKC gives
/// the width variants, a fullwidth ASCII form as its ASCII character and the
/// ideographic space as a space, then lowercased. It stays one character per
/// character, so a match's byte span in the text is unchanged.
fn folded(c: char) -> impl Iterator<Item = char> {
    let c = match c {
        '\u{3000}' => ' ',
        '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
        _ => c,
    };
    c.to_lowercase()
}

/// What the action was, never with the text it typed.
pub fn action_text(operation: &Operation) -> String {
    match operation {
        Operation::Invoke => "click".into(),
        Operation::DoubleClick => "double-click".into(),
        Operation::Focus => "focus".into(),
        Operation::SetValue(text) if text.is_empty() => "clear".into(),
        Operation::SetValue(text) => format!("type {} (text not logged)", characters(text)),
        Operation::Append(text) | Operation::AppendSpoken(text) => {
            format!("add {} (text not logged)", characters(text))
        }
        Operation::Toggle => "toggle".into(),
        Operation::Select => "select".into(),
        Operation::Scroll { .. } => "scroll".into(),
        Operation::Explorer(_) => "change folder".into(),
    }
}

/// A replayed window action, by program and key, never with a window title, and
/// without the text in `typed`.
fn desktop_action(operation: &DesktopOperation, typed: &Typed) -> String {
    match operation {
        DesktopOperation::Open(app) => format!("open {}", typed.hide(&app.label())),
        DesktopOperation::SwitchTo(view) => {
            format!("switch to {}", window_label(Some(&view.process), typed))
        }
        DesktopOperation::Press { chord, .. } if types_a_character(chord) => {
            CHARACTER_KEY.to_string()
        }
        DesktopOperation::Press { chord, .. } => format!("press {chord}"),
        DesktopOperation::WaitFor { window: wanted, .. } => {
            format!(
                "wait for {}",
                window_label(wanted.process.as_deref(), typed)
            )
        }
    }
}

/// A window by its program, never by its title, and without the text in `typed`.
pub fn window_label(process: Option<&str>, typed: &Typed) -> String {
    match process_stem(process.unwrap_or("")) {
        stem if stem.is_empty() => "a window".to_string(),
        stem => format!("the {} window", typed.hide(&stem)),
    }
}

/// A replayed step that finished without an action: a check, never with its saved control
/// name (it can be text the person typed while recording), or a switch to a window already
/// in front.
fn passed(task_step: &TaskStep, instruction: String, typed: &Typed) -> Entry {
    let (control, action, result) = match task_step {
        TaskStep::Check { .. } => ("-".into(), "check a control appears".into(), "done"),
        TaskStep::SwitchTo(window) => (
            "-".into(),
            format!(
                "switch to {}",
                window_label(window.process.as_deref(), typed)
            ),
            "already in front",
        ),
        _ => ("-".into(), "-".into(), "done"),
    };
    Entry {
        control,
        action,
        result: result.into(),
        ..Entry::note_for(instruction)
    }
}

/// How a replay ended. Neither a window title nor free engine error text is written: either
/// can hold a filled-in parameter or text the replay typed. Howl's fixed reasons are.
fn ended_text(outcome: &ReplayOutcome) -> String {
    let stop = match outcome {
        ReplayOutcome::Completed => return "completed".into(),
        ReplayOutcome::NotStarted { error, .. } => return format!("not started: it {error}"),
        ReplayOutcome::Stopped(stop) => stop,
    };
    let at = stop.step + 1;
    match &stop.reason {
        reason if stopped_by_user(reason) => format!("stopped by you at step {at}"),
        StopReason::Declined(_) => format!("declined at step {at}: {}", stop.reason),
        StopReason::Blocked(_) => format!("blocked at step {at}: {}", stop.reason),
        StopReason::WindowNotFound(_) => {
            format!("failed at step {at}: the window it needs is not open")
        }
        StopReason::Failed(reason) if !fixed_reason(reason) => {
            format!("failed at step {at}: it could not be carried out")
        }
        reason => format!("failed at step {at}: {reason}"),
    }
}

fn characters(text: &str) -> String {
    match text.chars().count() {
        1 => "1 character".into(),
        count => format!("{count} characters"),
    }
}

fn outcome_text(outcome: StepOutcome) -> &'static str {
    match outcome {
        StepOutcome::Unmatched => "no matching control",
        StepOutcome::Ambiguous => "more than one control matched, asked which",
        StepOutcome::NeedsConfirmation(_) => "waiting for your approval",
        StepOutcome::Blocked => "blocked",
        StepOutcome::PasswordField => "refused, a password field has focus",
        StepOutcome::ActionFailed(_) => "could not act",
        StepOutcome::Completed(Verification::Verified) => "done",
        StepOutcome::Completed(Verification::Unknown) => "sent, no change confirmed",
        StepOutcome::Stopped => "stopped before acting",
        StepOutcome::Shown => "shown, nothing was run",
        StepOutcome::Skipped => "skipped by you in preview, nothing was run",
        StepOutcome::UnreadWindow => "the window could not be read",
    }
}

/// One line per entry: no line breaks, tabs or separators from the text itself, and a
/// bounded length.
fn field(text: &str) -> String {
    let clean = whole(text);
    if clean.chars().count() > FIELD_LIMIT {
        let head: String = clean.chars().take(FIELD_LIMIT - 1).collect();
        format!("{}…", head.trim_end())
    } else {
        clean
    }
}

/// A field as [`field`] writes it, but whole: the result is always Howl's own words, such
/// as why a task stopped, and is kept to the end.
pub fn whole(text: &str) -> String {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() || c == '|' { ' ' } else { c })
        .collect();
    match clean.trim() {
        "" => "-".into(),
        clean => clean.to_owned(),
    }
}

/// Whether `text`, as the activity log would write it, repeats or holds a window caption
/// in `seen`, as a control's name, a point's label or the element under a point can. Case
/// and runs of spaces are ignored.
pub fn names_a_window(seen: &[String], text: &str) -> bool {
    let logged = |text: &str| {
        whole(text)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let text = logged(text);
    seen.iter().any(|caption| {
        open::quotes_caption(&text, caption) || {
            let caption = logged(caption);
            caption != "-" && text.contains(&caption)
        }
    })
}

/// UTC, to the second: `2026-12-16T05:12:03Z`.
pub fn timestamp(at: SystemTime) -> String {
    let seconds = at
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (days, time) = (seconds / 86_400, seconds % 86_400);
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3_600,
        time % 3_600 / 60,
        time % 60
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// The log file. The tray's window thread and its command thread both write to it.
pub struct ActivityLog {
    path: Option<PathBuf>,
    lock: Mutex<()>,
}

impl ActivityLog {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    /// `%LOCALAPPDATA%\HowlPC\activity.log`.
    pub fn default_path() -> Option<PathBuf> {
        std::env::var_os("LOCALAPPDATA")
            .map(|root| PathBuf::from(root).join("HowlPC").join("activity.log"))
    }

    pub fn append(&self, entry: &Entry) -> io::Result<()> {
        let path = self.require_path()?;
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let fresh = fs::metadata(path).map_or(true, |meta| meta.len() == 0);
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        if fresh {
            writeln!(file, "{HEADER}")?;
        }
        writeln!(file, "{}", entry.line())?;
        let length = file.metadata()?.len();
        drop(file);
        if length > MAX_BYTES {
            trim(path)?;
        }
        Ok(())
    }

    /// Record an entry; a log that cannot be written never stops a command.
    pub fn record(&self, entry: Entry) {
        let _ = self.append(&entry);
    }

    /// Ensure the file exists, so it can be opened even before anything ran.
    pub fn ensure(&self) -> io::Result<&Path> {
        let path = self.require_path()?;
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        if fs::metadata(path).is_err() {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, format!("{HEADER}\n"))?;
        } else if let Some(entries) = fs::read_to_string(path)
            .ok()
            .and_then(|text| text.strip_prefix(ZIPLINE_HEADER).map(str::to_owned))
        {
            // The log keeps its old header if it cannot be replaced whole.
            let _ = replace(path, &format!("{HEADER}{entries}"));
        }
        Ok(path)
    }

    /// Empty the log, leaving only its header.
    pub fn clear(&self) -> io::Result<()> {
        let path = self.require_path()?;
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, format!("{HEADER}\n"))
    }

    fn require_path(&self) -> io::Result<&Path> {
        self.path.as_deref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "local settings folder unavailable")
        })
    }
}

/// Keep the header and the newer half of the entries.
fn trim(path: &Path) -> io::Result<()> {
    let text = fs::read_to_string(path)?;
    let body = text
        .strip_prefix(HEADER)
        .unwrap_or(&text)
        .trim_start_matches('\n');
    // A newline byte is never part of a multi-byte character, so cutting just after one
    // keeps every line whole and valid UTF-8.
    let keep_from = body.len() / 2;
    let start = body.as_bytes()[keep_from..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(body.len(), |offset| keep_from + offset + 1);
    replace(path, &format!("{HEADER}\n{}", &body[start..]))
}

/// Write `text` to a temporary file beside `path`, then rename it over `path`, so a
/// failed write leaves the log as it was.
fn replace(path: &Path, text: &str) -> io::Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let result = fs::write(&temporary, text).and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use howlpc::{
        safety::contract::Impact,
        uia::contract::{Element, ElementRef, Role, Snapshot, TreeQuality},
    };
    use std::time::Duration;

    fn temp_log(name: &str) -> (ActivityLog, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "howlpc-activity-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos())
        ));
        let path = dir.join("activity.log");
        (ActivityLog::new(Some(path.clone())), path)
    }

    fn report(
        outcome: StepOutcome,
        role: Role,
        name: &str,
        operation: Operation,
        approved: bool,
    ) -> Report {
        Report {
            outcome,
            before: Snapshot {
                version: 1,
                quality: TreeQuality::Usable,
                elements: Vec::new(),
            },
            target: Some(Element {
                reference: ElementRef { snapshot: 1, id: 2 },
                role,
                name: name.into(),
            }),
            operation: Some(operation),
            gesture: None,
            impact: Some(Impact::Routine),
            bounds: None,
            approved,
            suggested: false,
            dialog: None,
            menu_opened: false,
            changed_while_waiting: false,
        }
    }

    #[test]
    fn hands_free_transcripts_are_masked_in_the_activity_log() {
        // A hands-free utterance is a spoken instruction: it reaches the log as the
        // step's clause, and what it typed is hidden by the shared masker.
        let secret = "SECRET-7731";
        let step = report(
            StepOutcome::Completed(Verification::Verified),
            Role::Edit,
            "Name",
            Operation::SetValue(secret.into()),
            false,
        );
        let mut typed = Typed::default();
        typed.note(step.operation.as_ref());
        let line = Entry::step_after(&format!("type {secret} into Name"), &step, &typed).line();
        assert!(!line.contains(secret), "{line}");
        assert!(line.contains(HIDDEN_TEXT), "{line}");
    }

    #[test]
    fn a_typed_password_never_reaches_the_log_file() {
        let (log, path) = temp_log("secret");
        let secret = "Hunter2-Correct-Horse";
        let typed = report(
            StepOutcome::Completed(Verification::Verified),
            Role::Edit,
            "Password",
            Operation::SetValue(secret.into()),
            false,
        );
        log.append(&Entry::step(
            &format!("type {secret} into the password box"),
            &typed,
        ))
        .unwrap();
        let shouted = report(
            StepOutcome::ActionFailed(howlpc::actions::contract::ActionError::Unavailable),
            Role::Edit,
            "PIN",
            Operation::Append(secret.to_lowercase()),
            false,
        );
        log.append(&Entry::step(
            &format!("ADD {} TO PIN", secret.to_uppercase()),
            &shouted,
        ))
        .unwrap();
        // The resolver changed the text, so it cannot be found in the instruction.
        let normalized = report(
            StepOutcome::Completed(Verification::Verified),
            Role::Edit,
            "Password",
            Operation::SetValue("hunter 2".into()),
            false,
        );
        log.append(&Entry::step("type hunter two in password", &normalized))
            .unwrap();
        // Nothing resolved, so the typed text cannot be told apart from the rest.
        let mut unmatched = report(
            StepOutcome::Unmatched,
            Role::Other,
            "",
            Operation::Invoke,
            false,
        );
        unmatched.target = None;
        unmatched.operation = None;
        log.append(&Entry::step(
            &format!("enter {secret} in the vault"),
            &unmatched,
        ))
        .unwrap();
        let detail = ConfirmationDetail {
            earlier: Default::default(),
            impact: Impact::Send,
            target: "Message".into(),
            role: Role::Edit,
            operation: Operation::SetValue(secret.into()),
            clause: format!("write {secret} in message"),
            remaining: String::new(),
            clarification: None,
            gesture: None,
            typed: Typed::default(),
        };
        log.append(&Entry::answer(&detail, Answer::TimedOut, 30))
            .unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let lower = text.to_lowercase();
        for leak in [secret.to_lowercase(), "hunter".into(), "horse".into()] {
            assert!(!lower.contains(&leak), "{leak} leaked into:\n{text}");
        }
        assert!(text.contains("type [typed text hidden] into the password box"));
        assert!(text.contains("action: type 21 characters (text not logged)"));
        assert!(text.contains(HIDDEN_INSTRUCTION));
        assert!(text.contains(NOT_UNDERSTOOD));
        assert!(text.contains("no answer in 30 s, counted as no"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    /// A value typed through a window message (`WM_SETTEXT`) is typed text like any
    /// other: the log remembers and hides it, and never holds it.
    #[test]
    fn a_window_message_typed_value_never_reaches_the_log() {
        let (log, path) = temp_log("window-message");
        let secret = "SECRET-7731";
        let typed = report(
            StepOutcome::Completed(Verification::Verified),
            Role::Edit,
            "Notes",
            Operation::SetValue(secret.into()),
            false,
        );
        log.append(&Entry::step(&format!("type {secret} into Notes"), &typed))
            .unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains(secret), "{secret} leaked into:\n{text}");
        assert!(text.contains("action: type 11 characters (text not logged)"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    /// Some edit and combo boxes report what they hold as their name, so the typed text
    /// or the field's content would come back through the control column.
    #[test]
    fn a_field_that_echoes_its_content_as_its_name_never_puts_it_in_the_log() {
        use howlpc::actions::gesture::{Click, Gesture};
        let (log, path) = temp_log("echo");
        let echoed = "meet me at 5, code 4417";
        let clause = format!("type {echoed} into {echoed}");
        let typed = report(
            StepOutcome::Completed(Verification::Verified),
            Role::Edit,
            echoed,
            Operation::SetValue(echoed.into()),
            false,
        );
        let entry = Entry::step(&clause, &typed);
        assert_eq!(entry.control, "edit box");
        log.append(&entry).unwrap();
        // A right click on the field, logged as a step and as an answer.
        let mut clicked = report(
            StepOutcome::Completed(Verification::Verified),
            Role::Edit,
            echoed,
            Operation::Invoke,
            false,
        );
        let target = clicked.target.clone().unwrap();
        let gesture = Gesture::Click {
            target: target.reference,
            click: Click::Right,
        };
        clicked.before.elements.push(target);
        clicked.gesture = Some(gesture.clone());
        log.append(&Entry::step("right-click the note", &clicked))
            .unwrap();
        let detail = ConfirmationDetail {
            earlier: Default::default(),
            impact: Impact::Send,
            target: echoed.into(),
            role: Role::Edit,
            operation: Operation::SetValue(echoed.into()),
            clause,
            remaining: String::new(),
            clarification: None,
            gesture: None,
            typed: Typed::default(),
        };
        let asked = ConfirmationDetail {
            impact: Impact::Delete,
            operation: Operation::Invoke,
            clause: "right-click the note".into(),
            gesture: Some(crate::shell::GestureApproval {
                words: gesture.words(&clicked.before),
                gesture,
                touched: vec![(echoed.into(), Role::Edit)],
                identities: vec![None],
                approved: Vec::new(),
            }),
            ..detail.clone()
        };
        for answer in [Answer::Approved, Answer::Declined, Answer::TimedOut] {
            for detail in [&detail, &asked] {
                log.append(&Entry::answer(detail, answer, 30)).unwrap();
            }
        }

        let text = fs::read_to_string(&path).unwrap();
        for leak in ["meet", "4417", "code"] {
            assert!(!text.contains(leak), "{leak} leaked into:\n{text}");
        }
        assert!(text.contains(
            "instruction: type [typed text hidden] into [typed text hidden] | control: edit box"
        ));
        assert!(text.contains("control: edit box | action: right-click"));
        assert!(text.contains("control: edit box (asked about edit box)"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    /// A read-only combo box, slider or spinner is an `Other` control whose name can be
    /// its value, so its name is written only when the instruction already says it.
    #[test]
    fn a_value_control_s_name_is_logged_only_when_the_instruction_says_it() {
        use howlpc::actions::gesture::{Gesture, MenuSource};
        let value = "Confidential: Q3 layoffs";
        let mut opened = report(
            StepOutcome::Completed(Verification::Verified),
            Role::Other,
            value,
            Operation::Invoke,
            false,
        );
        let combo = opened.target.clone().unwrap();
        let gesture = Gesture::OpenMenu(MenuSource::Opener(combo.reference));
        opened.before.elements.push(combo);
        opened.gesture = Some(gesture.clone());
        let plain = report(
            StepOutcome::Completed(Verification::Verified),
            Role::Other,
            value,
            Operation::Select,
            false,
        );
        let detail = ConfirmationDetail {
            earlier: Default::default(),
            impact: Impact::Send,
            target: value.into(),
            role: Role::Other,
            operation: Operation::Select,
            clause: "select the label list".into(),
            remaining: String::new(),
            clarification: None,
            gesture: None,
            typed: Typed::default(),
        };
        let asked = ConfirmationDetail {
            clause: "open the label list".into(),
            gesture: Some(crate::shell::GestureApproval {
                words: gesture.words(&opened.before),
                gesture: gesture.clone(),
                touched: vec![(value.into(), Role::Other)],
                identities: vec![None],
                approved: Vec::new(),
            }),
            ..detail.clone()
        };
        let mut entries = vec![
            Entry::step("open the label list", &opened),
            Entry::step("select the label list", &plain),
        ];
        for answer in [Answer::Approved, Answer::Declined, Answer::TimedOut] {
            entries.push(Entry::answer(&detail, answer, 30));
            entries.push(Entry::answer(&asked, answer, 30));
        }
        for entry in &entries {
            let line = entry.line();
            assert!(!line.contains("layoffs"), "{line}");
            assert!(entry.control.starts_with("control"), "{line}");
        }
        assert_eq!(entries[3].control, "control (asked about control)");

        // A list item or menu the user named keeps its label.
        let named = report(
            StepOutcome::Completed(Verification::Verified),
            Role::Other,
            "Archive",
            Operation::Select,
            false,
        );
        assert_eq!(Entry::step("select Archive", &named).control, "Archive");
    }

    /// The log line cuts a long instruction, so a name the cut part held is not in the
    /// file's instruction column and is left out of the control column too.
    #[test]
    fn a_value_control_named_only_past_the_cut_of_a_long_instruction_is_not_logged() {
        let clause = format!("click{}Account 4417", " ".repeat(FIELD_LIMIT));
        let clicked = report(
            StepOutcome::Completed(Verification::Verified),
            Role::Other,
            "Account 4417",
            Operation::Invoke,
            false,
        );
        let detail = ConfirmationDetail {
            earlier: Default::default(),
            impact: Impact::Pay,
            target: "Account 4417".into(),
            role: Role::Other,
            operation: Operation::Invoke,
            clause: clause.clone(),
            remaining: String::new(),
            clarification: None,
            gesture: None,
            typed: Typed::default(),
        };
        let mut lines = vec![Entry::step(&clause, &clicked).line()];
        for answer in [Answer::Approved, Answer::Declined, Answer::TimedOut] {
            lines.push(Entry::answer(&detail, answer, 30).line());
        }
        for line in &lines {
            assert!(!line.contains("4417"), "{line}");
            assert!(line.contains("| control: control |"), "{line}");
        }
    }

    /// A value control's name is kept only when the user's words hold it as a whole
    /// word or phrase: "order 120" does not say a control named "12".
    #[test]
    fn a_value_control_is_named_only_when_the_words_hold_its_whole_name() {
        for (clause, name, control) in [
            ("click order 120", "12", "control"),
            ("click order 12", "12", "12"),
            ("click order 12.", "12", "12"),
            ("click order 12,000", "12", "control"),
            ("click order 12-3", "12", "control"),
            ("click order 12", "1\u{FFFD}", "control"),
            ("open the font size list", "Font size", "Font size"),
            ("open the fontsize list", "Font size", "control"),
            ("open the font sizes list", "Font size", "control"),
        ] {
            let clicked = report(
                StepOutcome::Completed(Verification::Verified),
                Role::Other,
                name,
                Operation::Invoke,
                false,
            );
            assert_eq!(
                Entry::step(clause, &clicked).control,
                control,
                "{name} in {clause}"
            );
        }
    }

    /// The cut that shortens a long instruction never makes a longer number look like a
    /// control's whole name.
    #[test]
    fn a_name_is_judged_whole_on_the_full_wording_not_the_cut() {
        let head = format!("{} click order 12", "a".repeat(FIELD_LIMIT - 1 - 15));
        let clause = format!("{head}0 now");
        let clicked = report(
            StepOutcome::Completed(Verification::Verified),
            Role::Other,
            "12",
            Operation::Invoke,
            false,
        );
        assert_eq!(Entry::step(&clause, &clicked).control, "control");
    }

    /// Text from an app hides a typed value of three or more characters wherever it
    /// stands, and a shorter one only as a whole word.
    #[test]
    fn typed_text_is_hidden_in_app_text_by_its_length() {
        let mut typed = Typed::default();
        typed.note(Some(&Operation::SetValue("4417".into())));
        for (text, hidden) in [
            ("Code4417", "Code[typed text hidden]"),
            ("Code:4417", "Code:[typed text hidden]"),
            ("4417.txt - Notepad", "[typed text hidden].txt - Notepad"),
            ("Delete 4417-A", "Delete [typed text hidden]-A"),
        ] {
            assert_eq!(typed.hide(text), hidden, "{text}");
        }
        let mut short = Typed::default();
        short.note(Some(&Operation::SetValue("e".into())));
        short.note(Some(&Operation::SetValue("ab".into())));
        for (text, hidden) in [
            ("Save", "Save"),
            ("e mail", "[typed text hidden] mail"),
            ("ab.cd", "[typed text hidden].cd"),
            ("Tab", "Tab"),
        ] {
            assert_eq!(short.hide(text), hidden, "{text}");
        }
    }

    /// After a step that may have moved the focus, the keys around it are remembered
    /// both joined and apart, across every such step.
    #[test]
    fn keys_around_a_step_that_may_have_moved_the_focus_are_remembered_joined_and_apart() {
        let unsure = StepOutcome::ActionFailed(ActionError::Interrupted);
        let mut typed = Typed::default();
        typed.note_key("4");
        typed.note_outcome(&unsure, Some(&Operation::Invoke));
        typed.note_key("1");
        typed.note_outcome(&unsure, None);
        typed.note_key("7");
        for text in [
            "Submit 4",
            "Submit 41",
            "Submit 417",
            "Submit 17",
            "Submit 7",
        ] {
            assert_eq!(typed.hide(text), "Submit [typed text hidden]", "{text}");
        }
        typed.note_outcome(&StepOutcome::Completed(Verification::Verified), None);
        typed.note_key("8");
        assert_eq!(typed.hide("Submit 78"), "Submit 78");
    }

    /// A shifted key's character depends on the layout, so it matches any character.
    #[test]
    fn a_shifted_key_in_a_typed_run_matches_whatever_it_typed() {
        let mut typed = Typed::default();
        for keys in ["4", "4", "Shift+1", "7"] {
            typed.note_key(keys);
        }
        assert_eq!(typed.hide("Submit 44!7"), "Submit [typed text hidden]");

        let mut altgr = Typed::default();
        for keys in ["4", "4", "Ctrl+Alt+Q", "7"] {
            altgr.note_key(keys);
        }
        assert_eq!(altgr.hide("Submit 44@7"), "Submit [typed text hidden]");

        let mut unknown = Typed::default();
        for keys in ["Shift+1", "Enter", "Shift+1", "Shift+Minus", "Shift+1"] {
            unknown.note_key(keys);
        }
        assert_eq!(unknown.hide("Save draft"), "Save draft");
    }

    /// A run that starts with a shifted key's unknown character is matched too: a
    /// pattern whose first character is unknown is tried at every position.
    #[test]
    fn a_typed_run_starting_with_a_shifted_key_matches_whatever_it_typed() {
        let mut typed = Typed::default();
        typed.note_key("Shift+1");
        typed.note_key("7");
        assert_eq!(typed.hide("Submit !7"), "Submit [typed text hidden]");
    }

    /// A typed U+FFFD is a character like any other, never a key of unknown character.
    #[test]
    fn a_typed_replacement_character_is_hidden_as_itself() {
        let typed_text = Operation::SetValue("\u{FFFD}".into());
        let mut typed = Typed::default();
        typed.note(Some(&typed_text));
        assert_eq!(typed.hide("Submit \u{FFFD}"), "Submit [typed text hidden]");
        assert_eq!(typed.hide("Submit 7"), "Submit 7");
        assert_eq!(
            instruction_text("type \u{FFFD} into Search box", Some(&typed_text)),
            "type [typed text hidden] into Search box"
        );
    }

    /// A replayed open names its app or path without the text the replay typed before.
    #[test]
    fn a_replayed_open_logs_its_path_without_the_typed_text() {
        let mut typed = Typed::default();
        typed.note(Some(&Operation::SetValue("4417".into())));
        let open = DesktopOperation::Open(howlpc::skills::task::AppRef::Path(
            "C:\\Clients\\4417\\viewer.exe".into(),
        ));
        let entry = Entry::replay(
            "t",
            &ReplayEvent::Desktop {
                step: 1,
                operation: &open,
                approved: true,
                verification: Some(Verification::Verified),
                sent: true,
            },
            &mut typed,
        );
        assert_eq!(
            entry.action,
            "open C:\\Clients\\[typed text hidden]\\viewer.exe"
        );
    }

    /// The typed record after a replay pressed each of `keys`: its verification, `None`
    /// when it could not act, and whether any of it may have been sent.
    fn replayed_keys(keys: &[(&str, Option<Verification>, bool)]) -> Typed {
        let window = howlpc::skills::task::WindowView {
            title: "Form".into(),
            class: String::new(),
            process: "notepad.exe".into(),
        };
        let mut typed = Typed::default();
        for (key, verification, sent) in keys {
            let press = DesktopOperation::Press {
                window: window.clone(),
                chord: (*key).into(),
            };
            Entry::replay(
                "t",
                &ReplayEvent::Desktop {
                    step: 0,
                    operation: &press,
                    approved: false,
                    verification: *verification,
                    sent: *sent,
                },
                &mut typed,
            );
        }
        typed
    }

    /// A replayed key press refused before it was sent never joins a run of keys.
    #[test]
    fn a_replayed_key_that_could_not_be_pressed_is_not_remembered_as_typed() {
        let done = Some(Verification::Verified);
        let typed = replayed_keys(&[
            ("4", done, true),
            ("8", None, false),
            ("1", done, true),
            ("7", done, true),
        ]);
        assert_eq!(typed.hide("Submit 417"), "Submit [typed text hidden]");
    }

    /// A replayed key press that failed after Windows took some of it may have typed,
    /// so it still joins the run of keys.
    #[test]
    fn a_replayed_key_that_failed_after_it_was_sent_is_remembered_as_typed() {
        let done = Some(Verification::Verified);
        let typed = replayed_keys(&[("4", done, true), ("1", done, true), ("8", None, true)]);
        assert_eq!(typed.hide("Submit 418"), "Submit [typed text hidden]");
    }

    /// A replay step skipped in preview typed nothing, so it never splits a run of keys.
    #[test]
    fn a_replay_step_skipped_in_preview_is_not_remembered_as_typed() {
        let window = howlpc::skills::task::WindowView {
            title: "Form".into(),
            class: String::new(),
            process: "notepad.exe".into(),
        };
        let mut typed = Typed::default();
        let press = |key: &str, typed: &mut Typed| {
            let press = DesktopOperation::Press {
                window: window.clone(),
                chord: key.into(),
            };
            Entry::replay(
                "t",
                &ReplayEvent::Desktop {
                    step: 0,
                    operation: &press,
                    approved: false,
                    verification: Some(Verification::Verified),
                    sent: true,
                },
                typed,
            );
        };
        press("4", &mut typed);
        let skipped = report(
            StepOutcome::Skipped,
            Role::Edit,
            "Code",
            Operation::SetValue("8".into()),
            false,
        );
        Entry::replay(
            "t",
            &ReplayEvent::Acted {
                step: 1,
                report: &skipped,
            },
            &mut typed,
        );
        press("1", &mut typed);
        press("7", &mut typed);
        assert_eq!(typed.hide("Submit 417"), "Submit [typed text hidden]");
    }

    #[test]
    fn labels_stay_readable_and_lose_only_the_typed_value() {
        let click = Some(&Operation::Invoke);
        let said = "choose Save as from the File menu";
        assert_eq!(
            control_text("Save", Role::Button, click, &Typed::default(), said),
            "Save"
        );
        assert_eq!(
            control_text("Bold", Role::Checkbox, click, &Typed::default(), said),
            "Bold"
        );
        assert_eq!(
            control_text("File", Role::Other, click, &Typed::default(), said),
            "File"
        );
        assert_eq!(
            control_text("Subject", Role::Edit, click, &Typed::default(), said),
            "edit box"
        );
        assert_eq!(
            control_text("Page", Role::Document, click, &Typed::default(), said),
            "document"
        );
        let typed = Operation::SetValue("4417".into());
        assert_eq!(
            control_text(
                "Code 4417",
                Role::Button,
                Some(&typed),
                &Typed::default(),
                said
            ),
            "Code [typed text hidden]"
        );
        let detail = ConfirmationDetail {
            earlier: Default::default(),
            impact: Impact::Delete,
            target: "Delete draft".into(),
            role: Role::Button,
            operation: Operation::Invoke,
            clause: "click delete draft".into(),
            remaining: String::new(),
            clarification: None,
            gesture: None,
            typed: Typed::default(),
        };
        assert_eq!(
            Entry::answer(&detail, Answer::Declined, 30).control,
            "Delete draft"
        );
    }

    #[test]
    fn a_live_question_closed_by_stop_is_logged_as_stopped() {
        let detail = ConfirmationDetail {
            earlier: Default::default(),
            impact: Impact::Delete,
            target: "Delete draft".into(),
            role: Role::Button,
            operation: Operation::Invoke,
            clause: "click delete draft".into(),
            remaining: String::new(),
            clarification: None,
            gesture: None,
            typed: Typed::default(),
        };
        let entry = Entry::answer(&detail, Answer::Stopped, 30);
        assert_eq!(entry.approval, STOPPED_ANSWER);
        assert_eq!(entry.result, "canceled, nothing was run");
        let line = entry.line();
        for wrong in ["approved", "declined", "no answer in", "will run"] {
            assert!(!line.contains(wrong), "{line}");
        }
    }

    #[test]
    fn a_planner_question_closed_by_stop_is_logged_as_stopped() {
        let entry = Entry::stopped_step_question();
        assert_eq!(entry.approval, STOPPED_ANSWER);
        assert_eq!(entry.result, "canceled, nothing was run");
        assert_eq!(entry.action, "step question");
        let line = entry.line();
        for wrong in ["approved", "declined", "no answer in", "will run"] {
            assert!(!line.contains(wrong), "{line}");
        }
    }

    #[test]
    fn each_entry_is_one_line_with_time_instruction_control_action_result_and_approval() {
        let approved = report(
            StepOutcome::Completed(Verification::Verified),
            Role::Button,
            "Delete draft",
            Operation::Invoke,
            true,
        );
        let mut entry = Entry::step("click Delete draft\nand | more", &approved);
        entry.at = UNIX_EPOCH + Duration::from_secs(1_797_397_923);
        assert_eq!(
            entry.line(),
            "2026-12-16T05:12:03Z | instruction: click Delete draft and   more | control: Delete draft \
             | action: click | result: done | approval: approved by you"
        );
        let asked = report(
            StepOutcome::NeedsConfirmation(Impact::Delete),
            Role::Button,
            "Delete draft",
            Operation::Invoke,
            false,
        );
        assert_eq!(
            Entry::step("click delete draft", &asked).approval,
            "asked first (Delete)"
        );
        assert_eq!(
            Entry::step(
                "click save",
                &report(
                    StepOutcome::Stopped,
                    Role::Button,
                    "Save",
                    Operation::Invoke,
                    false
                )
            )
            .result,
            "stopped before acting"
        );
    }

    /// Every way the grammar dictates text, and a sign-in, as an instruction that was not
    /// understood and as one that resolved to an action with no typing.
    #[test]
    fn no_dictation_form_puts_its_text_in_the_log() {
        let secret = "Tr0ub4dor";
        let forms = [
            format!("ty {secret}"),
            format!("type {secret}"),
            format!("search {secret}"),
            format!("search for {secret}"),
            format!("google {secret}"),
            format!("look up {secret}"),
            format!("typed {secret}"),
            format!("types {secret} in the box"),
            format!("key in {secret}"),
            format!("enter {secret}"),
            format!("write {secret}"),
            format!("input {secret}"),
            format!("paste {secret}"),
            format!("set name to {secret}"),
            format!("append {secret}"),
            format!("log in as bob with {secret}"),
            format!("sign in as bob with {secret}"),
        ];
        for form in &forms {
            for operation in [None, Some(Operation::Invoke), Some(Operation::Select)] {
                let logged = instruction_text(form, operation.as_ref());
                assert!(
                    !logged.to_lowercase().contains(&secret.to_lowercase()),
                    "{form:?} with {operation:?} logged {logged:?}"
                );
            }
        }
        assert_eq!(instruction_text(&forms[0], None), NOT_UNDERSTOOD);
    }

    #[test]
    fn an_instruction_with_no_typing_is_kept_as_is() {
        assert_eq!(
            instruction_text("click Save", Some(&Operation::Invoke)),
            "click Save"
        );
        assert_eq!(
            instruction_text("click Search", Some(&Operation::Invoke)),
            "click Search"
        );
        assert_eq!(instruction_text("open the file menu", None), NOT_UNDERSTOOD);
        assert_eq!(
            instruction_text(
                "type Grüße into note",
                Some(&Operation::SetValue("GRÜSSE".into()))
            ),
            HIDDEN_INSTRUCTION
        );
        assert_eq!(
            instruction_text(
                "type Ärger into note",
                Some(&Operation::SetValue("ärger".into()))
            ),
            "type [typed text hidden] into note"
        );
    }

    #[test]
    fn the_log_can_be_cleared_and_stays_bounded() {
        let (log, path) = temp_log("clear");
        log.record(Entry::note("stopped by you"));
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("stopped by you")
        );
        log.clear().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{HEADER}\n"));

        let long = "x".repeat(FIELD_LIMIT);
        for index in 0..4_000 {
            log.record(Entry::note(&format!("{index} {long}")));
        }
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.len() as u64 <= MAX_BYTES);
        log.clear().unwrap();
        // Three-byte characters, so the midpoint of the file falls inside one.
        let wide = "नमस्ते ".repeat(FIELD_LIMIT / 7);
        for index in 0..4_000 {
            log.record(Entry::note(&format!("{index} {wide}")));
        }
        let wide_text = fs::read_to_string(&path).unwrap();
        assert!(wide_text.len() as u64 <= MAX_BYTES);
        assert!(wide_text.starts_with(HEADER));
        assert!(
            wide_text
                .lines()
                .skip(1)
                .all(|line| line.contains("| result: "))
        );
        assert!(wide_text.contains("| result: 3999 नमस्ते"));
        assert!(text.starts_with(HEADER));
        assert!(text.contains("3999 "));
        assert!(!text.contains("| result: 0 x"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_result_is_kept_whole_while_other_fields_stay_bounded() {
        let reason = format!("planner stopped: {} 2 steps done.", "x".repeat(FIELD_LIMIT));
        let mut entry = Entry::note(&reason);
        entry.control = "y".repeat(FIELD_LIMIT + 10);
        let line = entry.line();
        assert!(line.contains(&format!("| result: {reason} |")), "{line}");
        assert!(line.contains(&format!("| control: {}… |", "y".repeat(FIELD_LIMIT - 1))));
    }

    #[test]
    fn a_log_moved_from_zipline_opens_with_the_howl_header_and_its_entries() {
        let (log, path) = temp_log("zipline");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let entries = "\n2026-12-01 10:00 | instruction: save | result: done\n";
        fs::write(&path, format!("{ZIPLINE_HEADER}{entries}")).unwrap();
        assert_eq!(log.ensure().unwrap(), path);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{HEADER}{entries}")
        );
        log.ensure().unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{HEADER}{entries}")
        );
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_header_that_cannot_be_replaced_leaves_the_zipline_log_whole() {
        use std::os::unix::fs::PermissionsExt;
        let (log, path) = temp_log("zipline-locked");
        let dir = path.parent().unwrap().to_path_buf();
        fs::create_dir_all(&dir).unwrap();
        let entries: String = (0..100)
            .map(|index| format!("\n2026-12-01 10:00 | instruction: step {index} | result: done"))
            .collect();
        let original = format!("{ZIPLINE_HEADER}{entries}\n");
        fs::write(&path, &original).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let blocked = fs::write(dir.join("probe"), "").is_err();

        let opened = log.ensure().map(Path::to_path_buf);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(opened.unwrap(), path);
        if blocked {
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_settings_folder_is_reported_not_panicked() {
        let log = ActivityLog::new(None);
        assert!(log.append(&Entry::note("x")).is_err());
        assert!(log.clear().is_err());
        log.record(Entry::note("ignored"));
    }

    /// Saved-task replays through the real replay engine, on a fake desktop whose one
    /// program opens a window with a text box and two buttons.
    mod replay {
        use super::{super::*, temp_log};
        use crate::skills_confirm::SavedStepQuestion;
        use howlpc::{
            actions::{
                contract::{Action, ActionError, Receipt, Route},
                desktop::{
                    DesktopAction, DesktopError, DesktopExecutor, DesktopReport, FixtureDesktop,
                    WindowInfo,
                },
            },
            core::contract::{Planned, Proceed, Scope},
            safety::{FixedPolicy, contract::Impact},
            skills::{
                contract::Anchor,
                replay::Confirmation,
                session::{ReplayDesktop, ReplayUi, preview, replay},
                task::{AppRef, Task, TaskOperation, TaskStep, Template, WindowMatch},
            },
            uia::contract::{
                Bounds, ChangeKind, Element, ElementRef, Role, Snapshot, TreeQuality, UiEvent,
                UiEvents, UiReader,
            },
        };
        use std::{cell::Cell, collections::VecDeque, sync::mpsc, time::Duration};

        const TASK: &str = "weekly note";
        const SECRET: &str = "meet me at 5, code 4417";
        const CONTROLS: [(Role, &str); 5] = [
            (Role::Edit, "Text editor"),
            (Role::Button, "Save"),
            (Role::Button, "Delete draft"),
            (Role::Button, ECHO),
            (Role::Button, MAILTO),
        ];
        /// A risky button whose label holds a mail draft.
        const MAILTO: &str = "Send mailto:demo@example.invalid?body=SyntheticDraftBody";
        /// A risky button whose label repeats the text the replay types.
        const ECHO: &str = "Delete meet me at 5, code 4417";

        /// The opened window's controls; every action shows its effect at once.
        #[derive(Default)]
        struct Window(VecDeque<UiEvent>);

        impl UiReader for Window {
            fn snapshot(&mut self) -> Snapshot {
                Snapshot {
                    version: 1,
                    quality: TreeQuality::Usable,
                    elements: CONTROLS
                        .iter()
                        .chain([(Role::Button, "Delete PrivateRoster")].iter())
                        .zip(1..)
                        .map(|((role, name), id)| Element {
                            reference: ElementRef { snapshot: 1, id },
                            role: *role,
                            name: (*name).into(),
                        })
                        .collect(),
                }
            }

            fn value(&mut self, _element: ElementRef) -> Option<String> {
                Some(String::new())
            }
        }

        impl UiEvents for Window {
            fn discard_pending(&mut self) {
                self.0.clear();
            }

            fn next_event(&mut self, _timeout: Duration) -> Option<UiEvent> {
                self.0.pop_front()
            }
        }

        impl Scope for Window {
            fn execute(&mut self, action: &Action, _route: Route) -> Result<Receipt, ActionError> {
                let kind = match action.operation {
                    Operation::SetValue(_) => ChangeKind::ValueChanged,
                    _ => ChangeKind::Invoked,
                };
                let expected = UiEvent {
                    source: action.target,
                    kind,
                };
                self.0.push_back(expected);
                Ok(Receipt { expected })
            }
        }

        struct Desk(FixtureDesktop);

        impl ReplayDesktop for Desk {
            fn windows(&mut self) -> Vec<WindowInfo> {
                self.0.windows.clone()
            }

            fn execute(&mut self, action: &DesktopAction) -> Result<DesktopReport, DesktopError> {
                self.0.execute(action)
            }

            fn attach(&mut self, _window: &WindowInfo) -> Option<Box<dyn Scope>> {
                Some(Box::new(Window::default()))
            }
        }

        /// The person and the tray's window thread: answers each question with `answer`
        /// and logs it as the tray does, and presses the stop key while the control named
        /// `stop_at` is outlined or asked about.
        struct Person<'a> {
            log: &'a ActivityLog,
            answer: Answer,
            stop_at: Option<&'a str>,
            stopped: Cell<bool>,
            typed: Typed,
            /// The person picks Skip when this control is shown in preview.
            skip_at: Option<&'a str>,
        }

        impl ReplayUi for Person<'_> {
            fn stopped(&self) -> bool {
                self.stopped.get()
            }

            fn progress(&mut self, _text: &str) {}

            fn outline(&mut self, planned: &Planned<'_>) -> Proceed {
                if self.stop_at == Some(planned.target.name.as_str()) {
                    self.stopped.set(true);
                }
                if self.skip_at == Some(planned.target.name.as_str()) {
                    return Proceed::Skip;
                }
                (!self.stopped.get()).into()
            }

            fn announce_action(&mut self, _text: &str) -> Proceed {
                Proceed::Act
            }

            fn show_step(&mut self, _text: &str, _bounds: Option<Bounds>) -> bool {
                true
            }

            fn ask(&mut self, request: &Confirmation) -> bool {
                if self
                    .stop_at
                    .is_some_and(|name| request.description.to_string().contains(name))
                {
                    self.stopped.set(true);
                }
                let question = SavedStepQuestion {
                    task: TASK.into(),
                    request: request.clone(),
                    typed: self.typed.clone(),
                    reply: mpsc::channel().0,
                };
                self.log.record(question.entry(self.answer, 30));
                self.answer == Answer::Approved
            }

            fn record(&mut self, event: ReplayEvent<'_>) {
                self.log
                    .record(Entry::replay(TASK, &event, &mut self.typed));
            }

            fn in_window(&mut self, caption: &str) {
                self.typed.see_window(caption);
            }
        }

        fn control(role: Role, name: &str, operation: TaskOperation) -> TaskStep {
            TaskStep::Control {
                anchor: Anchor {
                    role,
                    name: name.into(),
                },
                operation,
                impact: Impact::Routine,
            }
        }

        fn open(app: &str) -> TaskStep {
            TaskStep::Open {
                app: AppRef::Name(app.into()),
                window: WindowMatch::process(app),
                impact: Impact::Routine,
            }
        }

        /// Open Notepad, type the secret into its text box, then press `button`.
        fn task(button: &str) -> Task {
            Task {
                name: TASK.into(),
                home: None,
                steps: vec![
                    open("notepad"),
                    control(
                        Role::Edit,
                        "Text editor",
                        TaskOperation::Set(Template::literal(SECRET)),
                    ),
                    control(Role::Button, button, TaskOperation::Invoke),
                ],
            }
        }

        /// Replay `task` and return the log's entries, one per line.
        fn replay_logged(
            name: &str,
            task: &Task,
            answer: Answer,
            stop_at: Option<&'static str>,
        ) -> Vec<String> {
            logged(name, |desk, person| {
                person.answer = answer;
                person.stop_at = stop_at;
                replay(task, desk, person, &FixedPolicy, Duration::from_millis(50));
            })
        }

        #[test]
        fn a_replay_never_logs_a_saved_control_named_like_the_window_in_front() {
            let caption = "Delete PrivateRoster";
            let lines = logged("replay-caption", |desk, person| {
                desk.0.programs[0].1 = caption.into();
                person.answer = Answer::Approved;
                replay(
                    &task(caption),
                    desk,
                    person,
                    &FixedPolicy,
                    Duration::from_millis(50),
                );
                assert_eq!(desk.windows()[0].title, caption);
            });
            assert!(
                lines.iter().any(|line| line.contains("approved by you")),
                "{lines:#?}"
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("action: click | result: done")),
                "{lines:#?}"
            );
            assert!(
                !lines.iter().any(|line| line.contains("PrivateRoster")),
                "{lines:#?}"
            );
        }

        #[test]
        fn a_replay_question_hides_a_typed_value_that_holds_a_mail_draft_whole() {
            let text = "PrivateCode9841 mailto:demo@example.invalid?body=SyntheticDraftBody";
            let mut saved = task("Save");
            saved.steps[1] = TaskStep::Control {
                anchor: Anchor {
                    role: Role::Edit,
                    name: "Text editor".into(),
                },
                operation: TaskOperation::Set(Template::literal(text)),
                impact: Impact::Unknown,
            };
            saved.steps.truncate(2);
            let lines = replay_logged("replay-typed-draft", &saved, Answer::Declined, None);
            assert!(
                lines.iter().any(|line| line.contains("declined by you")),
                "{lines:#?}"
            );
            for value in [
                "PrivateCode9841",
                "demo@example.invalid",
                "SyntheticDraftBody",
            ] {
                assert!(!lines.iter().any(|line| line.contains(value)), "{lines:#?}");
            }
        }

        #[test]
        fn a_replayed_mail_address_never_uncovers_the_draft_of_a_link_that_repeats_it() {
            let mut saved = task(MAILTO);
            saved.steps[1] = control(
                Role::Edit,
                "Text editor",
                TaskOperation::Set(Template::literal("mailto:demo@example.invalid")),
            );
            let lines = replay_logged("replay-address", &saved, Answer::Approved, None);
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("action: click") && line.contains("result: done")),
                "{lines:#?}"
            );
            assert!(
                !lines.iter().any(|line| line.contains("SyntheticDraftBody")),
                "{lines:#?}"
            );
        }

        #[test]
        fn a_replay_never_logs_mailto_data_from_a_saved_control() {
            for answer in [Answer::Approved, Answer::Declined] {
                let lines = replay_logged("replay-mailto", &task(MAILTO), answer, None);
                assert!(
                    lines.iter().any(|line| line.contains("by you")),
                    "{lines:#?}"
                );
                for value in ["demo@example.invalid", "SyntheticDraftBody"] {
                    assert!(!lines.iter().any(|line| line.contains(value)), "{lines:#?}");
                }
            }
        }

        #[test]
        fn a_replay_never_logs_mailto_data_from_the_saved_tasks_name() {
            let name = "Weekly draft mailto:demo@example.invalid?body=SyntheticDraftBody";
            let lines = [
                Entry::replay(name, &ReplayEvent::Started, &mut Typed::default()).line(),
                Entry::replay(
                    name,
                    &ReplayEvent::Skipped { step: 0 },
                    &mut Typed::default(),
                )
                .line(),
            ];
            assert!(lines[0].contains("result: started"), "{lines:#?}");
            assert!(lines[1].contains("step 1"), "{lines:#?}");
            for value in ["demo@example.invalid", "SyntheticDraftBody"] {
                assert!(!lines.iter().any(|line| line.contains(value)), "{lines:#?}");
            }
        }

        /// Run `run` on Notepad's desk with a person who declines, and return the log's
        /// entries, one per line, checking that no typed text reached them.
        fn logged(name: &str, run: impl FnOnce(&mut Desk, &mut Person<'_>)) -> Vec<String> {
            let (log, path) = temp_log(name);
            let mut desk = Desk(FixtureDesktop::new([(
                "notepad.exe".to_owned(),
                "Untitled - Notepad".to_owned(),
            )]));
            let mut person = Person {
                log: &log,
                answer: Answer::Declined,
                stop_at: None,
                stopped: Cell::new(false),
                typed: Typed::default(),
                skip_at: None,
            };
            run(&mut desk, &mut person);
            let text = fs::read_to_string(&path).unwrap();
            let _ = fs::remove_dir_all(path.parent().unwrap());
            for leak in [SECRET, "4417", "meet me"] {
                assert!(!text.contains(leak), "{leak} leaked into:\n{text}");
            }
            text.lines().skip(1).map(str::to_owned).collect()
        }

        /// Each line from its instruction on, without the time.
        fn columns(lines: &[String]) -> Vec<&str> {
            lines
                .iter()
                .map(|line| line.split_once(" | ").unwrap().1)
                .collect()
        }

        #[test]
        fn a_replay_logs_its_start_every_step_and_its_end_without_the_typed_text() {
            let lines = replay_logged("replay-done", &task("Save"), Answer::Declined, None);
            assert_eq!(
                columns(&lines),
                [
                    "instruction: replay \"weekly note\" | control: - | action: - | result: started | approval: -",
                    "instruction: replay \"weekly note\", step 1 | control: - | action: open notepad | result: done | approval: not needed",
                    "instruction: replay \"weekly note\", step 2 | control: edit box | action: type 23 characters (text not logged) | result: done | approval: not needed",
                    "instruction: replay \"weekly note\", step 3 | control: Save | action: click | result: done | approval: not needed",
                    "instruction: replay \"weekly note\" | control: - | action: - | result: completed | approval: -",
                ]
            );
        }

        #[test]
        fn a_later_button_that_repeats_the_typed_text_is_logged_without_it() {
            let lines = replay_logged("replay-echo", &task(ECHO), Answer::Approved, None);
            assert!(
                lines[3].contains("step 3: press button \"Delete [typed text hidden]\""),
                "{lines:#?}"
            );
            assert!(
                lines[4].contains("step 3 | control: Delete [typed text hidden] | action: click"),
                "{lines:#?}"
            );
        }

        /// Text a replay types key by key is remembered like typed text.
        #[test]
        fn a_replay_hides_text_it_pressed_key_by_key_in_a_later_label() {
            let mut typed = Typed::default();
            let window = howlpc::skills::task::WindowView {
                title: "Form".into(),
                class: String::new(),
                process: "notepad.exe".into(),
            };
            for (step, key) in ["4", "1", "7"].into_iter().enumerate() {
                let press = DesktopOperation::Press {
                    window: window.clone(),
                    chord: key.into(),
                };
                Entry::replay(
                    TASK,
                    &ReplayEvent::Desktop {
                        step,
                        operation: &press,
                        approved: false,
                        verification: Some(Verification::Verified),
                        sent: true,
                    },
                    &mut typed,
                );
            }
            let clicked = super::report(
                StepOutcome::Completed(Verification::Verified),
                Role::Button,
                "Submit 417",
                Operation::Invoke,
                false,
            );
            let entry = Entry::replay(
                TASK,
                &ReplayEvent::Acted {
                    step: 3,
                    report: &clicked,
                },
                &mut typed,
            );
            assert_eq!(entry.control, "Submit [typed text hidden]");
        }

        /// A replayed character key is logged as one, never by the character it types.
        #[test]
        fn a_replayed_character_key_is_logged_without_the_key() {
            let press = DesktopOperation::Press {
                window: howlpc::skills::task::WindowView {
                    title: "Form".into(),
                    class: String::new(),
                    process: "notepad.exe".into(),
                },
                chord: "7".into(),
            };
            let entry = Entry::replay(
                TASK,
                &ReplayEvent::Desktop {
                    step: 0,
                    operation: &press,
                    approved: false,
                    verification: Some(Verification::Verified),
                    sent: true,
                },
                &mut Typed::default(),
            );
            assert_eq!(entry.action, "press 1 character key (key not logged)");
        }

        #[test]
        fn a_preview_logs_each_step_as_shown_and_a_skip_as_skipped_without_the_typed_text() {
            let lines = logged("replay-preview", |desk, person| {
                preview(&task("Save"), desk, person);
            });
            assert_eq!(
                columns(&lines),
                [
                    "instruction: replay \"weekly note\", step 1 | control: - | action: - | result: shown in preview, nothing was run | approval: -",
                    "instruction: replay \"weekly note\", step 2 | control: - | action: - | result: shown in preview, not on screen now, nothing was run | approval: -",
                    "instruction: replay \"weekly note\", step 3 | control: - | action: - | result: shown in preview, not on screen now, nothing was run | approval: -",
                ]
            );
            let lines = logged("replay-skip", |desk, person| {
                person.skip_at = Some("Text editor");
                replay(
                    &task("Save"),
                    desk,
                    person,
                    &FixedPolicy,
                    Duration::from_millis(50),
                );
            });
            assert!(
                lines[2].contains("step 2 | control: edit box | action: type 23 characters (text not logged) | result: skipped by you in preview, nothing was run"),
                "{lines:#?}"
            );
            assert!(
                lines[3].contains("step 3 | control: Save | action: click | result: done"),
                "{lines:#?}"
            );
        }

        #[test]
        fn a_stopped_or_failed_replay_ends_with_a_line_that_says_so() {
            let lines = replay_logged("replay-stop", &task("Save"), Answer::Declined, Some("Save"));
            assert!(
                lines[3].contains(
                    "step 3 | control: Save | action: click | result: stopped before acting"
                ),
                "{lines:#?}"
            );
            assert!(
                lines[4].contains("result: stopped by you at step 3 |"),
                "{lines:#?}"
            );
            assert_eq!(lines.len(), 5, "{lines:#?}");

            let mut missing = task("Save");
            missing.steps[0] = open("wordpad");
            let lines = replay_logged("replay-fail", &missing, Answer::Declined, None);
            assert!(
                lines[1]
                    .contains("step 1 | control: - | action: open wordpad | result: could not act"),
                "{lines:#?}"
            );
            assert!(
                lines[2].contains("result: failed at step 1: AppNotFound |"),
                "{lines:#?}"
            );
            assert_eq!(lines.len(), 3, "{lines:#?}");
        }

        #[test]
        fn a_replayed_mail_draft_or_link_never_logs_its_recipient_words_or_query() {
            for target in [
                "mailto:review@example.test?body=SyntheticDraftBody",
                "https://example.test/search?q=SyntheticQuery#SyntheticFragment",
            ] {
                let saved = Task {
                    name: TASK.into(),
                    home: None,
                    steps: vec![TaskStep::Open {
                        app: AppRef::Shell {
                            target: target.into(),
                            program: None,
                        },
                        window: WindowMatch::default(),
                        impact: Impact::Routine,
                    }],
                };
                for answer in [Answer::Declined, Answer::Approved] {
                    let lines = replay_logged("replay-shell", &saved, answer, None);
                    assert!(
                        lines.iter().any(|line| line.contains("hidden]")),
                        "{lines:#?}"
                    );
                    for private in [
                        "review@",
                        "SyntheticDraftBody",
                        "SyntheticQuery",
                        "SyntheticFragment",
                    ] {
                        assert!(
                            !lines.iter().any(|line| line.contains(private)),
                            "{answer:?} {target}: {lines:#?}"
                        );
                    }
                }
            }
        }

        #[test]
        fn a_risky_step_question_is_logged_once_beside_its_step_or_the_decline() {
            let question = "replay \"weekly note\", step 3: press button \"Delete draft\"";
            let lines = replay_logged(
                "replay-asked",
                &task("Delete draft"),
                Answer::Approved,
                None,
            );
            assert_eq!(
                lines.iter().filter(|line| line.contains(question)).count(),
                1,
                "{lines:#?}"
            );
            assert!(
                lines[4].contains("step 3 | control: Delete draft | action: click | result: done | approval: approved by you"),
                "{lines:#?}"
            );
            assert!(lines[5].contains("result: completed"), "{lines:#?}");
            assert_eq!(lines.len(), 6, "{lines:#?}");

            let lines = replay_logged(
                "replay-declined",
                &task("Delete draft"),
                Answer::Declined,
                None,
            );
            assert_eq!(
                lines.iter().filter(|line| line.contains(question)).count(),
                1,
                "{lines:#?}"
            );
            assert!(lines[3].contains("declined by you"), "{lines:#?}");
            assert!(
                lines[4].contains("result: declined at step 3: deleting was not approved"),
                "{lines:#?}"
            );
            assert_eq!(lines.len(), 5, "{lines:#?}");
            assert!(
                !lines
                    .iter()
                    .any(|line| line.contains("waiting for your approval"))
            );
        }

        #[test]
        fn window_lines_name_the_program_never_a_title_that_holds_a_parameter() {
            let filled = "invoice 4417";
            let wait = DesktopOperation::WaitFor {
                window: WindowMatch {
                    process: Some("C:\\Windows\\notepad.EXE".into()),
                    title: Some(howlpc::skills::task::TitleMatch::Contains(filled.into())),
                },
                timeout: Duration::from_secs(1),
            };
            let entry = Entry::replay(
                TASK,
                &ReplayEvent::Desktop {
                    step: 0,
                    operation: &wait,
                    approved: false,
                    verification: None,
                    sent: false,
                },
                &mut Typed::default(),
            );
            assert_eq!(entry.action, "wait for the notepad window");
            let ended = ReplayOutcome::Stopped(howlpc::skills::replay::ReplayStop {
                step: 1,
                description: format!("type \"{filled}\" into field \"Name\""),
                reason: StopReason::WindowNotFound(format!("\"{filled}\"")),
            });
            let line =
                Entry::replay(TASK, &ReplayEvent::Ended(&ended), &mut Typed::default()).line();
            assert!(!line.contains("4417"), "{line}");
            assert!(
                line.contains("failed at step 2: the window it needs is not open"),
                "{line}"
            );

            let closed = ReplayOutcome::Stopped(howlpc::skills::replay::ReplayStop {
                step: 2,
                description: "press Ctrl+S".into(),
                reason: StopReason::Failed(format!("the window \"{filled} - Notepad\" closed")),
            });
            let line =
                Entry::replay(TASK, &ReplayEvent::Ended(&closed), &mut Typed::default()).line();
            assert!(!line.contains("4417"), "{line}");
            assert!(
                line.contains("failed at step 3: it could not be carried out"),
                "{line}"
            );

            let blocked = ReplayOutcome::Stopped(howlpc::skills::replay::ReplayStop {
                step: 0,
                description: "press button \"Install\"".into(),
                reason: StopReason::Failed("Howl never runs administrator actions".into()),
            });
            let line =
                Entry::replay(TASK, &ReplayEvent::Ended(&blocked), &mut Typed::default()).line();
            assert!(
                line.contains("failed at step 1: Howl never runs administrator actions"),
                "{line}"
            );

            for reason in [
                "the action failed (StaleTarget)",
                "the action failed (Unavailable)",
                "Unavailable",
                howlpc::safety::secret_field::PASSWORD_REFUSAL,
            ] {
                let failed = ReplayOutcome::Stopped(howlpc::skills::replay::ReplayStop {
                    step: 0,
                    description: "press button \"Save\"".into(),
                    reason: StopReason::Failed(reason.into()),
                });
                let line =
                    Entry::replay(TASK, &ReplayEvent::Ended(&failed), &mut Typed::default()).line();
                assert!(
                    line.contains(&format!("failed at step 1: {reason} |")),
                    "{line}"
                );
            }

            let check = TaskStep::Check {
                role: Role::Edit,
                name: Template::literal(SECRET),
            };
            let line = Entry::replay(
                TASK,
                &ReplayEvent::Passed {
                    step: 0,
                    task_step: &check,
                },
                &mut Typed::default(),
            )
            .line();
            assert!(!line.contains("4417"), "{line}");
            assert!(
                line.contains("control: - | action: check a control appears"),
                "{line}"
            );
        }

        #[test]
        fn a_check_or_a_switch_to_the_window_in_front_still_logs_its_step() {
            let mut steps = task("Save").steps;
            steps.insert(
                2,
                TaskStep::Check {
                    role: Role::Button,
                    name: Template::literal("Save"),
                },
            );
            steps.insert(3, TaskStep::SwitchTo(WindowMatch::process("notepad")));
            let task = Task {
                name: TASK.into(),
                home: None,
                steps,
            };
            let lines = replay_logged("replay-passed", &task, Answer::Declined, None);
            assert_eq!(
                columns(&lines[3..5]),
                [
                    "instruction: replay \"weekly note\", step 3 | control: - | action: check a control appears | result: done | approval: -",
                    "instruction: replay \"weekly note\", step 4 | control: - | action: switch to the notepad window | result: already in front | approval: -",
                ]
            );
            assert!(lines[5].contains("step 5 | control: Save"), "{lines:#?}");
            assert!(lines[6].contains("result: completed"), "{lines:#?}");
            assert_eq!(lines.len(), 7, "{lines:#?}");
        }

        #[test]
        fn stopping_while_a_question_is_open_is_logged_as_a_stop() {
            let lines = replay_logged(
                "replay-stop-asked",
                &task("Delete draft"),
                Answer::Declined,
                Some("Delete draft"),
            );
            assert!(
                lines[4].contains("result: stopped by you at step 3 |"),
                "{lines:#?}"
            );
            assert_eq!(lines.len(), 5, "{lines:#?}");
        }
    }

    /// The line a correction writes holds none of its words: it can quote a secret the
    /// task typed (SECRET-7731), a window's caption, a field's contents or text the
    /// task is about to type, and the log keeps none of those. The rig tests prove the
    /// whole log stays free of them during a run.
    #[test]
    fn a_correction_never_puts_the_secret_a_task_typed_in_the_log() {
        let line = Entry::correction().line();
        assert!(line.contains("result: Correction received |"), "{line}");
        assert!(!line.contains("SECRET-7731"), "{line}");
    }

    #[test]
    fn dates_are_proleptic_gregorian_utc() {
        assert_eq!(timestamp(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            timestamp(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "2000-02-29T00:00:00Z"
        );
    }

    #[test]
    fn a_note_name_is_split_at_spaces_and_quotes_but_never_at_a_comma() {
        for quoted in [
            r#"My folder is "C:\Cases\Smith,Jane""#,
            "My folder is \u{201c}C:\\Cases\\Smith,Jane\u{201d}",
            r"My folder is C:\Cases\Smith,Jane.",
        ] {
            assert_eq!(
                operands(quoted),
                ["my", "folder", "is", r"c:\cases\smith,jane"],
                "{quoted}"
            );
        }
        assert_eq!(
            operands(r"Compare C:\Cases\Smith, C:\Reports"),
            ["compare", r"c:\cases\smith", r"c:\reports"]
        );
    }

    #[test]
    fn a_typed_value_that_starts_inside_another_is_hidden_with_it() {
        let mut typed = Typed::default();
        typed.note(Some(&Operation::SetValue("BK2026-APR".into())));
        typed.note(Some(&Operation::SetValue("APR007".into())));
        assert_eq!(
            typed.hide("Booking BK2026-APR007 saved"),
            "Booking [typed text hidden] saved"
        );
    }

    #[test]
    fn a_label_sharing_a_notes_path_or_name_is_hidden_even_when_the_user_says_it() {
        let noted = [
            r"My project folder is C:\Projects\SyntheticOrchid".to_owned(),
            "\"export report\" (done)".to_owned(),
        ];
        assert_eq!(
            hide_noted(r"C:\Projects\SyntheticOrchid", &noted),
            NOTE_TEXT
        );
        assert_eq!(
            hide_noted("Export button", &noted),
            format!("{NOTE_TEXT} button")
        );
        assert_eq!(hide_noted("Reports", &noted), "Reports");
        for (path, note) in [
            (r"C:\ΠΕΤΡΟΣ", r"My folder is C:\ΠΕΤΡΟΣ"),
            (r"C:\R&D", r"My folder is C:\R&D"),
            (r"C:\HR\Q2", r"My folder is C:\HR\Q2"),
            (r"C:\Q7", r"My usual folder is C:\Q7"),
            (r"C:\Ann", r"C:\Ann"),
        ] {
            let hidden = hide_noted(path, &[note.to_owned()]);
            assert_eq!(hidden, NOTE_TEXT, "{path}");
        }
        assert_eq!(hide_noted("Ann stamp", &["Ann".to_owned()]), NOTE_TEXT);
        let about = ["I live in Pune and sign emails as Fay".to_owned()];
        assert_eq!(
            hide_noted("logo in the top corner", &about),
            "logo in the top corner"
        );
        assert_eq!(hide_noted("Fay logo", &about), NOTE_TEXT);
        for (name, label) in [
            ("FP", "FP stamp"),
            ("QZ", "QZ stamp"),
            ("张三", "张三 stamp"),
            ("我叫张三", "张三的章"),
            ("İŞ", "İŞ stamp"),
        ] {
            let hidden = hide_noted(label, &[name.to_owned()]);
            assert!(hidden.contains(NOTE_TEXT), "{label}: {hidden}");
            assert!(
                !hidden.contains(name.trim_start_matches("我叫")),
                "{label}: {hidden}"
            );
        }
        assert_eq!(hide_noted("张三 stamp", &["张三".to_owned()]), NOTE_TEXT);
        assert_eq!(hide_noted(r"C:\R&D", &[r"C:\R&D".to_owned()]), NOTE_TEXT);
        for path in [r"C:\ProjectsArchive", r"C:\Projects\Plans"] {
            let notes = [r"My project folder is C:\Projects".to_owned()];
            assert_eq!(hide_noted(path, &notes), NOTE_TEXT);
            assert_eq!(hide_noted(&format!("\"{path}\""), &notes), NOTE_TEXT);
        }
        assert_eq!(
            hide_noted("Downloads", &["Keep Downloads tidy".to_owned()]),
            NOTE_TEXT
        );
    }

    /// An app may show a note's name with the spaces run together, as "PriyaRaman"
    /// for a note "Priya Raman", so a glued name is hidden too.
    #[test]
    fn a_glued_note_name_is_hidden() {
        let noted = ["My manager is Priya Raman".to_owned()];
        assert_eq!(
            hide_noted("PriyaRaman stamp", &noted),
            format!("{NOTE_TEXT} stamp")
        );
        assert_eq!(hide_noted("priyaraman", &noted), NOTE_TEXT);
    }

    /// The note's own letters may be fullwidth while the app shows ASCII: the glued
    /// run is compared by characters, not by bytes, so it is still hidden.
    #[test]
    fn a_glued_name_from_a_fullwidth_note_is_hidden() {
        assert_eq!(
            hide_noted(
                "PriyaRaman stamp",
                &["My manager is Ｐｒｉｙａ Ｒａｍａｎ".to_owned()]
            ),
            format!("{NOTE_TEXT} stamp")
        );
    }

    /// A name glued across a lowercase particle is hidden too, though the particle
    /// alone is a common word the log keeps.
    #[test]
    fn a_glued_note_name_with_a_lowercase_particle_is_hidden() {
        assert_eq!(
            hide_noted("MariadoCarmo stamp", &["Maria do Carmo".to_owned()]),
            format!("{NOTE_TEXT} stamp")
        );
    }

    #[test]
    fn a_glued_name_across_a_common_word_is_hidden() {
        assert_eq!(
            hide_noted("BankofAmerica", &["Bank of America".to_owned()]),
            NOTE_TEXT
        );
    }

    /// A name can be shown in another character width, as "Ｐｒｉｙａ" for a note
    /// "Priya", so both sides are compared under a compatibility fold.
    #[test]
    fn a_fullwidth_note_name_is_hidden() {
        assert_eq!(
            hide_noted("Ｐｒｉｙａ stamp", &["Priya".to_owned()]),
            NOTE_TEXT
        );
        assert_eq!(
            hide_noted("ＰｒｉｙａＲａｍａｎ", &["Priya Raman".to_owned()]),
            NOTE_TEXT
        );
    }

    /// A run of three or more words is still hidden though only adjacent pairs are
    /// matched: the pair spans touch, and hide_as merges them into the run's span.
    #[test]
    fn a_glued_run_of_three_words_is_hidden() {
        let noted = ["My manager is Priya Devi Raman".to_owned()];
        assert_eq!(hide_noted("PriyaDeviRaman", &noted), NOTE_TEXT);
        assert_eq!(
            hide_noted("xPriyaDeviRamany", &noted),
            format!("x{NOTE_TEXT}y")
        );
    }

    /// Only runs of two or more words are glued, as before: a lone word is hidden only
    /// where it stands whole (see [`note_words`]), so the common "of" stays.
    #[test]
    fn a_single_word_is_not_hidden_as_a_glued_run() {
        let noted = ["Bank of America".to_owned()];
        assert_eq!(hide_noted("of", &noted), "of");
        assert_eq!(hide_noted("the of", &noted), "the of");
    }

    /// Notes like a full store's: about 1000 characters each, of words the labels below
    /// share none of.
    fn many_notes(count: usize) -> Vec<String> {
        let words = [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
            "juliet", "kilo", "lima", "mike", "november", "oscar", "papa",
        ];
        (0..count)
            .map(|n| {
                let mut note = String::new();
                let mut i = n;
                while note.len() < 990 {
                    note.push_str(words[i % words.len()]);
                    note.push_str(&format!("{} ", i % 97));
                    i += 7;
                }
                note
            })
            .collect()
    }

    /// Masking a long label stays fast, counted rather than timed so the bound is the
    /// same on every machine and CI cannot flake it: the label positions are tried
    /// against only the patterns that can start there: 104,416 matches tried here,
    /// where #152's every-run masking tried 79,085,784.
    #[test]
    fn hiding_notes_in_a_long_label_stays_fast() {
        let notes = many_notes(100);
        let label = "Quarterly planning document for the regional team - draft ".repeat(4);
        MATCH_ATTEMPTS.with(|attempts| attempts.set(0));
        let hidden = hide_noted(&label, &notes);
        let attempts = MATCH_ATTEMPTS.with(std::cell::Cell::get);
        assert_eq!(hidden, label, "these notes share no word with the label");
        assert!(attempts < 1_000_000, "{attempts} match attempts");
    }

    #[test]
    fn a_remembered_sign_in_is_hidden_whole_even_when_the_user_name_was_typed() {
        let mut typed = Typed::default();
        typed.note(Some(&Operation::SetValue("bob".into())));
        for clause in [
            "sign in as bob with password hunter2",
            "log in as bob, PIN 4821",
            "Sign me in as bob using SampleCredential",
            "log me into the portal as bob with SampleCredential",
            "sign us on as bob SampleCredential",
        ] {
            let kept = remembered_instruction(clause, &typed);
            assert_eq!(kept, HIDDEN_INSTRUCTION);
            assert!(!kept.contains("hunter2") && !kept.contains("4821"));
        }
    }

    #[test]
    fn a_remembered_instruction_holding_a_short_typed_value_inside_a_word_is_hidden_whole() {
        let mut typed = Typed::default();
        typed.note(Some(&Operation::SetValue("42".into())));
        typed.note(Some(&Operation::SetValue("86".into())));
        let kept = remembered_instruction(
            "Split reference 4286 equally between Area and Number",
            &typed,
        );
        assert_eq!(kept, HIDDEN_INSTRUCTION);
        assert_eq!(
            remembered_instruction("Set the quantity to 42", &typed),
            format!("Set the quantity to {HIDDEN_TEXT}")
        );
    }

    #[test]
    fn a_remembered_instruction_keeps_no_mail_draft_or_link_query() {
        let kept = remembered_instruction(
            "Prepare a draft using mailto:qa@example.test?body=SampleDraft and review it",
            &Typed::default(),
        );
        assert!(
            !kept.contains("qa@") && !kept.contains("SampleDraft"),
            "{kept}"
        );
        let kept = remembered_instruction(
            "open https://example.test/reset?token=SampleToken",
            &Typed::default(),
        );
        assert!(!kept.contains("SampleToken"), "{kept}");
        for (typed_value, clause) in [
            (
                "https://example.test/SyntheticPrivate?view=1",
                "Use https://example.test/SyntheticPrivate?view=1 as my homepage",
            ),
            (
                "https://example.test/private-project-72?view=fixture",
                "Make a bookmark for https://example.test/private-project-72?view=fixture",
            ),
        ] {
            let mut typed = Typed::default();
            typed.note(Some(&Operation::SetValue(typed_value.into())));
            let kept = remembered_instruction(clause, &typed);
            assert!(
                !kept.contains("example.test") && !kept.contains("view="),
                "{kept}"
            );
            assert!(kept.contains(HIDDEN_TEXT), "{kept}");
        }
        let mut typed = Typed::default();
        typed.note(Some(&Operation::SetValue("2345".into())));
        assert_eq!(
            remembered_instruction(
                "Write two three four five in Name then review https://example.test/plan?view=fixture",
                &typed
            ),
            HIDDEN_INSTRUCTION
        );
        for typed_value in ["mail", "mailto", "to"] {
            let mut typed = Typed::default();
            typed.note(Some(&Operation::SetValue(typed_value.into())));
            let kept = remembered_instruction(
                "Search for mail then review mailto:sample@example.test?body=SolMailMarker",
                &typed,
            );
            assert!(
                !kept.contains("sample@") && !kept.contains("SolMailMarker"),
                "{typed_value}: {kept}"
            );
        }
    }

    #[test]
    fn a_remembered_instruction_holds_no_text_howl_typed() {
        let mut typed = Typed::default();
        typed.note(Some(&Operation::SetValue("Priya Sharma".into())));
        assert_eq!(
            remembered_instruction("Fill in the name Priya Sharma", &typed),
            format!("Fill in the name {HIDDEN_TEXT}")
        );
        assert_eq!(
            remembered_instruction("type hunter2 in the box", &Typed::default()),
            HIDDEN_INSTRUCTION
        );
        assert_eq!(
            remembered_instruction(" rename report-1.txt to report-2.txt ", &Typed::default()),
            "rename report-1.txt to report-2.txt"
        );
    }
    #[test]
    fn a_refused_background_typing_never_logs_the_text() {
        let secret = "SECRET-7731";
        let refused = report(
            StepOutcome::ActionFailed(howlpc::actions::contract::ActionError::NoFocusSafeWay),
            Role::Edit,
            "Notes",
            Operation::SetValue(secret.into()),
            false,
        );
        let mut typed = Typed::default();
        typed.note(refused.operation.as_ref());
        let line = Entry::step_after(&format!("type {secret} into Notes"), &refused, &typed).line();
        assert!(!line.contains(secret), "{line}");
        // The line is the refused step's, with the text counted but not written.
        assert!(
            line.contains("type 11 characters (text not logged)"),
            "{line}"
        );
        assert!(line.contains("result: could not act"), "{line}");
    }
}
