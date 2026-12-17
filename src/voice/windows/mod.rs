mod mic;
pub mod tts;
mod vosk;

use std::{
    error::Error,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use windows::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        Console::{
            CONSOLE_MODE, FOCUS_EVENT, GetConsoleMode, GetStdHandle, INPUT_RECORD, KEY_EVENT,
            ReadConsoleInputW, STD_INPUT_HANDLE,
        },
        Threading::{INFINITE, WaitForMultipleObjects, WaitForSingleObject},
    },
    UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_SPACE},
};

use crate::commands::speech::is_dictation;

use super::{
    PhraseBiased, PushToTalk, SpeechDecoder,
    contract::{VoiceInput, VoiceUnavailable},
    file::{PcmReplay, read_pcm},
    streaming::MAX_SECONDS,
};
pub use mic::{Microphone, probe_microphone, test_microphone_levels};
pub use vosk::Vosk;

const RELEASE_POLL_MS: u32 = 15;

/// An offline recognizer for desktop callers without an interactive console.
pub struct DesktopVoice {
    voice: PushToTalk<Microphone, PhraseBiased<Vosk, Vosk>>,
    event: windows::Win32::Foundation::HANDLE,
}

impl DesktopVoice {
    /// Recognition prefers `phrases` and falls back to open vocabulary for other speech.
    pub fn load(dll: &Path, model: &Path, phrases: &[String]) -> Result<Self, Box<dyn Error>> {
        Self::load_after_probe(dll, model, phrases, Microphone::probe)
    }

    fn load_after_probe(
        dll: &Path,
        model: &Path,
        phrases: &[String],
        probe: impl FnOnce() -> Result<(), VoiceUnavailable>,
    ) -> Result<Self, Box<dyn Error>> {
        probe()?;
        let mic = Microphone::new()?;
        let open = Vosk::load(dll, model)?;
        let decoder = PhraseBiased::new(open.with_phrases(phrases)?, open, is_dictation);
        let event = mic.event();
        Ok(Self {
            voice: PushToTalk::new(mic, decoder),
            event,
        })
    }

    /// Capture while held, reporting when capture starts and when it stops.
    pub fn listen_while_held(
        &mut self,
        held: impl Fn() -> bool,
        started: impl FnOnce(),
        released: impl FnOnce(),
    ) -> Result<Option<String>, Box<dyn Error>> {
        if !held() {
            return Ok(None);
        }
        self.voice.press_to_talk()?;
        started();
        let deadline = Instant::now() + Duration::from_secs(MAX_SECONDS);
        while held() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.voice.cancel();
                return Err("push-to-talk timed out; limit is 30 seconds".into());
            }
            let wait = (remaining.as_millis().max(1) as u32).min(RELEASE_POLL_MS);
            let ready = unsafe { WaitForMultipleObjects(&[self.event], false, wait) };
            if ready == WAIT_OBJECT_0 || ready == WAIT_TIMEOUT {
                for _ in 0..mic::DRAIN_LIMIT {
                    self.voice.poll_partial()?;
                }
            } else {
                self.voice.cancel();
                return Err(std::io::Error::last_os_error().into());
            }
        }
        released();
        Ok(self.voice.release_and_transcribe()?)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SpaceAction {
    Wait,
    Start,
    Release,
}

fn space_action(holding: bool, console_press: bool, async_state: i16) -> SpaceAction {
    // Plain VT input can synthesize an up event directly after the down event.
    // Only the sign bit reports the physical key's current state.
    match (holding, console_press, async_state.is_negative()) {
        (false, true, true) => SpaceAction::Start,
        (true, _, false) => SpaceAction::Release,
        _ => SpaceAction::Wait,
    }
}

fn physical_space_action(holding: bool, console_press: bool) -> SpaceAction {
    let async_state = unsafe { GetAsyncKeyState(i32::from(VK_SPACE.0)) };
    space_action(holding, console_press, async_state)
}

