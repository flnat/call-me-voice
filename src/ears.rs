//! Hears the owner of the server and nobody else.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serenity::all::UserId;
use serenity::async_trait;
use songbird::{Event, EventContext};
use tokio::sync::mpsc;
use tokio::time::sleep;

use crate::segment::{is_loud, Segmenter, Utterance};

/// Half a second of sound may be an interruption. Less is a cough or an "mm-hm".
const INTERRUPTION_TICKS: usize = 25;
/// Gaps between words do not start the count again.
const WORD_GAP_TICKS: usize = 15;

pub enum Speech {
    Ended(Utterance),
    /// This may have been all, or not.
    Paused(Utterance),
}

#[derive(Clone)]
pub struct Ears {
    owner: UserId,
    speakers: Arc<Mutex<HashMap<u32, UserId>>>,
    segmenter: Arc<Mutex<Segmenter>>,
    run: Arc<Run>,
    heard_anything: Arc<AtomicBool>,
    utterances: mpsc::UnboundedSender<Utterance>,
}

/// Counts how long the owner has been talking without a real pause.
#[derive(Default)]
struct Run {
    spoken: AtomicUsize,
    silent: AtomicUsize,
}

impl Run {
    fn tick(&self, sound: bool) {
        if sound {
            self.spoken.fetch_add(1, Relaxed);
            self.silent.store(0, Relaxed);
        } else if self.silent.fetch_add(1, Relaxed) + 1 >= WORD_GAP_TICKS {
            self.spoken.store(0, Relaxed);
        }
    }
}

impl Ears {
    pub fn new(owner: UserId) -> (Self, mpsc::UnboundedReceiver<Utterance>) {
        let (utterances, heard) = mpsc::unbounded_channel();
        let ears = Self {
            owner,
            speakers: Arc::default(),
            segmenter: Arc::default(),
            run: Arc::default(),
            heard_anything: Arc::default(),
            utterances,
        };
        (ears, heard)
    }

    /// Takes 20 ms of the owner's sound, or `None` if nothing came.
    pub fn tick(&self, sound: Option<&[i16]>) {
        self.run.tick(sound.is_some_and(is_loud));
        if let Some(utterance) = self.segmenter.lock().unwrap().tick(sound) {
            let _ = self.utterances.send(utterance);
        }
    }

    /// Forgets everything, for a new start in the channel.
    pub fn reset(&self) {
        *self.segmenter.lock().unwrap() = Segmenter::default();
        self.run.spoken.store(0, Relaxed);
        self.run.silent.store(0, Relaxed);
        self.heard_anything.store(false, Relaxed);
    }

    /// Only a hint: whether it has words in it is for the speech recognition to say.
    pub fn may_be_interrupting(&self) -> bool {
        self.run.spoken.load(Relaxed) >= INTERRUPTION_TICKS
    }

    /// In the middle of an utterance, pauses to think included.
    pub fn is_talking(&self) -> bool {
        self.segmenter.lock().unwrap().is_open()
    }

    /// Waits for the end of an utterance that has begun, or a pause in it. Returns nothing if the owner
    /// is silent, or if it was only a click: those end without ever being sent.
    pub async fn finish(&self, heard: &mut mpsc::UnboundedReceiver<Utterance>) -> Option<Speech> {
        loop {
            let talking = self.is_talking(); // First, because the utterance is sent before it ends.
            if let Ok(utterance) = heard.try_recv() {
                return Some(Speech::Ended(utterance));
            }
            if !talking {
                return None;
            }
            if let Some(so_far) = self.segmenter.lock().unwrap().pause() {
                return Some(Speech::Paused(so_far));
            }
            sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits for a pause in which the owner may have finished. Returns the utterance so far.
    pub async fn pause(&self) -> Utterance {
        loop {
            if let Some(so_far) = self.segmenter.lock().unwrap().pause() {
                return so_far;
            }
            sleep(Duration::from_millis(20)).await;
        }
    }

    /// Ends the utterance at the pause with this mark, unless the owner has gone on since then.
    pub fn cut(&self, mark: usize) -> bool {
        self.segmenter.lock().unwrap().cut(mark)
    }

    /// Keeps only the words of this part of the utterance.
    pub fn settle(&self, so_far: &Utterance, words: &str) {
        self.segmenter.lock().unwrap().settle(so_far, words);
    }

    /// The current utterance as far as it has come.
    pub fn so_far(&self) -> Vec<i16> {
        self.segmenter.lock().unwrap().so_far().to_vec()
    }

    pub fn heard_anything(&self) -> bool {
        self.heard_anything.load(Relaxed)
    }
}

#[async_trait]
impl songbird::EventHandler for Ears {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        match ctx {
            EventContext::SpeakingStateUpdate(s) => {
                if let Some(user) = s.user_id {
                    self.speakers.lock().unwrap().insert(s.ssrc, UserId::new(user.0));
                }
            }
            EventContext::VoiceTick(tick) => {
                let sound = {
                    let speakers = self.speakers.lock().unwrap();
                    tick.speaking
                        .iter()
                        .find(|(ssrc, _)| speakers.get(ssrc) == Some(&self.owner))
                        .and_then(|(_, data)| data.decoded_voice.as_deref())
                };
                if sound.is_some() {
                    self.heard_anything.store(true, Relaxed);
                }
                self.tick(sound);
            }
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::SAMPLES_PER_TICK;
    use tokio::time::timeout;

    #[tokio::test]
    async fn a_click_does_not_keep_the_agent_waiting() {
        let (ears, mut heard) = Ears::new(UserId::new(1));
        let feed = |loud: usize| {
            for i in 0..loud + 100 {
                let sound = [if i < loud { 3000 } else { 0 }; SAMPLES_PER_TICK];
                if let Some(utterance) = ears.segmenter.lock().unwrap().tick(Some(&sound)) {
                    ears.utterances.send(utterance).unwrap();
                }
            }
        };
        assert!(ears.finish(&mut heard).await.is_none(), "silence");
        ears.segmenter
            .lock()
            .unwrap()
            .tick(Some(&[3000; SAMPLES_PER_TICK]));
        assert!(ears.is_talking());
        let soon = Duration::from_secs(1);
        let (finished, ()) = tokio::join!(timeout(soon, ears.finish(&mut heard)), async { feed(0) });
        assert!(finished.expect("must not wait for the next words").is_none());
        feed(50);
        let finished = ears.finish(&mut heard).await;
        assert!(matches!(finished, Some(Speech::Ended(_))), "real words");
    }

    #[test]
    fn only_real_speech_interrupts() {
        let (ears, _heard) = Ears::new(UserId::new(1));
        let feed = |sound, ticks| (0..ticks).for_each(|_| ears.run.tick(sound));
        feed(true, INTERRUPTION_TICKS - 1);
        feed(false, WORD_GAP_TICKS);
        feed(true, INTERRUPTION_TICKS - 1);
        assert!(!ears.may_be_interrupting(), "two coughs");
        feed(false, WORD_GAP_TICKS - 1);
        feed(true, 1);
        assert!(ears.may_be_interrupting(), "words with a gap between them");
    }
}
