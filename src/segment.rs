//! Cuts the 20 ms ticks of one speaker into whole utterances.

use std::path::Path;
use std::time::Duration;

/// What the speech recognition wants. Discord's sound can be decoded to it directly.
pub const SAMPLE_RATE: u32 = 16_000;
const TICK_MS: usize = 20;
pub const SAMPLES_PER_TICK: usize = SAMPLE_RATE as usize / 1000 * TICK_MS;

/// About -45 dB of full scale. Speech in a call is around -25.
const QUIET: f32 = 180.0;

/// Silence that ends an utterance. People pause to think, so this is not short.
pub const END_SILENCE: Duration = Duration::from_millis(1200);
const END_SILENCE_TICKS: usize = END_SILENCE.as_millis() as usize / TICK_MS;
/// Silence after which the program finds out what was said, in case that was all.
pub const PAUSE: Duration = Duration::from_millis(300);
const PAUSE_TICKS: usize = PAUSE.as_millis() as usize / TICK_MS;
/// Anything shorter is a click or a cough.
const MIN_SPEECH_TICKS: usize = 240 / TICK_MS;
/// An open microphone that never pauses must not fill the memory.
const MAX_TICKS: usize = 60_000 / TICK_MS;

/// Something that the owner has said.
#[derive(Debug, PartialEq)]
pub struct Utterance {
    /// The words of the part that is settled already, see `Segmenter::settle`.
    pub before: String,
    /// The sound after that.
    pub sound: Vec<i16>,
    /// How long they really spoke. As long as this stays the same, no word has been added.
    pub mark: usize,
}

#[derive(Default)]
pub struct Segmenter {
    before: String,
    /// How long the owner had spoken when that part was settled.
    settled: usize,
    samples: Vec<i16>,
    speech_ticks: usize,
    silent_ticks: usize,
    /// How long the owner had spoken at the last pause that was reported.
    reported: usize,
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

    /// Reports every pause once, with the utterance so far. A click after a settled part is no news.
    pub fn pause(&mut self) -> Option<Utterance> {
        let new = self.is_pause()
            && self.reported != self.speech_ticks
            && self.speech_ticks - self.settled >= MIN_SPEECH_TICKS;
        new.then(|| {
            self.reported = self.speech_ticks;
            self.utterance()
        })
    }

    /// Ends the utterance at the pause with this mark, unless the owner has gone on since then.
    pub fn cut(&mut self, mark: usize) -> bool {
        let still = self.is_pause() && self.speech_ticks == mark;
        if still {
            *self = Self::default();
        }
        still
    }

    /// Keeps only the words of this utterance and forgets its sound, so that a long one need not be
    /// recognized again from the start. Does nothing if that utterance has ended.
    pub fn settle(&mut self, so_far: &Utterance, words: &str) {
        if self.reported == so_far.mark {
            self.before = words.to_owned();
            self.settled = so_far.mark;
            let quiet = self.samples.len() - self.without_quiet_start().len();
            self.samples.drain(..quiet + so_far.sound.len());
        }
    }

    fn utterance(&self) -> Utterance {
        Utterance {
            before: self.before.clone(),
            sound: self.without_quiet_start().to_vec(),
            mark: self.speech_ticks,
        }
    }

    /// Without the silence that is left of the pause after a settled part.
    fn without_quiet_start(&self) -> &[i16] {
        let ticks = self.samples.chunks(SAMPLES_PER_TICK);
        let quiet = ticks.take_while(|tick| !is_loud(tick)).count();
        &self.samples[(quiet * SAMPLES_PER_TICK).min(self.samples.len())..]
    }

    fn is_pause(&self) -> bool {
        self.speech_ticks >= MIN_SPEECH_TICKS && self.silent_ticks >= PAUSE_TICKS
    }