pub(crate) fn transcribe_file<D: SpeechDecoder>(
    path: &Path,
    load_decoder: impl FnOnce() -> Result<D, Box<dyn Error>>,
) -> Result<Option<String>, Box<dyn Error>> {
    let pcm = read_pcm(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let decoder = load_decoder()?;
    let mut voice = PushToTalk::new(PcmReplay::new(&pcm), decoder);
    voice.press_to_talk()?;
    Ok(voice.release_and_transcribe()?)
}

/// Listen for a single push-to-talk utterance in the foreground Windows console.
/// The callback may plan speculatively; only the returned transcript is final.
pub fn listen_once<D: SpeechDecoder>(
    load_decoder: impl FnOnce() -> Result<D, Box<dyn Error>>,
    mut on_partial: impl FnMut(&str),
) -> Result<Option<String>, Box<dyn Error>> {
    let available = u32::from(probe_microphone().is_ready());
    check_microphone(available)?;
    let console = unsafe { GetStdHandle(STD_INPUT_HANDLE)? };
    unsafe { GetConsoleMode(console, &mut CONSOLE_MODE::default()) }
        .map_err(|_| "push-to-talk requires an interactive Windows console")?;
    let decoder = load_decoder()?;
    let mic = Microphone::new()?;
    let handles = [console, mic.event()];
    let mut voice = PushToTalk::new(mic, decoder);
    let mut deadline: Option<Instant> = None;
    eprintln!("Hold Space to talk, release to submit, or press Esc to cancel.");

    loop {
        let wait = match deadline {
            None => INFINITE,
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err("push-to-talk timed out; limit is 30 seconds".into());
                }
                (remaining.as_millis().max(1) as u32).min(RELEASE_POLL_MS)
            }
        };
        let ready = unsafe { WaitForMultipleObjects(&handles, false, wait) };
        if ready == WAIT_TIMEOUT {
            if physical_space_action(deadline.is_some(), false) == SpaceAction::Release {
                return Ok(voice.release_and_transcribe()?);
            }
            if deadline.is_some() {
                for _ in 0..mic::DRAIN_LIMIT {
                    if let Some(partial) = voice.poll_partial()? {
                        on_partial(&partial);
                    }
                }
            }
            continue;
        }
        if ready.0 == WAIT_OBJECT_0.0 + 1 {
            if deadline.is_some() {
                // The event can coalesce notifications for multiple completed buffers.
                for _ in 0..mic::DRAIN_LIMIT {
                    if let Some(partial) = voice.poll_partial()? {
                        on_partial(&partial);
                    }
                }
            }
            continue;
        }
        if ready != WAIT_OBJECT_0 {
            return Err("could not wait for console or microphone input".into());
        }
        let mut record = [INPUT_RECORD::default()];
        let mut count = 0;
        unsafe { ReadConsoleInputW(console, &mut record, &mut count)? };
        if count == 0 {
            continue;
        }
        let record = record[0];
        let event = u32::from(record.EventType);
        if event == FOCUS_EVENT && deadline.is_some() {
            if !unsafe { record.Event.FocusEvent }.bSetFocus.as_bool() {
                return Ok(None);
            }
        } else if event == KEY_EVENT {
            let key = unsafe { record.Event.KeyEvent };
            let pressed = key.bKeyDown.as_bool();
            if key.wVirtualKeyCode == VK_ESCAPE.0 && pressed {
                return Ok(None);
            }
            if key.wVirtualKeyCode == VK_SPACE.0 {
                match physical_space_action(deadline.is_some(), pressed) {
                    SpaceAction::Start => {
                        voice.press_to_talk().map_err(|_| {
                            "could not start push-to-talk; check the default microphone or use --voice-file with a recording"
                        })?;
                        deadline = Some(Instant::now() + Duration::from_secs(MAX_SECONDS));
                    }
                    SpaceAction::Release => return Ok(voice.release_and_transcribe()?),
                    SpaceAction::Wait => {}
                }
            }
        }
    }
}

