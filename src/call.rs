//! One call: ping the owner, wait for them, talk in turns, write down the decision.

use std::path::PathBuf;
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;

use serenity::all::{ChannelId, Context, GuildId, UserId};
use serenity::async_trait;
use songbird::input::File;
use songbird::{CoreEvent, Event, EventContext, Songbird, TrackEvent};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{sleep, timeout, Instant};

use crate::ears::Ears;
use crate::hearing::Hearing;
use crate::helper::Helper;
use crate::mac::{log, Result};
use crate::segment;
use crate::voice::Voice;

/// songbird sometimes hears nothing after a join (its issue 310); joining again helps.
const REJOIN_AFTER: Duration = Duration::from_secs(20);
const MAX_REJOINS: usize = 3;
/// How long to wait for an answer before the helper asks whether the owner is still there.
const SILENCE: Duration = Duration::from_secs(60);
/// How long to wait in the channel for an owner who is not there.
const ABSENCE: Duration = Duration::from_secs(10 * 60);
/// The helper usually answers sooner. If not, say so, instead of leaving a dead line.
const FILLER_AFTER: Duration = Duration::from_millis(2500);
const FILLERS: [&str; 4] = [
    "Let me think.",
    "One second.",
    "Okay, let me see.",
    "Hm, give me a moment.",
];

#[derive(Clone, Copy)]
pub struct Room {
    pub guild: GuildId,
    pub voice: ChannelId,
    pub text: ChannelId,
    pub owner: UserId,
}

pub struct Call {
    ctx: Context,
    calls: Arc<Songbird>,
    room: Room,
    ears: Ears,
    voice: Voice,
    hearing: Hearing,
    scratch: PathBuf,
    present: watch::Receiver<bool>,
    heard: mpsc::UnboundedReceiver<Vec<i16>>,
    /// Since when nobody has said anything.
    quiet_since: Instant,
    rejoins: usize,
    /// Counts the turns, to take another filler each time.
    turns: usize,
    /// Set if the owner made a sound before the bot had finished saying this. It may be an echo.
    overlapped: Option<String>,
}

pub enum Heard {
    /// The owner has said something.
    Sound(Vec<i16>),
    /// Nothing for a while.
    Silence,
    /// Not a single sound since joining, see `REJOIN_AFTER`.
    Deaf,
}

/// How speaking went.
pub enum Spoken {
    All(String),
    /// Up to the sentence in which the owner interrupted.
    Interrupted(String),
    /// Nothing was spoken, because the owner went on and said this.
    WentOn(String),
}

impl Call {
    /// Gets everything ready, without joining yet.
    pub async fn prepare(
        ctx: Context,
        calls: Arc<Songbird>,
        room: Room,
        present: watch::Receiver<bool>,
    ) -> Result<Self> {
        let scratch = std::env::temp_dir().join("call-me-voice");
        let _ = std::fs::remove_dir_all(&scratch); // Left over from a call that crashed.
        std::fs::create_dir_all(&scratch)?;
        let (ears, heard) = Ears::new(room.owner);
        let call = Self {
            ctx,
            calls,
            room,
            ears,
            voice: Voice::load()?,
            hearing: Hearing::load()?,
            scratch,
            present,
            heard,
            quiet_since: Instant::now(),
            rejoins: 0,
            turns: 0,
            overlapped: None,
        };
        for (i, text) in FILLERS.iter().enumerate() {
            call.voice.speak_to_file(text, &call.filler(i)).await?;
        }
        // Whatever does not work should show now, and not when the owner is on the line.
        let folder = call.helper_folder();
        let (hearing, helper) = tokio::join!(call.hearing.warm_up(), Helper::check(&folder));
        hearing?;
        helper?;
        Ok(call)
    }

    /// Joins the voice channel and pings the owner.
    pub async fn ring(&mut self, question: &str) -> Result<()> {
        self.arrive().await?;
        let ping = format!(
            "<@{}> {question}\nJoin me in <#{}>.",
            self.room.owner, self.room.voice
        );
        self.write(&ping).await
    }

    /// Joins the voice channel for a new talk, without a ping.
    pub async fn arrive(&mut self) -> Result<()> {
        self.ears.reset();
        self.rejoins = 0;
        self.overlapped = None;
        while self.heard.try_recv().is_ok() {}
        self.join().await
    }

