//! Listens to the owner: when they have finished, and what they have said.

use std::time::Duration;

use serenity::all::UserId;
use tokio::sync::mpsc;
use tokio::time::{sleep, sleep_until, Instant};

use crate::ears::{Ears, Speech};
use crate::hearing::Hearing;
use crate::segment::{self, Utterance};
use crate::system::{log, Result};

/// Silence after a whole sentence in which the helper starts to think. If the owner goes on after all,
/// the answer is thrown away.
const THINK_AFTER: Duration = Duration::from_millis(500);

/// What the owner has said.
pub enum Said {
    Sound(Utterance),
    /// Already turned into words: a whole sentence, after a short pause.
    Sentence(String),
}

pub struct Listener {
    pub ears: Ears,
    hearing: Hearing,
    heard: mpsc::UnboundedReceiver<Utterance>,
    /// The words at the last pause. If nothing was added until the end, they are the whole utterance.
    known: Option<(usize, String)>,
    /// Not to speak before, if the owner was taken to have finished before the usual silence was over.
    not_before: Option<Instant>,
    /// Set if the owner made a sound before the bot had finished saying this. It may be an echo.
    overlapped: Option<String>,
}

impl Listener {
    pub fn load(owner: UserId) -> Result<Self> {
        let (ears, heard) = Ears::new(owner);
        Ok(Self {
            ears,
            hearing: Hearing::load()?,
            heard,
            known: None,
            not_before: None,
            overlapped: None,
        })
    }

    pub async fn warm_up(&self) -> Result<()> {
        self.hearing.warm_up().await
    }

    /// Forgets everything, for a new start in the channel.
    pub fn reset(&mut self) {
        self.ears.reset();
        while self.heard.try_recv().is_ok() {}
        (self.known, self.not_before, self.overlapped) = (None, None, None);
    }

    /// Waits until the owner has said something, or pauses. Loses nothing if it is stopped.
    pub async fn speech(&mut self) -> Result<Speech> {
        tokio::select! {
            biased;
            utterance = self.heard.recv() => Ok(Speech::Ended(utterance.ok_or("the ears are gone")?)),
            so_far = self.ears.pause() => Ok(Speech::Paused(so_far)),
        }
    }

    /// Whether the owner has finished. Loses no sound if it is stopped.
    pub async fn judge(&mut self, speech: Speech) -> Result<Option<Said>> {
        match speech {
            Speech::Ended(utterance) => Ok(Some(Said::Sound(utterance))),
            Speech::Paused(so_far) => self.is_that_all(so_far).await,
        }
    }

    /// Finds out in a pause what the owner has said. If that is a whole sentence and they do not go on,
    /// it counts at once, and the helper can start to think.
    async fn is_that_all(&mut self, so_far: Utterance) -> Result<Option<Said>> {
        let paused = Instant::now() - segment::PAUSE;
        let words = self.understand(&so_far.sound, "pause after").await?;
        if is_whole(&words) {
            sleep_until(paused + THINK_AFTER).await;
            if self.ears.cut(so_far.mark) {
                self.not_before = Some(paused + segment::END_SILENCE);
                return Ok(Some(Said::Sentence(words)));
            }
        }
        self.known = Some((so_far.mark, words));
        Ok(None)
    }

    /// Turns what the owner said into words, with a note if it may be an echo. Empty if it was only noise.
    pub async fn words(&mut self, said: Said) -> Result<String> {
        let words = match said {
            Said::Sound(utterance) => match self.known.take() {
                Some((mark, words)) if mark == utterance.mark => words,
                _ => self.understand(&utterance.sound, "heard").await?,
            },
            Said::Sentence(words) => words,
        };
        let overlapped = self.overlapped.take();
        if !words.is_empty() && overlapped.is_some_and(|spoken| is_echo(&words, &spoken)) {
            return Ok(format!("[may be an echo of your own words, ask again:] {words}"));
        }
        Ok(words)
    }

    async fn understand(&self, sound: &[i16], what: &str) -> Result<String> {
        let words = self.hearing.words(sound).await?;
        log(&format!(
            "{what} (level {:.0}): {words}",
            segment::loudness(sound)
        ));
        Ok(words)
    }

    /// Whether the owner is really saying something while the bot speaks, and not just making a noise.
    pub async fn is_interrupted(&self, spoken: &str) -> bool {
        if !self.ears.may_be_interrupting() {
            return false;
        }
        let words = self.understand(&self.ears.so_far(), "interruption").await;
        words.is_ok_and(|words| !words.is_empty() && !is_echo(&words, spoken))
    }

    /// What the owner is still saying, or has said since they were last heard.
    pub async fn went_on(&mut self) -> Result<String> {
        let mut all = Vec::new();
        while let Some(speech) = self.ears.finish(&mut self.heard).await {
            if let Some(said) = self.judge(speech).await? {
                all.push(self.words(said).await?);
            }
        }
        all.retain(|words| !words.is_empty());
        Ok(all.join(" "))
    }