/// Listen for one push-to-talk utterance from a GUI window until `release` is set,
/// `cancel` is set, or the 30-second limit is reached.
pub fn listen_until_released(
    dll: &Path,
    model: &Path,
    release: &AtomicBool,
    cancel: &AtomicBool,
    mut on_started: impl FnMut(),
    mut on_partial: impl FnMut(&str),
) -> Result<Option<String>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let mic_status = probe_microphone();
    if !mic_status.is_ready() {
        return Err(format!(
            "{} {}",
            mic_status.summary(),
            mic_status.recovery_hint()
        ));
    }
    let decoder = Vosk::load(dll, model)
        .map_err(|err| format!("Could not load the offline voice engine: {err}"))?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let mic =
        Microphone::new().map_err(|_| "Could not open the Windows microphone.".to_string())?;
    let event = mic.event();
    let mut voice = PushToTalk::new(mic, decoder);
    voice
        .press_to_talk()
        .map_err(|_| "Could not start listening on your microphone.".to_string())?;
    on_started();
    let deadline = Instant::now() + Duration::from_secs(MAX_SECONDS);

    loop {
        if cancel.load(Ordering::Relaxed) {
            voice.cancel();
            return Ok(None);
        }
        if release.load(Ordering::Relaxed) {
            return voice
                .release_and_transcribe()
                .map_err(|_| "Could not finish transcribing your speech.".to_string());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            voice.cancel();
            return Err("Listening stopped at the 30-second limit. Try a shorter command.".into());
        }
        let wait_ms = (remaining.as_millis().max(1) as u32).min(RELEASE_POLL_MS);
        let ready = unsafe { WaitForSingleObject(event, wait_ms) };
        if ready != WAIT_OBJECT_0 && ready != WAIT_TIMEOUT {
            voice.cancel();
            return Err("Microphone input was interrupted.".into());
        }
        for _ in 0..mic::DRAIN_LIMIT {
            match voice.poll_partial() {
                Ok(Some(partial)) => on_partial(&partial),
                Ok(None) => {}
                Err(_) => {
                    voice.cancel();
                    return Err("Could not process audio from your microphone.".into());
                }
            }
        }
    }
}

fn check_microphone(devices: u32) -> Result<(), &'static str> {
    if devices == 0 {
        Err("No microphone was found. Use --voice-file <path> with --voice.")
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DesktopVoice, Path, SpaceAction, VoiceUnavailable, check_microphone, space_action,
    };

    #[test]
    fn missing_microphone_suggests_file_input() {
        assert_eq!(
            check_microphone(0),
            Err("No microphone was found. Use --voice-file <path> with --voice.")
        );
        assert_eq!(check_microphone(1), Ok(()));
    }

    #[test]
    fn missing_microphone_is_reported_without_loading_the_model() {
        let missing = Path::new("not-a-valid-vosk-path");
        let result =
            DesktopVoice::load_after_probe(missing, missing, &[], || Err(VoiceUnavailable));
        assert!(matches!(result, Err(error) if error.is::<VoiceUnavailable>()));
    }

    #[test]
    fn synthesized_key_up_does_not_stop_a_physical_hold() {
        assert_eq!(space_action(false, true, i16::MIN), SpaceAction::Start);
        assert_eq!(space_action(true, false, i16::MIN), SpaceAction::Wait);
        assert_eq!(space_action(true, true, i16::MIN), SpaceAction::Wait);
        assert_eq!(space_action(true, false, 0), SpaceAction::Release);
    }

    #[test]
    fn a_console_record_cannot_start_capture_without_a_physical_press() {
        assert_eq!(space_action(false, true, 1), SpaceAction::Wait);
        assert_eq!(space_action(false, false, i16::MIN), SpaceAction::Wait);
    }
}