    pub async fn leave(&self) {
        if let Err(why) = self.calls.remove(self.room.guild).await {
            log(&format!("leaving failed: {why}"));
        }
    }

    /// Writes the decision into the text channel. It counts even if that fails.
    pub async fn write_decision(&self, decision: &str) {
        if let Err(why) = self.write(&decision_note(decision)).await {
            log(&format!("the decision is not in the text channel: {why}"));
        }
    }

    async fn write(&self, text: &str) -> Result<()> {
        self.room.text.say(&self.ctx, text).await?;
        Ok(())
    }

    /// Whether the owner is in the voice channel.
    pub fn present(&self) -> watch::Receiver<bool> {
        self.present.clone()
    }

    /// An empty folder for the helper.
    pub fn helper_folder(&self) -> PathBuf {
        self.scratch.join("helper")
    }

    /// Deletes the files of this call.
    pub fn clean_up(&self) {
        let _ = std::fs::remove_dir_all(&self.scratch);
    }

    fn filler(&self, i: usize) -> PathBuf {
        self.scratch.join(format!("filler-{i}.wav"))
    }

    async fn join(&self) -> Result<()> {
        let call = self.calls.get_or_insert(self.room.guild);
        {
            // Some events fire while joining, so listen first.
            let mut call = call.lock().await;
            call.remove_all_global_events();
            call.add_global_event(CoreEvent::SpeakingStateUpdate.into(), self.ears.clone());
            call.add_global_event(CoreEvent::VoiceTick.into(), self.ears.clone());
        }
        self.calls.join(self.room.guild, self.room.voice).await?;
        Ok(())
    }

    /// Leaves and joins again, because songbird hears nothing.
    pub async fn rejoin(&mut self) -> Result<()> {
        log("heard nothing yet, joining again");
        self.rejoins += 1;
        self.leave().await;
        self.join().await
    }

    /// Waits for the owner. Loses nothing if it is stopped before it returns.
    pub async fn listen(&mut self) -> Result<Heard> {
        loop {
            tokio::select! {
                sound = self.heard.recv() => return Ok(Heard::Sound(sound.ok_or("the ears are gone")?)),
                () = sleep(Duration::from_secs(1)) => {}
            }
            let quiet = self.quiet_since.elapsed();
            if !self.ears.heard_anything() && quiet > REJOIN_AFTER && self.rejoins < MAX_REJOINS {
                return Ok(Heard::Deaf);
            }
            if quiet > SILENCE && !self.ears.is_talking() {
                self.quiet_since = Instant::now();
                return Ok(Heard::Silence);
            }
        }
    }

