//! Cuts the 20 ms ticks of one speaker into whole utterances.

use std::path::Path;

/// What the speech recognition wants. Discord's sound can be decoded to it directly.
pub const SAMPLE_RATE: u32 = 16_000;
const TICK_MS: usize = 20;
pub const SAMPLES_PER_TICK: usize = SAMPLE_RATE as usize / 1000 * TICK_MS;

/// About -45 dB of full scale. Speech in a call is around -25.
const QUIET: f32 = 180.0;

/// Silence that ends an utterance. People pause to think, so this is not short.
const END_SILENCE_TICKS: usize = 1200 / TICK_MS;
/// Anything shorter is a click or a cough.
const MIN_SPEECH_TICKS: usize = 240 / TICK_MS;
/// An open microphone that never pauses must not fill the memory.
const MAX_TICKS: usize = 60_000 / TICK_MS;

#[derive(Default)]
pub struct Segmenter {
    samples: Vec<i16>,
    speech_ticks: usize,
    silent_ticks: usize,
}

impl Segmenter {
    /// Whether an utterance has begun and not ended.
    pub fn is_open(&self) -> bool {
        self.speech_ticks > 0
    }

    /// The utterance as far as it has come.
    pub fn so_far(&self) -> &[i16] {
        &self.samples
    }

    /// Takes one tick of mono sound, or `None` if the speaker sent nothing.
    /// Returns the utterance once the speaker has finished it.
    pub fn tick(&mut self, sound: Option<&[i16]>) -> Option<Vec<i16>> {
        let loud = sound.is_some_and(is_loud);
        if loud {
            self.speech_ticks += 1;
            self.silent_ticks = 0;
        } else if self.speech_ticks == 0 {
            return None;
        } else {
            self.silent_ticks += 1;
        }
        // Keep the pauses, or words on both sides of them run together.
        self.samples
            .extend_from_slice(sound.unwrap_or(&[0; SAMPLES_PER_TICK]));
        if self.silent_ticks < END_SILENCE_TICKS && self.samples.len() < MAX_TICKS * SAMPLES_PER_TICK {
            return None;
        }
        let done = std::mem::take(self);
        (done.speech_ticks >= MIN_SPEECH_TICKS).then_some(done.samples)
    }
}

/// The average level of a piece of sound.
pub fn loudness(sound: &[i16]) -> f32 {
    let sum: f32 = sound.iter().map(|&s| (s as f32).powi(2)).sum();
    (sum / sound.len().max(1) as f32).sqrt()
}

/// Discord also sends breathing, keyboards and the room. Those must not count as speech.
pub fn is_loud(sound: &[i16]) -> bool {
    loudness(sound) > QUIET
}

/// Writes 16-bit mono WAV.
pub fn write_wav(path: &Path, rate: u32, samples: &[i16]) -> std::io::Result<()> {
    let bytes = samples.len() as u32 * 2;
    let mut out = Vec::with_capacity(44 + bytes as usize);
    out.extend(b"RIFF");
    out.extend((36 + bytes).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes()); // PCM
    out.extend(1u16.to_le_bytes()); // mono
    out.extend(rate.to_le_bytes());
    out.extend((rate * 2).to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend(bytes.to_le_bytes());
    out.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    std::fs::write(path, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOUND: [i16; SAMPLES_PER_TICK] = [1000; SAMPLES_PER_TICK];

    fn feed(s: &mut Segmenter, sound: Option<&[i16]>, ticks: usize) -> Vec<Vec<i16>> {
        (0..ticks).filter_map(|_| s.tick(sound)).collect()
    }

    #[test]
    fn a_pause_to_think_does_not_end_the_utterance() {
        let mut s = Segmenter::default();
        assert!(feed(&mut s, Some(&SOUND), 50).is_empty());
        assert!(feed(&mut s, None, END_SILENCE_TICKS - 1).is_empty());
        assert!(feed(&mut s, Some(&SOUND), 50).is_empty());
        let done = feed(&mut s, None, END_SILENCE_TICKS);
        assert_eq!(done.len(), 1);
        let ticks = 100 + 2 * END_SILENCE_TICKS - 1;
        assert_eq!(done[0].len(), ticks * SAMPLES_PER_TICK);
    }

    #[test]
    fn silence_and_clicks_give_nothing() {
        let mut s = Segmenter::default();
        assert!(feed(&mut s, None, 500).is_empty());
        assert!(feed(&mut s, Some(&SOUND), MIN_SPEECH_TICKS - 1).is_empty());
        assert!(feed(&mut s, None, 500).is_empty());
    }

    #[test]
    fn background_noise_neither_starts_nor_prolongs_an_utterance() {
        const NOISE: [i16; SAMPLES_PER_TICK] = [100; SAMPLES_PER_TICK];
        let mut s = Segmenter::default();
        assert!(feed(&mut s, Some(&NOISE), 500).is_empty());
        assert!(!s.is_open());
        feed(&mut s, Some(&SOUND), 50);
        assert_eq!(feed(&mut s, Some(&NOISE), END_SILENCE_TICKS).len(), 1);
    }

    #[test]
    fn endless_sound_is_cut() {
        let mut s = Segmenter::default();
        assert_eq!(feed(&mut s, Some(&SOUND), MAX_TICKS).len(), 1);
    }

    #[test]
    fn wav_header_matches_the_data() {
        let path = std::env::temp_dir().join(format!("call-me-test-{}.wav", std::process::id()));
        write_wav(&path, SAMPLE_RATE, &SOUND).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(bytes.len(), 44 + SOUND.len() * 2);
        assert_eq!(&bytes[40..44], &(SOUND.len() as u32 * 2).to_le_bytes());
    }
}