    /// However quick the answer is, the owner gets the usual silence to go on.
    pub async fn leave_time(&mut self) {
        let Some(not_before) = self.not_before.take() else {
            return;
        };
        while Instant::now() < not_before && !self.ears.is_talking() {
            sleep(Duration::from_millis(20)).await;
        }
    }

    /// Forgets what came in while the bot said this: an "mm-hm" is no answer.
    pub fn forget_while(&mut self, spoken: &str) {
        while let Ok(utterance) = self.heard.try_recv() {
            let seconds = utterance.sound.len() as f32 / segment::SAMPLE_RATE as f32;
            log(&format!("ignored {seconds:.1} s of sound while the helper spoke"));
        }
        self.overlapped = self.ears.is_talking().then(|| spoken.to_owned());
    }
}

/// Whether this may be all that the owner wants to say. If in doubt it is not: then the program only
/// waits a little longer. The full stop alone says little, because it is there after "Yes, but" as well.
fn is_whole(words: &str) -> bool {
    const GOES_ON: &str = " a about an and are as at because but by can could for from hm hmm i if in is \
        it's like maybe my of on or our should so than that the then to uh uhm um was we well when \
        where which will with would your ";
    let last = words.split_whitespace().last().unwrap_or_default();
    let word = last.trim_end_matches(['.', '?', '!']).to_lowercase();
    word.len() < last.len() && !word.is_empty() && !GOES_ON.contains(&format!(" {word} "))
}

/// Whether all of these words, in this order, are in what the bot just said.
/// The last one may be cut off, because the sound is checked while it goes on.
fn is_echo(words: &str, spoken: &str) -> bool {
    let plain = |text: &str| {
        let letters = text
            .to_lowercase()
            .replace(|c: char| !c.is_alphanumeric() && !c.is_whitespace(), "");
        format!(" {} ", letters.split_whitespace().collect::<Vec<_>>().join(" "))
    };
    plain(spoken).contains(plain(words).trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::SAMPLES_PER_TICK;
    use crate::voice::Voice;

    /// Plays a sound to the ears as fast as it would come from Discord, and then silence.
    /// Returns what was heard, and how long after the last word.
    async fn hear(listener: &mut Listener, sound: &[i16]) -> (bool, String, Duration) {
        let ears = listener.ears.clone();
        let ticks: Vec<_> = sound.as_chunks::<SAMPLES_PER_TICK>().0.to_vec();
        let last = ticks.iter().rposition(|tick| segment::is_loud(tick)).unwrap();
        let start = Instant::now();
        let feed = tokio::spawn(async move {
            for i in 0..ticks.len() + 100 {
                ears.tick(ticks.get(i).map(|tick| &tick[..]));
                sleep_until(start + Duration::from_millis(20) * i as u32).await;
            }
        });
        let said = loop {
            let speech = listener.speech().await.unwrap();
            if let Some(said) = listener.judge(speech).await.unwrap() {
                break said;
            }
        };
        let early = matches!(said, Said::Sentence(_));
        let words = listener.words(said).await.unwrap();
        let after = start
            .elapsed()
            .saturating_sub(Duration::from_millis(20) * last as u32);
        feed.await.unwrap();
        (early, words, after)
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the models, see the README"]
    async fn never_takes_longer_than_the_usual_silence() {
        let voice = Voice::load().unwrap();
        let mut listener = Listener::load(UserId::new(1)).unwrap();
        listener.warm_up().await.unwrap();
        let long = "Yes, keep it faster like this, and any way to make it even faster is always welcome, \
            because then it really feels like a conversation with somebody";
        for (text, whole) in [
            ("Yes, that is right.", true),
            ("Yes, on Monday, but", false),
            (&format!("{long}, and"), false),
        ] {
            let sound = voice.sound_for_tests(text).await;
            let (early, words, after) = hear(&mut listener, &sound).await;
            println!("{after:.1?} early: {early} | {words}");
            assert_eq!(is_whole(&words), whole, "{words}");
            // A little more than the usual silence, but never the time to recognize it all again.
            assert!(
                after < segment::END_SILENCE + Duration::from_millis(500),
                "{after:?}: {words}"
            );
        }
    }

    #[test]
    fn waits_longer_if_the_sentence_goes_on() {
        for words in ["Yes.", "No.", "What does it cost?", "Let's do Monday."] {
            assert!(is_whole(words), "{words}");
        }
        for words in [
            "",
            "Yes, but.",
            "It's really slight. So",
            "Monday, um.",
            "And what about the",
        ] {
            assert!(!is_whole(words), "{words}");
        }
    }

    #[test]
    fn tells_an_echo_from_an_answer() {
        let spoken = "May I ping you at any time, or only during certain hours?";
        assert!(is_echo("Only during certain hours.", spoken));
        assert!(!is_echo("Only during the day.", spoken));
        assert!(is_echo("only during cert", spoken), "cut off at the end");
        assert!(!is_echo("our", spoken), "the end of a word");
        assert!(!is_echo("Stop.", spoken));
    }
}
