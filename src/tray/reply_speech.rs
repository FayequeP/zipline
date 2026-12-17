//! What Howl says aloud when a request ends or waits for an answer, and the "Speak
//! replies" setting that turns it off.
//!
//! A reply is one short sentence in Howl's own fixed words. It never names a control
//! and never quotes the request, the window or the model, so text Howl typed at any
//! point in the request, a field's content and anything from a password field cannot
//! be spoken; the question box and the outline show which control is meant. Speaking
//! is output only: a spoken question is answered in the question box, never by voice,
//! and adds no way to approve.

use crate::{activity_log::Answer, shell::ConfirmationDetail};
use howlpc::{
    actions::contract::Operation, core::contract::StepOutcome, migrate::DATA_DIR,
    overlay::contract::WolfState, safety::contract::Impact, verification::contract::Verification,
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
};

/// Present while "Speak replies" is off. Replies are spoken by default.
const OFF_MARKER: &str = "speak-replies-off";

/// Said before the box that asks to delete a saved task. The task's name is not said:
/// it is the user's own text.
pub const DELETE_TASK_QUESTION: &str = "This deletes a saved task for good. Should I delete it?";

/// Says a sentence aloud. A new sentence cuts off the one being spoken.
pub trait Speaker {
    fn speak(&mut self, text: &str);
    fn stop(&mut self);
}

/// The tray's spoken replies: each new reply cuts off the last, and with "Speak
/// replies" off nothing is spoken.
pub struct ReplyVoice<S: Speaker> {
    speaker: S,
    on: bool,
}

impl<S: Speaker> ReplyVoice<S> {
    pub fn new(speaker: S, on: bool) -> Self {
        Self { speaker, on }
    }

    pub fn is_on(&self) -> bool {
        self.on
    }

    /// A new reply: stop the one still being spoken, then say `sentence`, if any.
    pub fn reply(&mut self, sentence: Option<&str>) {
        if !self.on {
            return;
        }
        self.speaker.stop();
        if let Some(sentence) = sentence {
            self.speaker.speak(sentence);
        }
    }

    /// Turning replies off stops the one being spoken.
    pub fn set_on(&mut self, on: bool) {
        if self.on && !on {
            self.speaker.stop();
        }
        self.on = on;
    }
}

/// Say `question`, then open the box that asks it with `ask`. For a box that the
/// question box helpers do not open, such as deleting a saved task.
pub fn ask_aloud<T>(
    say: &mut dyn FnMut(&'static str),
    question: &'static str,
    ask: impl FnOnce() -> T,
) -> T {
    say(question);
    ask()
}

/// What to say when a request ends or stops to ask. `wolf` is the wolf the request chose
/// for itself, such as a saved-task command's; it says how it ended more truly than the
/// outcome does. A request that ended before it could act, such as one with no app
/// window, has no outcome.
pub fn finished(
    outcome: Option<StepOutcome>,
    wolf: Option<WolfState>,
    model_question: bool,
    confirmation: Option<&ConfirmationDetail>,
) -> Option<String> {
    if let Some(detail) = confirmation {
        return confirmation_question(detail);
    }
    if model_question {
        return Some("I have a question for you. It's on screen.".into());
    }
    let sentence = match (wolf, outcome) {
        (Some(wolf), _) => match wolf {
            WolfState::Done => "Done.",
            WolfState::Error => "That didn't work.",
            WolfState::Stopped => "Stopped.",
            WolfState::NotConfirmed => "Canceled.",
            WolfState::Idle
            | WolfState::Listening
            | WolfState::Working
            | WolfState::Targeting
            | WolfState::Asking => return None,
        },
        (None, Some(outcome)) => outcome_sentence(outcome),
        (None, None) => "Nothing was run. The reason is on screen.",
    };
    Some(sentence.into())
}

/// The planner reuses `Blocked` and `Unmatched` for several reasons (a window it could
/// not read, a password field, a model error), so those say only that the reason shows.
fn outcome_sentence(outcome: StepOutcome) -> &'static str {
    match outcome {
        StepOutcome::Completed(Verification::Verified) => "Done.",
        StepOutcome::Completed(Verification::Unknown) => {
            "I did it, but I couldn't confirm that it worked."
        }
        StepOutcome::Unmatched => "I couldn't do that. The reason is on screen.",
        StepOutcome::Ambiguous => "More than one control matches. Which one did you mean?",
        StepOutcome::NeedsConfirmation(_) => "I need your answer before I go on.",
        StepOutcome::Blocked => "I didn't run that. The reason is on screen.",
        StepOutcome::ActionFailed(_) => "That didn't work.",
        StepOutcome::Stopped => "Stopped.",
        StepOutcome::Shown => "It's outlined on screen.",
        StepOutcome::PasswordField => "I don't type into password fields.",
    }
}

