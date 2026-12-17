//! Spoken replies with the voice built into Windows. Synthesis runs on the PC, offline and
//! free, through `Windows.Media.SpeechSynthesis`; the WAV it makes is played with
//! `PlaySound`, which a later call or [`WavPlayer::stop`] cuts off.

use windows::{
    Media::SpeechSynthesis::SpeechSynthesizer,
    Storage::Streams::{Buffer, DataReader, InputStreamOptions},
    Win32::{
        Foundation::E_FAIL,
        Media::Audio::{PlaySoundW, SND_ASYNC, SND_FLAGS, SND_MEMORY, SND_NODEFAULT},
        System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    },
    core::{HSTRING, PCWSTR, Result},
};

/// A spoken reply is one short sentence; anything near this size is not one.
const MAX_WAV_BYTES: u64 = 16 * 1024 * 1024;

/// A Windows Runtime apartment for the calling thread, kept while this lives.
pub struct Apartment;

impl Apartment {
    pub fn init() -> Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

/// Turns text into speech in memory with the default Windows voice. Needs a Windows
/// Runtime apartment on the calling thread ([`Apartment`]).
pub struct Synthesizer(SpeechSynthesizer);

impl Synthesizer {
    pub fn new() -> Result<Self> {
        SpeechSynthesizer::new().map(Self)
    }

    /// The spoken `text` as a WAV file in memory. Nothing is played and nothing leaves
    /// the PC.
    pub fn wav(&self, text: &str) -> Result<Vec<u8>> {
        let stream = self
            .0
            .SynthesizeTextToStreamAsync(&HSTRING::from(text))?
            .join()?;
        let size = stream.Size()?;
        if size == 0 || size > MAX_WAV_BYTES {
            return Err(E_FAIL.into());
        }
        let mut wav = Vec::with_capacity(size as usize);
        while (wav.len() as u64) < size {
            let wanted = (size - wav.len() as u64) as u32;
            let buffer = Buffer::Create(wanted)?;
            let read = stream
                .ReadAsync(&buffer, wanted, InputStreamOptions::None)?
                .join()?;
            let length = read.Length()? as usize;
            if length == 0 {
                break;
            }
            let mut chunk = vec![0; length];
            DataReader::FromBuffer(&read)?.ReadBytes(&mut chunk)?;
            wav.extend_from_slice(&chunk);
        }
        if wav.len() as u64 != size || !wav.starts_with(b"RIFF") {
            return Err(E_FAIL.into());
        }
        Ok(wav)
    }
}

/// Plays one WAV at a time from memory, without waiting for it to end. The process has
/// one `PlaySound` channel, so keep one player.
#[derive(Default)]
pub struct WavPlayer {
    /// `PlaySound` reads the WAV while it plays, so it is kept until the sound is stopped.
    playing: Option<Vec<u8>>,
}

impl WavPlayer {
    /// Stop any sound still playing, then start `wav`.
    pub fn play(&mut self, wav: Vec<u8>) -> bool {
        self.stop();
        let wav = self.playing.insert(wav);
        unsafe {
            PlaySoundW(
                PCWSTR(wav.as_ptr().cast()),
                None,
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            )
        }
        .as_bool()
    }

    /// Stop the sound, if one is playing. Returns once it has stopped.
    pub fn stop(&mut self) {
        if self.playing.is_some() {
            let _ = unsafe { PlaySoundW(PCWSTR::null(), None, SND_FLAGS(0)) };
            self.playing = None;
        }
    }
}

impl Drop for WavPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Uses the voice built into Windows and writes to memory, never to the speakers or
    /// the network. Whether the reply is audible is not checked here.
    #[test]
    fn the_built_in_voice_speaks_a_reply_into_memory() {
        let _apartment = Apartment::init().unwrap();
        let synthesizer = Synthesizer::new().unwrap();
        let wav = synthesizer.wav("Done.").unwrap();
        assert_eq!(&wav[8..12], b"WAVE");
        let samples = data_chunk(&wav).expect("the WAV has a data chunk");
        assert!(
            samples.iter().any(|&byte| byte != 0),
            "the synthesized audio is empty or silent"
        );
    }

    /// The audio of a RIFF WAV file: the body of its "data" chunk.
    fn data_chunk(wav: &[u8]) -> Option<&[u8]> {
        let mut at = 12;
        while at + 8 <= wav.len() {
            let size = u32::from_le_bytes(wav[at + 4..at + 8].try_into().ok()?) as usize;
            let body = wav.get(at + 8..at + 8 + size)?;
            if &wav[at..at + 4] == b"data" {
                return Some(body);
            }
            at += 8 + size + size % 2;
        }
        None
    }
}