    /// Takes one tick of mono sound, or `None` if the speaker sent nothing.
    /// Returns the utterance once the speaker has finished it.
    pub fn tick(&mut self, sound: Option<&[i16]>) -> Option<Utterance> {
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
        (done.speech_ticks >= MIN_SPEECH_TICKS).then(|| done.utterance())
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

    fn feed(s: &mut Segmenter, sound: Option<&[i16]>, ticks: usize) -> Vec<Utterance> {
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
        assert_eq!(done[0].sound.len(), ticks * SAMPLES_PER_TICK);
        assert_eq!(done[0].mark, 100);
    }

    #[test]
    fn cuts_at_a_pause_only_if_the_owner_does_not_go_on() {
        let mut s = Segmenter::default();
        feed(&mut s, Some(&SOUND), 50);
        feed(&mut s, None, PAUSE_TICKS - 1);
        assert_eq!(s.pause(), None, "too short");
        feed(&mut s, None, 1);
        let first = s.pause().unwrap().mark;
        assert_eq!(s.pause(), None, "only once");
        feed(&mut s, Some(&SOUND), 1);
        assert!(!s.cut(first), "the owner speaks");
        feed(&mut s, None, PAUSE_TICKS);
        assert!(!s.cut(first), "the owner has spoken");
        let second = s.pause().unwrap().mark;
        assert!(s.cut(second));
        assert!(!s.is_open());
        assert!(feed(&mut s, None, END_SILENCE_TICKS).is_empty(), "not again");
    }

    #[test]
    fn keeps_only_the_words_of_a_settled_part() {
        let mut s = Segmenter::default();
        feed(&mut s, Some(&SOUND), 50);
        feed(&mut s, None, PAUSE_TICKS);
        let first = s.pause().unwrap();
        feed(&mut s, None, 3); // Goes on while the words are recognized.
        s.settle(&first, "One.");
        feed(&mut s, None, 3);
        feed(&mut s, Some(&SOUND), 20);
        feed(&mut s, None, PAUSE_TICKS);
        let second = s.pause().unwrap();
        assert_eq!((second.before.as_str(), second.mark), ("One.", 70));
        assert_eq!(second.sound.len(), (20 + PAUSE_TICKS) * SAMPLES_PER_TICK);
        s.settle(&second, "One. Two.");
        let done = feed(&mut s, None, END_SILENCE_TICKS).pop().unwrap();
        assert_eq!((done.before.as_str(), done.sound.len()), ("One. Two.", 0));
        feed(&mut s, Some(&SOUND), 20);
        s.settle(&second, "Too late.");
        feed(&mut s, None, PAUSE_TICKS);
        assert_eq!(s.pause().unwrap().before, "", "another utterance");
    }

    #[test]
    fn keeps_what_is_said_while_a_part_is_settled() {
        let mut s = Segmenter::default();
        feed(&mut s, Some(&SOUND), 50);
        feed(&mut s, None, PAUSE_TICKS);
        let first = s.pause().unwrap();
        feed(&mut s, None, 5);
        feed(&mut s, Some(&SOUND), 10); // Goes on while the words are recognized.
        s.settle(&first, "One.");
        feed(&mut s, Some(&SOUND), 10);
        feed(&mut s, None, PAUSE_TICKS);
        let second = s.pause().unwrap();
        assert_eq!((second.before.as_str(), second.mark), ("One.", 70));
        assert_eq!(second.sound.len(), (20 + PAUSE_TICKS) * SAMPLES_PER_TICK);
    }

    #[test]
    fn a_click_after_a_settled_part_waits_for_the_end() {
        let mut s = Segmenter::default();
        feed(&mut s, Some(&SOUND), 50);
        feed(&mut s, None, PAUSE_TICKS);
        let first = s.pause().unwrap();
        s.settle(&first, "One.");
        feed(&mut s, Some(&SOUND), 1);
        feed(&mut s, None, PAUSE_TICKS);
        assert_eq!(s.pause(), None);
        let done = feed(&mut s, None, END_SILENCE_TICKS).pop().unwrap();
        assert_eq!((done.before.as_str(), done.mark), ("One.", 51));
        let length = (1 + END_SILENCE_TICKS) * SAMPLES_PER_TICK;
        assert_eq!(done.sound.len(), length, "but it is not lost");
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