/// What to say once the question box is answered. A yes says nothing: the action's own
/// result follows. A no cancels only the step asked about, since earlier steps of the
/// same request may already have run.
pub fn answered(answer: Answer) -> Option<&'static str> {
    match answer {
        Answer::Approved => None,
        Answer::Declined => Some("Canceled."),
        Answer::TimedOut => Some("No answer, so I canceled it."),
        Answer::Stopped => Some("Stopped."),
    }
}

/// The spoken form of a question about one step of a multi-step task or saved task.
/// `reason` is Howl's own fixed wording of why it asks, never the step's description,
/// which can quote the text the step types.
pub fn step_question(reason: &'static str) -> String {
    join(reason, "Should I go ahead?")
}

/// Howl's fixed wording of why it asks about an action of this impact.
pub fn impact_reason(impact: Impact) -> &'static str {
    match impact {
        Impact::Routine => "",
        Impact::Send => "This may send something.",
        Impact::Delete => "This may delete something.",
        Impact::Pay => "This may spend money.",
        Impact::Permissions => "This may change permissions or settings.",
        Impact::Install => "This may install or remove software.",
        Impact::Unknown => "I can't tell what this control does.",
        Impact::AdminOrUac => "This needs administrator rights.",
    }
}

/// The question box's question, spoken, about "it": the outlined control. `None` when
/// the tray shows no box for it.
fn confirmation_question(detail: &ConfirmationDetail) -> Option<String> {
    let reason = impact_reason(detail.impact);
    if detail.gesture.is_some() {
        return Some(join(reason, "Should I go ahead?"));
    }
    let act = match &detail.operation {
        Operation::Invoke => "click it",
        Operation::SetValue(text) if text.is_empty() => "clear it",
        Operation::SetValue(_) => "type into it",
        Operation::Append(_) | Operation::AppendSpoken(_) => "add text to it",
        Operation::Toggle => "toggle it",
        Operation::Select => "select it",
        Operation::Scroll { .. } => "scroll it",
        Operation::Explorer(_) => return None,
    };
    Some(join(reason, &format!("Should I {act}?")))
}

fn join(reason: &str, question: &str) -> String {
    if reason.is_empty() {
        question.to_owned()
    } else {
        format!("{reason} {question}")
    }
}

/// Where the "Speak replies" setting is kept.
pub fn setting_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|root| PathBuf::from(root).join(DATA_DIR).join(OFF_MARKER))
}

/// Whether replies are spoken: on unless the user turned them off.
pub fn load_setting(path: Option<&Path>) -> bool {
    !path.is_some_and(Path::exists)
}

pub fn save_setting(path: &Path, on: bool) -> io::Result<()> {
    if on {
        match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    } else {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, "off\n")
    }
}

/// Plays audio that [`serve`] made.
pub trait Player {
    fn play(&mut self, audio: Vec<u8>);
    fn stop(&mut self);
}

/// A [`Speaker`] that hands each sentence to a speech thread running [`serve`], so the
/// tray never waits for a voice. Only the newest request is ever played.
pub struct Queued {
    requests: Sender<Option<String>>,
    latest: Arc<AtomicU64>,
}

/// The speech thread's side of [`Queued`].
pub struct Line {
    requests: Receiver<Option<String>>,
    latest: Arc<AtomicU64>,
    seen: u64,
}

pub fn queued() -> (Queued, Line) {
    let (requests, received) = mpsc::channel();
    let latest = Arc::new(AtomicU64::new(0));
    (
        Queued {
            requests,
            latest: latest.clone(),
        },
        Line {
            requests: received,
            latest,
            seen: 0,
        },
    )
}

impl Queued {
    fn send(&mut self, request: Option<String>) {
        self.latest.fetch_add(1, Ordering::SeqCst);
        let _ = self.requests.send(request);
    }
}