    /// Turns what the owner said into words, with a note if it may be an echo. Empty if it was only noise.
    pub async fn words(&mut self, sound: &[i16]) -> Result<String> {
        let overlapped = self.overlapped.take();
        let words = self.understand(sound, "heard").await?;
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

    /// Whether the owner is really saying something, and not just making a noise.
    async fn is_interruption(&self, spoken: &str) -> bool {
        let words = self.understand(&self.ears.so_far(), "interruption").await;
        words.is_ok_and(|words| !words.is_empty() && !is_echo(&words, spoken))
    }

    /// What the owner is still saying, or has said since they were last heard.
    pub async fn went_on(&mut self) -> Result<String> {
        let mut all = Vec::new();
        while let Some(sound) = self.ears.finish(&mut self.heard).await {
            all.push(self.words(&sound).await?);
        }
        all.retain(|words| !words.is_empty());
        Ok(all.join(" "))
    }

    /// Says something that is already complete.
    pub async fn say(&mut self, text: &str) -> Result<Spoken> {
        let (tx, sentences) = mpsc::unbounded_channel();
        tx.send(text.to_owned())?;
        drop(tx);
        self.speak(sentences).await
    }

    /// Speaks the sentences as they come in, making the next one while the last one plays.
    pub async fn speak(&mut self, mut sentences: mpsc::UnboundedReceiver<String>) -> Result<Spoken> {
        self.turns += 1;
        let (tx, mut ready) = mpsc::channel(8);
        let (voice, scratch, turn) = (self.voice.clone(), self.scratch.clone(), self.turns);
        // Stops by itself once `ready` is gone.
        tokio::spawn(async move {
            let mut i = 0;
            while let Some(sentence) = sentences.recv().await {
                let file = scratch.join(format!("say-{turn}-{i}.wav"));
                let made = voice.speak_to_file(&sentence, &file).await;
                if tx.send(made.map(|_| (sentence, file))).await.is_err() {
                    return;
                }
                i += 1;
            }
        });
        let mut next = match timeout(FILLER_AFTER, ready.recv()).await {
            Ok(next) => next,
            Err(_) => {
                if !self.ears.is_talking() {
                    self.play(self.filler(turn % FILLERS.len()), "").await?;
                }
                ready.recv().await
            }
        };
        // The owner went on in the meantime, so the answer is out of date.
        let more = self.went_on().await?;
        if !more.is_empty() {
            return Ok(Spoken::WentOn(more));
        }
        let mut spoken = String::new();
        while let Some(made) = next {
            let (sentence, file) = made?;
            log(&format!("helper: {sentence}"));
            if !spoken.is_empty() {
                spoken.push(' ');
            }
            spoken.push_str(&sentence);
            let interrupted = self.play(file.clone(), &spoken).await?;
            let _ = std::fs::remove_file(file);
            if interrupted {
                log("helper interrupted");
                return Ok(Spoken::Interrupted(spoken));
            }
            next = ready.recv().await;
        }
        // An "mm-hm" while the bot spoke is no answer.
        while let Ok(sound) = self.heard.try_recv() {
            let seconds = sound.len() as f32 / segment::SAMPLE_RATE as f32;
            log(&format!("ignored {seconds:.1} s of sound while the helper spoke"));
        }
        self.overlapped = self.ears.is_talking().then(|| spoken.clone());
        self.quiet_since = Instant::now();
        log("helper finished");
        Ok(Spoken::All(spoken))
    }

    /// Plays a file. Returns whether the owner interrupted it.
    async fn play(&self, file: PathBuf, spoken: &str) -> Result<bool> {
        let call = self.calls.get(self.room.guild).ok_or("not in the call")?;
        let (tx, mut ended) = oneshot::channel();
        let track = call.lock().await.play_input(File::new(file).into());
        let finished = Finished(Arc::new(SyncMutex::new(Some(tx))));
        for event in [TrackEvent::End, TrackEvent::Error] {
            track.add_event(Event::Track(event), finished.clone())?;
        }
        let started = Instant::now();
        loop {
            // Keeps playing while it checks.
            let check = async {
                sleep(Duration::from_millis(100)).await;
                self.ears.may_be_interrupting() && self.is_interruption(spoken).await
            };
            tokio::select! {
                _ = &mut ended => return Ok(false),
                interrupted = check => if interrupted {
                    let _ = track.stop();
                    return Ok(true);
                }
            }
            if started.elapsed() > Duration::from_secs(60) {
                return Err("the bot's voice did not finish playing".into());
            }
        }
    }
}

/// Ends once the owner has been away for too long, before or during the call.
pub async fn abandoned(present: watch::Receiver<bool>) {
    away(present, ABSENCE).await;
}

async fn away(mut present: watch::Receiver<bool>, limit: Duration) {
    loop {
        // The sender lives as long as the bot. Without it nobody will come any more.
        if present.wait_for(|here| !here).await.is_err() {
            return;
        }
        match timeout(limit, present.wait_for(|here| *here)).await {
            Ok(Ok(_)) => {}
            _ => return,
        }
    }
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

pub fn decision_note(decision: &str) -> String {
    format!("**Decision:** {decision}\nIf I got that wrong, tell me in our chat.")
}

/// Reports once that a track has ended, however it ended.
#[derive(Clone)]
struct Finished(Arc<SyncMutex<Option<oneshot::Sender<()>>>>);

#[async_trait]
impl songbird::EventHandler for Finished {
    async fn act(&self, _: &EventContext<'_>) -> Option<Event> {
        if let Some(done) = self.0.lock().unwrap().take() {
            let _ = done.send(());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waits_again_whenever_the_owner_comes_back() {
        let limit = Duration::from_millis(200);
        let (owner, present) = watch::channel(false);
        let waiting = tokio::spawn(away(present, limit));
        sleep(limit / 2).await;
        owner.send_replace(true);
        sleep(limit * 2).await;
        assert!(!waiting.is_finished(), "the owner is here");
        owner.send_replace(false);
        sleep(limit / 2).await;
        assert!(!waiting.is_finished(), "only just gone");
        timeout(limit * 5, waiting)
            .await
            .expect("gone for too long")
            .unwrap();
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
