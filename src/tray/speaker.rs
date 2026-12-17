//! The tray's voice: a thread that turns each reply into audio with the voice built into
//! Windows and plays it. Nothing leaves the PC.

use crate::reply_speech::{self, Player, Queued};
use howlpc::voice::windows::tts::{Apartment, Synthesizer, WavPlayer};
use std::thread;

struct Speakers(WavPlayer);

impl Player for Speakers {
    fn play(&mut self, audio: Vec<u8>) {
        let _ = self.0.play(audio);
    }

    fn stop(&mut self) {
        self.0.stop();
    }
}

/// Start the speech thread. The voice is loaded on the first reply, and a PC without one
/// stays silent.
pub fn start() -> Queued {
    let (speaker, line) = reply_speech::queued();
    let _ = thread::Builder::new()
        .name("howl-reply-speech".into())
        .spawn(move || {
            let apartment = Apartment::init().ok();
            let mut synthesizer = None;
            let mut player = Speakers(WavPlayer::default());
            reply_speech::serve(
                line,
                |text| {
                    apartment.as_ref()?;
                    if synthesizer.is_none() {
                        synthesizer = Synthesizer::new().ok();
                    }
                    synthesizer.as_ref()?.wav(text).ok()
                },
                &mut player,
            );
            // The player and the voice are released before the apartment.
            drop(player);
            drop(synthesizer);
            drop(apartment);
        });
    speaker
}