impl Speaker for Queued {
    fn speak(&mut self, text: &str) {
        self.send(Some(text.to_owned()));
    }

    fn stop(&mut self) {
        self.send(None);
    }
}

impl Line {
    /// Whether a request newer than the one being handled has been made.
    fn overtaken(&self) -> bool {
        self.latest.load(Ordering::SeqCst) != self.seen
    }
}

/// Speak each request until the [`Queued`] side is dropped. Every request first stops
/// what is playing. A sentence is played only while it is still the newest request,
/// checked again after `synthesize`, which takes a while.
pub fn serve(
    mut line: Line,
    mut synthesize: impl FnMut(&str) -> Option<Vec<u8>>,
    player: &mut impl Player,
) {
    while let Ok(request) = line.requests.recv() {
        line.seen += 1;
        player.stop();
        let Some(text) = request else { continue };
        if line.overtaken() {
            continue;
        }
        let Some(audio) = synthesize(&text) else {
            continue;
        };
        if !line.overtaken() {
            player.play(audio);
        }
    }
    player.stop();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::{ConfirmationDetail, GestureApproval};
    use howlpc::{
        actions::{
            contract::{ActionError, ExplorerCommand},
            gesture::{Click, Gesture},
        },
        uia::contract::{Element, ElementRef, Role, Snapshot, TreeQuality},
    };
    use std::{
        cell::RefCell,
        rc::Rc,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[derive(Clone, Default)]
    struct FakeSpeaker(Rc<RefCell<Vec<String>>>);

    impl Speaker for FakeSpeaker {
        fn speak(&mut self, text: &str) {
            self.0.borrow_mut().push(format!("say {text}"));
        }

        fn stop(&mut self) {
            self.0.borrow_mut().push("stop".into());
        }
    }

    fn detail(
        impact: Impact,
        target: &str,
        role: Role,
        operation: Operation,
    ) -> ConfirmationDetail {
        ConfirmationDetail {
            impact,
            target: target.into(),
            role,
            operation,
            clause: format!("click {target}"),
            remaining: String::new(),
            clarification: None,
            gesture: None,
        }
    }

    #[test]
    fn each_way_a_request_ends_is_one_short_sentence() {
        let cases = [
            (
                Some(StepOutcome::Completed(Verification::Verified)),
                "Done.",
            ),
            (
                Some(StepOutcome::Completed(Verification::Unknown)),
                "I did it, but I couldn't confirm that it worked.",
            ),
            (
                Some(StepOutcome::Unmatched),
                "I couldn't do that. The reason is on screen.",
            ),
            (
                Some(StepOutcome::Ambiguous),
                "More than one control matches. Which one did you mean?",
            ),
            (
                Some(StepOutcome::NeedsConfirmation(Impact::Send)),
                "I need your answer before I go on.",
            ),
            (
                Some(StepOutcome::Blocked),
                "I didn't run that. The reason is on screen.",
            ),
            (
                Some(StepOutcome::ActionFailed(ActionError::Unavailable)),
                "That didn't work.",
            ),
            (Some(StepOutcome::Stopped), "Stopped."),
            (Some(StepOutcome::Shown), "It's outlined on screen."),
            (
                Some(StepOutcome::PasswordField),
                "I don't type into password fields.",
            ),
            // Ended before acting: no app window, or no speech heard.
            (None, "Nothing was run. The reason is on screen."),
        ];
        for (outcome, sentence) in cases {
            assert_eq!(
                finished(outcome, None, false, None).as_deref(),
                Some(sentence),
                "{outcome:?}"
            );
        }
    }

    /// The planner ends with `Blocked` for a window it could not read and a password
    /// field, and with `Unmatched` for a model error; none of those is an administrator
    /// action or a missing control, so neither sentence names a reason.
    #[test]
    fn reused_outcomes_claim_no_particular_reason() {
        for outcome in [StepOutcome::Blocked, StepOutcome::Unmatched] {
            let spoken = finished(Some(outcome), None, false, None).unwrap();
            for claim in ["administrator", "password", "find", "control", "model"] {
                assert!(!spoken.contains(claim), "{outcome:?}: {spoken}");
            }
        }
    }

    /// A saved-task command's wolf says how it ended; its outcome alone would call a
    /// failed replay "stopped".
    #[test]
    fn a_request_s_own_wolf_decides_what_is_said() {
        let failed = Some(StepOutcome::Stopped);
        let cases = [
            (WolfState::Done, Some("Done.")),
            (WolfState::Error, Some("That didn't work.")),
            (WolfState::Stopped, Some("Stopped.")),
            (WolfState::NotConfirmed, Some("Canceled.")),
            (WolfState::Idle, None),
            (WolfState::Asking, None),
        ];
        for (wolf, sentence) in cases {
            assert_eq!(
                finished(failed, Some(wolf), false, None).as_deref(),
                sentence,
                "{wolf:?}"
            );
        }
    }

    #[test]
    fn a_question_from_the_model_is_announced_not_read_out() {
        assert_eq!(
            finished(Some(StepOutcome::Ambiguous), None, true, None).as_deref(),
            Some("I have a question for you. It's on screen.")
        );
    }

    #[test]
    fn an_approval_question_says_why_and_what_it_would_do() {
        let cases = [
            (
                detail(Impact::Send, "Send", Role::Button, Operation::Invoke),
                Some("This may send something. Should I click it?"),
            ),
            (
                detail(
                    Impact::Delete,
                    "Delete draft",
                    Role::Button,
                    Operation::Invoke,
                ),
                Some("This may delete something. Should I click it?"),
            ),
            (
                detail(Impact::Pay, "Pay now", Role::Button, Operation::Invoke),
                Some("This may spend money. Should I click it?"),
            ),
            (
                detail(Impact::Install, "Install", Role::Button, Operation::Invoke),
                Some("This may install or remove software. Should I click it?"),
            ),
            (
                detail(
                    Impact::Permissions,
                    "Allow",
                    Role::Checkbox,
                    Operation::Toggle,
                ),
                Some("This may change permissions or settings. Should I toggle it?"),
            ),
            (
                detail(Impact::Unknown, "Go", Role::Other, Operation::Select),
                Some("I can't tell what this control does. Should I select it?"),
            ),
            (
                detail(Impact::AdminOrUac, "Yes", Role::Button, Operation::Invoke),
                Some("This needs administrator rights. Should I click it?"),
            ),
            (
                detail(
                    Impact::Routine,
                    "Next",
                    Role::Button,
                    Operation::Scroll { lines: 3 },
                ),
                Some("Should I scroll it?"),
            ),
            (
                detail(
                    Impact::Delete,
                    "Body",
                    Role::Edit,
                    Operation::SetValue(String::new()),
                ),
                Some("This may delete something. Should I clear it?"),
            ),
            (
                detail(
                    Impact::Delete,
                    "Body",
                    Role::Edit,
                    Operation::SetValue("x".into()),
                ),
                Some("This may delete something. Should I type into it?"),
            ),
            (
                detail(
                    Impact::Send,
                    "Notes",
                    Role::Document,
                    Operation::AppendSpoken("hi".into()),
                ),
                Some("This may send something. Should I add text to it?"),
            ),
            (
                detail(
                    Impact::Delete,
                    "Archive",
                    Role::Other,
                    Operation::Explorer(ExplorerCommand::CreateFolder("Archive".into())),
                ),
                None,
            ),
        ];
        for (asked, sentence) in cases {
            for outcome in [None, Some(StepOutcome::NeedsConfirmation(asked.impact))] {
                assert_eq!(
                    finished(outcome, None, false, Some(&asked)).as_deref(),
                    sentence,
                    "{asked:?}"
                );
            }
        }
    }

    #[test]
    fn a_gesture_question_names_no_control() {
        let element = Element {
            reference: ElementRef { snapshot: 1, id: 2 },
            role: Role::Edit,
            name: "meet me at 5, code 4417".into(),
        };
        let snapshot = Snapshot {
            version: 1,
            quality: TreeQuality::Usable,
            elements: vec![element.clone()],
        };
        let gesture = Gesture::Click {
            target: element.reference,
            click: Click::Right,
        };
        let asked = ConfirmationDetail {
            gesture: Some(GestureApproval {
                words: gesture.words(&snapshot),
                gesture,
                touched: vec![(element.name.clone(), Role::Edit)],
                identities: vec![None],
                approved: Vec::new(),
            }),
            ..detail(Impact::Delete, &element.name, Role::Edit, Operation::Invoke)
        };
        assert_eq!(
            finished(None, None, false, Some(&asked)).as_deref(),
            Some("This may delete something. Should I go ahead?")
        );
    }

    /// The activity log's masking cases, and the cases it cannot see: a value typed in an
    /// earlier step of the same request ("type 4417 into PIN, then click Pay $4417 now"),
    /// and a label that holds it with other spacing. No name is ever said, so none of
    /// them can leak, in any case, quoting, spacing or length.
    #[test]
    fn typed_text_field_content_and_passwords_are_never_spoken() {
        let secret = "Hunter2-Correct-Horse";
        let echoed = "meet me at 5, code 4417";
        let value = "Confidential: Q3 layoffs";
        let asked = |target: &str, role, operation, clause: &str| ConfirmationDetail {
            clause: clause.into(),
            ..detail(Impact::Send, target, role, operation)
        };
        let cases = [
            asked(
                "Password",
                Role::Edit,
                Operation::SetValue(secret.into()),
                &format!("type {secret} into the password box"),
            ),
            asked(
                "PIN",
                Role::Edit,
                Operation::Append(secret.to_lowercase()),
                &format!("ADD {} TO PIN", secret.to_uppercase()),
            ),
            asked(
                echoed,
                Role::Edit,
                Operation::SetValue(echoed.into()),
                echoed,
            ),
            asked(echoed, Role::Document, Operation::Invoke, "click the note"),
            asked(
                value,
                Role::Other,
                Operation::Select,
                "select the label list",
            ),
            asked(
                value,
                Role::Other,
                Operation::Invoke,
                &format!("click {value}"),
            ),
            asked(
                &format!("Send \"{}\" now", secret.to_uppercase()),
                Role::Button,
                Operation::SetValue(secret.into()),
                &format!("write {secret} in message"),
            ),
            asked(
                "Pay $4417 now",
                Role::Button,
                Operation::Invoke,
                "click pay",
            ),
            asked("Send 4417", Role::Button, Operation::Invoke, "click send"),
            asked(
                "Search: hunter  2",
                Role::Button,
                Operation::Invoke,
                "search",
            ),
            asked(
                "Search:\thunter\n2",
                Role::Checkbox,
                Operation::Toggle,
                "toggle it",
            ),
            asked(echoed, Role::Other, Operation::Toggle, "toggle it"),
            asked(
                &"Layoffs ".repeat(40),
                Role::Button,
                Operation::Invoke,
                "click",
            ),
            asked("‘Café’ «4417»", Role::Button, Operation::Invoke, "click"),
        ];
        for case in &cases {
            let spoken = finished(None, None, false, Some(case)).unwrap();
            let squeezed: String = spoken
                .to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric())
                .collect();
            for leak in [
                "hunter",
                "horse",
                "meet",
                "4417",
                "layoffs",
                "confidential",
                "café",
                "pin",
                "password",
                "search",
                "pay",
            ] {
                assert!(!squeezed.contains(leak), "{leak} spoken in: {spoken}");
            }
            assert!(spoken.ends_with('?'), "{spoken}");
        }
    }

    #[test]
    fn each_answer_to_the_question_box_is_said_truly() {
        assert_eq!(answered(Answer::Approved), None);
        assert_eq!(answered(Answer::Declined), Some("Canceled."));
        assert_eq!(
            answered(Answer::TimedOut),
            Some("No answer, so I canceled it.")
        );
        assert_eq!(answered(Answer::Stopped), Some("Stopped."));
    }

    #[test]
    fn a_step_question_speaks_only_howl_s_own_reason() {
        assert_eq!(
            step_question(impact_reason(Impact::Pay)),
            "This may spend money. Should I go ahead?"
        );
        assert_eq!(step_question(""), "Should I go ahead?");
    }

    /// Deleting a saved task asks in its own box, from the menu or from "forget <name>".
    #[test]
    fn the_delete_question_is_said_before_its_box_opens_without_the_task_s_name() {
        let events = RefCell::new(Vec::new());
        let kept = ask_aloud(
            &mut |sentence| events.borrow_mut().push(format!("say {sentence}")),
            DELETE_TASK_QUESTION,
            || {
                events.borrow_mut().push("box".into());
                false
            },
        );
        assert!(!kept);
        assert_eq!(
            events.into_inner(),
            [
                "say This deletes a saved task for good. Should I delete it?",
                "box"
            ]
        );
    }

    #[test]
    fn a_new_reply_stops_the_one_being_spoken() {
        let speaker = FakeSpeaker::default();
        let mut voice = ReplyVoice::new(speaker.clone(), true);
        voice.reply(Some("This may send something. Should I click it?"));
        voice.reply(Some("Done."));
        voice.reply(None);
        assert_eq!(
            *speaker.0.borrow(),
            [
                "stop",
                "say This may send something. Should I click it?",
                "stop",
                "say Done.",
                "stop",
            ]
        );
    }

    #[test]
    fn with_speak_replies_off_nothing_is_spoken() {
        let speaker = FakeSpeaker::default();
        let mut voice = ReplyVoice::new(speaker.clone(), false);
        voice.reply(Some("Done."));
        voice.reply(None);
        assert!(!voice.is_on());
        assert!(speaker.0.borrow().is_empty());

        let mut voice = ReplyVoice::new(speaker.clone(), true);
        voice.reply(Some("Should I click it?"));
        voice.set_on(false);
        voice.reply(Some("Done."));
        voice.set_on(false);
        assert_eq!(
            *speaker.0.borrow(),
            ["stop", "say Should I click it?", "stop"]
        );
        voice.set_on(true);
        voice.reply(Some("Done."));
        assert_eq!(speaker.0.borrow().last().unwrap(), "say Done.");
    }

    #[test]
    fn speak_replies_is_on_by_default_and_remembered_when_turned_off() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "howlpc-speak-replies-{}-{nanos}",
            std::process::id()
        ));
        let path = dir.join("HowlPC").join(OFF_MARKER);
        assert!(load_setting(None));
        assert!(load_setting(Some(&path)));
        save_setting(&path, true).unwrap();
        assert!(load_setting(Some(&path)));
        save_setting(&path, false).unwrap();
        assert!(!load_setting(Some(&path)));
        save_setting(&path, false).unwrap();
        assert!(!load_setting(Some(&path)));
        save_setting(&path, true).unwrap();
        assert!(load_setting(Some(&path)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct FakePlayer(Vec<String>);

    impl Player for FakePlayer {
        fn play(&mut self, audio: Vec<u8>) {
            self.0
                .push(format!("play {}", String::from_utf8(audio).unwrap()));
        }

        fn stop(&mut self) {
            self.0.push("stop".into());
        }
    }

    /// Requests made while the thread was busy leave only the newest to be played.
    #[test]
    fn the_speech_thread_plays_only_the_newest_reply() {
        let (mut speaker, line) = queued();
        speaker.speak("Should I click Send?");
        speaker.stop();
        speaker.speak("Done.");
        drop(speaker);
        let mut player = FakePlayer::default();
        let mut synthesized = Vec::new();
        serve(
            line,
            |text| {
                synthesized.push(text.to_owned());
                Some(text.as_bytes().to_vec())
            },
            &mut player,
        );
        assert_eq!(synthesized, ["Done."]);
        assert_eq!(player.0, ["stop", "stop", "stop", "play Done.", "stop"]);
    }

    /// A reply that arrives while the last one is still being made into audio stops that
    /// one from ever playing.
    #[test]
    fn a_reply_made_while_the_last_was_synthesized_cuts_it_off() {
        let (mut speaker, line) = queued();
        speaker.speak("Should I click Send?");
        let mut newer = Some(speaker);
        let mut player = FakePlayer::default();
        serve(
            line,
            |text| {
                if let Some(mut speaker) = newer.take() {
                    speaker.speak("Stopped.");
                }
                Some(text.as_bytes().to_vec())
            },
            &mut player,
        );
        assert_eq!(player.0, ["stop", "stop", "play Stopped.", "stop"]);
    }

    #[test]
    fn audio_that_could_not_be_made_is_skipped() {
        let (mut speaker, line) = queued();
        speaker.speak("Done.");
        drop(speaker);
        let mut player = FakePlayer::default();
        serve(line, |_| None, &mut player);
        assert_eq!(player.0, ["stop", "stop"]);
    }
}
