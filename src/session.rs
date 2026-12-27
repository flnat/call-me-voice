//! The whole course of one question: ring, talk, ask in writing, ring again.
//! The helper does the talking. The agent's commands reach the call through a socket.

use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serenity::all::{Context, MessageId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, sleep_until, timeout, Instant};

use crate::call::{abandoned, decision_note, Call, Heard, Room, Spoken};
use crate::choice::{Choice, Click};
use crate::clock;
use crate::helper::{Helper, Wish, WENT_ON};
use crate::system::{folder, log, Result};

/// How long a question stays open at most.
const LIMIT: Duration = Duration::from_secs(24 * 60 * 60);
/// Claude Code stops a background command after two hours, so `wait` gives up a bit earlier.
const WAIT_LIMIT: Duration = Duration::from_secs(110 * 60);
/// How long the owner waits in the call for the agent to answer a question.
const AGENT_LIMIT: Duration = Duration::from_secs(45);
/// After so many silences in a row the owner is not really there.
const MAX_SILENCES: usize = 3;
/// Starting usually takes a few seconds.
const START_LIMIT: Duration = Duration::from_secs(60);
/// How long to wait before trying again to reach Discord, for example after the computer has slept.
const RETRY_AFTER: Duration = Duration::from_secs(15);

/// Between the parts of a request on the socket, and at its end.
const SEPARATOR: char = '\0';
const END: u8 = 4;
/// Sent back once the agent has the answer.
const RECEIVED: u8 = 6;

pub fn socket() -> PathBuf {
    folder().join("call-me-voice.sock")
}

/// Locked as long as there is a call.
fn lock_file() -> PathBuf {
    folder().join("call-me-voice.lock")
}

/// Has everything in it that is said, so nobody else on this computer may read it.
fn log_file() -> PathBuf {
    folder().join("call-me-voice.log")
}

/// Starts the call as a process of its own, so that it outlives the agent's command.
pub async fn start(args: &[String]) -> Result<()> {
    let lock = std::fs::File::create(lock_file())?;
    if lock.try_lock().is_err() {
        return Err(
            "there is a call already. If it is not yours, do not use wait, tell or end: they belong \
            to the agent that started it. Ask your owner in the chat instead"
                .into(),
        );
    }
    let _ = std::fs::remove_file(socket()); // Left over from a call that crashed.
    let _ = std::fs::remove_file(log_file());
    let log = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(log_file())?;
    let mut call = Command::new(std::env::current_exe()?)
        .arg("hold")
        .args(args)
        // The lock lasts until the call ends, however it ends, because the call holds the file open.
        .stdin(lock)
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()?;
    let ready = async {
        while UnixStream::connect(socket()).await.is_err() {
            sleep(Duration::from_millis(200)).await;
        }
    };
    tokio::select! {
        () = ready => {
            println!("[ringing, log: {}]", log_file().display());
            Ok(())
        }
        _ = call.wait() => Err(std::fs::read_to_string(log_file())?.trim().into()),
        () = sleep(START_LIMIT) => {
            call.kill().await?;
            Err("the call did not start in time".into())
        }
    }
}

/// Sends a command of the agent to the call and prints the answer.
pub async fn request(parts: &[&str]) -> Result<()> {
    let mut call = UnixStream::connect(socket())
        .await
        .map_err(|why| format!("there is no call ({why})"))?;
    let mut request = parts.join(&SEPARATOR.to_string()).into_bytes();
    request.push(END);
    call.write_all(&request).await?;
    let mut answer = String::new();
    let Ok(read) = timeout(WAIT_LIMIT, call.read_to_string(&mut answer)).await else {
        println!("[nothing yet, go on with the command \"wait\"]");
        return Ok(());
    };
    read?;
    if answer.is_empty() {
        return Err("the call broke off".into());
    }
    println!("{answer}");
    let _ = call.write_all(&[RECEIVED]).await;
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
enum Request {
    /// For the result, or a question of the owner.
    Wait,
    /// The answer to a question of the owner. Then waits as well.
    Tell(String),
    /// Closes the question, with the decision if there is one.
    End(String),
}

fn parse(request: &str) -> Option<Request> {
    match request.split(SEPARATOR).collect::<Vec<_>>()[..] {
        ["wait"] => Some(Request::Wait),
        ["tell", text] => Some(Request::Tell(text.to_owned())),
        ["end", decision] => Some(Request::End(decision.to_owned())),
        _ => None,
    }
}

/// An agent that waits for the answer to its command.
struct Agent {
    stream: UnixStream,
    request: Request,
}

impl Agent {
    /// The next one with a command that makes sense.
    async fn next(listener: &UnixListener) -> Result<Self> {
        loop {
            let (mut stream, _) = listener.accept().await?;
            let mut bytes = Vec::new();
            let read = async {
                while bytes.last() != Some(&END) && stream.read_buf(&mut bytes).await? > 0 {}
                std::io::Result::Ok(())
            };
            let _ = timeout(Duration::from_secs(5), read).await;
            if bytes.pop() != Some(END) {
                continue; // Only looked whether there is a call.
            }
            match String::from_utf8(bytes).ok().as_deref().and_then(parse) {
                Some(request) => return Ok(Self { stream, request }),
                None => {
                    let _ = stream.write_all(b"[not understood]").await;
                }
            }
        }
    }

    /// Returns once its command has been stopped.
    async fn gone(&mut self) {
        while matches!(self.stream.read(&mut [0]).await, Ok(1..)) {}
    }

    /// Returns whether the answer has arrived. An agent that stopped waiting must not end the call.
    async fn reply(mut self, answer: &str) -> bool {
        let deliver = async {
            self.stream.write_all(answer.as_bytes()).await?;
            self.stream.shutdown().await?;
            self.stream.read_u8().await
        };
        matches!(timeout(Duration::from_secs(5), deliver).await, Ok(Ok(RECEIVED)))
    }
}

/// Gives the questions of the owner to the agent that waits, if there is one.
async fn pass_on(questions: &mut Vec<String>, waiting: &mut Option<Agent>) {
    if questions.is_empty() {
        return;
    }
    let Some(agent) = waiting.take() else { return };
    let all = questions.join(" And: ");
    if agent
        .reply(&format!("[the owner asks, answer at once with \"tell\":] {all}"))
        .await
    {
        questions.clear();
    }
}

/// Why the owner and the helper stopped talking.
enum Talk {
    /// With the result for the agent.
    Ended(String),
    /// The agent closed the question.
    Closed,
    /// The owner did not come, or left and did not come back.
    Abandoned,
}

enum Writing {
    Answered(String),
    Closed,
    TalkNow,
    RingAgain,
}

pub struct Session {
    listener: UnixListener,
    ctx: Context,
    room: Room,
    call: Call,
    choice: Arc<Choice>,
    clicks: mpsc::UnboundedReceiver<Click>,
    briefing: String,
    /// What has been said, line by line.
    talk: Vec<String>,
    /// The agent that waits for the result.
    waiting: Option<Agent>,
    /// Questions of the owner that no agent has fetched yet.
    questions: Vec<String>,
    /// Until when the agent has time to answer it.
    agent_limit: Option<Instant>,
    until: SystemTime,
}

impl Session {
    pub async fn run(
        ctx: Context,
        room: Room,
        mut call: Call,
        ping: String,
        briefing: String,
        choice: Arc<Choice>,
        clicks: mpsc::UnboundedReceiver<Click>,
    ) -> Result<()> {
        call.ring(&ping).await?;
        let mut session = Self {
            listener: UnixListener::bind(socket())?,
            ctx,
            room,
            call,
            choice,
            clicks,
            briefing,
            talk: Vec::new(),
            waiting: None,
            questions: Vec::new(),
            agent_limit: None,
            until: SystemTime::now() + LIMIT,
        };
        let result = session.go_on(&ping).await;
        session.call.clean_up();
        result
    }

    async fn go_on(&mut self, ping: &str) -> Result<()> {
        loop {
            log("waiting in the voice channel");
            let talk = self.talk().await;
            self.call.leave().await;
            match talk {
                Ok(Talk::Ended(result)) => return self.deliver(&result).await,
                Ok(Talk::Closed) => return Ok(()),
                Ok(Talk::Abandoned) => log("the owner is not there"),
                Err(why) => log(&format!("the talk failed: {why}")),
            }
            // Until the bot is in the voice channel again.
            loop {
                let back = match self.ask_in_writing().await? {
                    Writing::Answered(words) => {
                        return self.deliver(&format!("[answered in writing:] {words}")).await;
                    }
                    Writing::Closed => return Ok(()),
                    Writing::TalkNow => self.call.arrive().await,
                    Writing::RingAgain => self.call.ring(ping).await,
                };
                let Err(why) = back else { break };
                log(&format!("no way into the voice channel: {why}"));
                self.call.leave().await;
            }
        }
    }

    /// Passes everything between the owner, the helper and the agent.
    async fn talk(&mut self) -> Result<Talk> {
        // Started now, so that it is ready when the owner comes.
        let folder = self.call.helper_folder();
        let mut helper = Helper::start(&folder, &self.briefing, &self.talk)?;
        let mut present = self.call.present();
        present.mark_changed(); // The owner may be there already.
        let abandoned = abandoned(present.clone());
        tokio::pin!(abandoned);
        let (mut here, mut silences) = (false, 0);
        self.agent_limit = None;
        // Goes in front of the next words of the owner.
        let mut note = String::new();
        loop {
            let mut from_owner = false;
            let words = tokio::select! {
                () = &mut abandoned => return Ok(Talk::Abandoned),
                changed = present.changed() => {
                    changed?;
                    let was_here = std::mem::replace(&mut here, *present.borrow_and_update());
                    if !here || was_here {
                        continue;
                    }
                    sleep(Duration::from_secs(1)).await; // Their sound needs a moment to connect.
                    if self.talk.is_empty() {
                        "[the owner has joined the call. Greet them and ask the question.]".to_owned()
                    } else {
                        std::mem::take(&mut note) + "[the owner is back in the call. Go on where you stopped.]"
                    }
                }
                event = self.call.listen(), if here => match event? {
                    Heard::Owner(said) => {
                        let words = self.call.listener.words(said).await?;
                        if words.is_empty() {
                            continue;
                        }
                        silences = 0;
                        from_owner = true;
                        self.talk.push(format!("Owner: {words}"));
                        std::mem::take(&mut note) + &words
                    }
                    Heard::Silence => {
                        silences += 1;
                        if silences == MAX_SILENCES {
                            return Ok(Talk::Abandoned);
                        }
                        "[the owner has said nothing for a minute]".to_owned()
                    }
                    Heard::Deaf => {
                        self.call.rejoin().await?;
                        self.call.say("Sorry, I could not hear you, so I joined again. What did you say?").await?;
                        continue;
                    }
                },
                agent = Agent::next(&self.listener) => {
                    let agent = agent?;
                    match agent.request.clone() {
                        Request::End(decision) => {
                            if here {
                                self.call.say("This question is settled, so I'm leaving. Bye!").await?;
                            }
                            if !decision.is_empty() {
                                self.call.write_decision(&decision).await;
                            }
                            self.close(agent).await;
                            return Ok(Talk::Closed);
                        }
                        request => {
                            self.attend(agent).await;
                            let Request::Tell(text) = request else { continue };
                            let answer = format!("[the agent answers:] {text}");
                            if !here {
                                note += &format!("{answer} "); // For when the owner is back.
                                continue;
                            }
                            answer
                        }
                    }
                }
                () = gone(&mut self.waiting) => continue,
                () = sleep_until(self.agent_limit.unwrap_or_else(Instant::now)), if self.agent_limit.is_some() => {
                    self.agent_limit = None;
                    "[the agent has not answered yet. Offer to go on without it, or to stop here and get \
                        the answer in writing.]".to_owned()
                }
            };
            match self.turn(&mut helper, words, from_owner, &mut note).await? {
                // The agent has the question already.
                None | Some(Wish::Ask(_)) => {}
                Some(Wish::Decision(decision)) => {
                    self.call.write_decision(&decision).await;
                    return Ok(Talk::Ended(format!("[decided in the call:] {decision}")));
                }
                Some(Wish::NoDecision(why)) => {
                    return Ok(Talk::Ended(format!(
                        "[no decision, the owner ended the call:] {why}"
                    )));
                }
            }
        }
    }

    /// One answer of the helper. A goodbye only counts if the owner spoke last and has heard all of it.
    async fn turn(
        &mut self,
        helper: &mut Helper,
        mut words: String,
        mut from_owner: bool,
        note: &mut String,
    ) -> Result<Option<Wish>> {
        loop {
            let (out, sentences) = mpsc::unbounded_channel();
            let (begins, begun) = oneshot::channel();
            let (waiting, questions, limit) = (&mut self.waiting, &mut self.questions, &mut self.agent_limit);
            let think = async {
                let wish = helper.answer(&words, out).await;
                // The agent gets a question at once, while the helper is still speaking. Not if the
                // owner went on, because then the helper asks again, and maybe something else.
                if let (Ok(Some(Wish::Ask(asked))), Ok(())) = (&wish, begun.await) {
                    log(&format!("question for the agent: {asked}"));
                    *limit = Some(Instant::now() + AGENT_LIMIT);
                    questions.push(asked.clone());
                    pass_on(questions, waiting).await;
                }
                wish
            };
            let (wish, spoken) = tokio::join!(think, self.call.speak_and_tell(sentences, begins));
            let wish = match wish {
                Ok(wish) => wish,
                Err(why) => {
                    self.call
                        .say("Sorry, something went wrong on my side. I'll write to you instead.")
                        .await?;
                    return Err(why);
                }
            };
            match spoken? {
                Spoken::All(text) => {
                    self.talk.push(format!("Helper: {text}"));
                    if !matches!(wish, Some(Wish::Decision(_) | Wish::NoDecision(_))) {
                        return Ok(wish);
                    }
                    let more = self.call.listener.went_on().await?;
                    if !more.is_empty() {
                        from_owner = true;
                        self.talk.push(format!("Owner: {more}"));
                        words = format!(
                            "[you said goodbye, but the owner went on. Nothing is noted yet:] {more}"
                        );
                    } else if !from_owner {
                        log("a goodbye without a word of the owner does not count");
                        words =
                            "[you said goodbye, but the owner could not react yet. Nothing is noted. Ask \
                            them whether the decision is right.]"
                                .to_owned();
                    } else {
                        return Ok(wish);
                    }
                }
                Spoken::Interrupted(text) => {
                    self.talk.push(format!("Helper: {text} [interrupted]"));
                    *note = format!("[the owner interrupted you, they heard only: \"{text}\"] ");
                    return Ok(None);
                }
                Spoken::WentOn(more) => {
                    from_owner = true;
                    self.talk.push(format!("Owner: {more}"));
                    words = format!("{WENT_ON} {more}");
                }
            }
        }
    }

    /// Lets an agent wait, or gives it the questions of the owner at once.
    async fn attend(&mut self, agent: Agent) {
        if let Request::Tell(text) = &agent.request {
            self.talk.push(format!("Agent: {text}"));
            // The owner may have asked something else in the meantime.
            let limit = Instant::now() + AGENT_LIMIT;
            self.agent_limit = (!self.questions.is_empty()).then_some(limit);
        }
        if let Some(old) = self.waiting.replace(agent) {
            old.reply("[another command waits now]").await;
        }
        pass_on(&mut self.questions, &mut self.waiting).await;
    }

    async fn close(&mut self, agent: Agent) {
        for agent in self.waiting.take().into_iter().chain([agent]) {
            agent.reply("[question closed]").await;
        }
    }

    /// Posts the question with buttons and waits for what the owner or the agent does.
    async fn ask_in_writing(&mut self) -> Result<Writing> {
        let quiet = !clock::may_ping().await?;
        let message = loop {
            match self.choice.post(&self.ctx, self.room, quiet).await {
                Ok(message) => break message,
                Err(why) if SystemTime::now() >= self.until => return Err(why),
                Err(why) => log(&format!("the question is not in the text channel yet: {why}")),
            }
            sleep(RETRY_AFTER).await;
        };
        log("the options are in the text channel");
        let mut ring_at = None;
        loop {
            tokio::select! {
                click = self.clicks.recv() => match click.ok_or("the buttons are gone")? {
                    Click::Answer(words) => return Ok(Writing::Answered(words)),
                    Click::Talk => {
                        log("the owner wants to talk now");
                        return Ok(Writing::TalkNow);
                    }
                    Click::RingAt(at) => {
                        let wait = at.duration_since(SystemTime::now()).unwrap_or_default();
                        log(&format!("ringing again in {} minutes", wait.as_secs().div_ceil(60)));
                        ring_at = Some(at);
                    }
                },
                agent = Agent::next(&self.listener) => {
                    let agent = agent?;
                    let Request::End(decision) = &agent.request else {
                        self.attend(agent).await;
                        continue;
                    };
                    let why = match decision.as_str() {
                        "" => "This question is closed.".to_owned(),
                        decision => decision_note(decision),
                    };
                    self.take_buttons(message, &why).await;
                    self.close(agent).await;
                    return Ok(Writing::Closed);
                }
                () = gone(&mut self.waiting) => {}
                // Looks at the clock now and then, because a long sleep stands still while the computer sleeps.
                () = sleep(Duration::from_secs(5)) => {
                    let now = SystemTime::now();
                    if now >= self.until {
                        let why = "I have stopped waiting here. Please answer in our chat.";
                        self.take_buttons(message, why).await;
                        log("no answer in writing either");
                        if let Some(agent) = self.waiting.take() {
                            agent.reply("[the owner did not answer for a day, the question is closed]").await;
                        }
                        return Ok(Writing::Closed);
                    }
                    if ring_at.is_some_and(|at| now >= at) {
                        if clock::may_ping().await? {
                            // Without a network, for example right after the computer has slept, try again soon.
                            if self.take_buttons(message, "I'm ringing you again now.").await {
                                return Ok(Writing::RingAgain);
                            }
                            ring_at = Some(now + RETRY_AFTER);
                        } else {
                            ring_at = Some(clock::ring_at(0).await?.0); // It slept for too long.
                        }
                    }
                }
            }
        }
    }

    /// Closes the message with the buttons. Returns whether that worked.
    async fn take_buttons(&self, message: MessageId, why: &str) -> bool {
        let closed = self.choice.close(&self.ctx, self.room, message, why).await;
        if let Err(why) = &closed {
            log(&format!("the buttons are still there: {why}"));
        }
        closed.is_ok()
    }

    /// Gives the result to the agent, or keeps it until one has received it.
    async fn deliver(&mut self, result: &str) -> Result<()> {
        log(result);
        let talk = match self.talk[..] {
            [] => String::new(),
            _ => format!("\n\nThe whole talk:\n{}", self.talk.join("\n")),
        };
        let result = format!("{result}{talk}");
        let handing_over = async {
            loop {
                let agent = match self.waiting.take() {
                    Some(agent) => agent,
                    None => Agent::next(&self.listener).await?,
                };
                if agent.reply(&result).await {
                    return Ok(());
                }
                log("the agent did not get the result, waiting for the next command");
            }
        };
        // After a day it only stays in the log.
        timeout(LIMIT, handing_over).await.unwrap_or(Ok(()))
    }
}

/// Returns once the command of the waiting agent has been stopped. Never if there is none.
async fn gone(waiting: &mut Option<Agent>) {
    match waiting {
        Some(agent) => agent.gone().await,
        None => std::future::pending().await,
    }
    log("the agent stopped waiting");
    *waiting = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn understands_the_commands() {
        assert_eq!(parse("wait"), Some(Request::Wait));
        assert_eq!(parse("tell\0Forty."), Some(Request::Tell("Forty.".into())));
        assert_eq!(parse("end\0"), Some(Request::End(String::new())));
        assert_eq!(parse("tell"), None);
        assert_eq!(parse(""), None);
    }

    /// A listener, and a command of an agent that has arrived there.
    async fn command(name: &str, request: &str) -> (UnixStream, Agent) {
        let path = std::env::temp_dir().join(format!("call-me-{name}-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let mut command = UnixStream::connect(&path).await.unwrap();
        command
            .write_all(format!("{request}\x04").as_bytes())
            .await
            .unwrap();
        let agent = Agent::next(&listener).await.unwrap();
        std::fs::remove_file(&path).unwrap();
        (command, agent)
    }

    #[tokio::test]
    async fn keeps_a_question_until_an_agent_has_received_it() {
        let mut questions = vec!["How long?".to_owned(), "How much?".to_owned()];
        pass_on(&mut questions, &mut None).await;
        assert_eq!(questions.len(), 2, "nobody is there");

        let (stopped, agent) = command("stopped", "wait").await;
        drop(stopped);
        pass_on(&mut questions, &mut Some(agent)).await;
        assert_eq!(questions.len(), 2, "the agent has stopped");

        let (mut there, agent) = command("there", "wait").await;
        let receive = async {
            let mut answer = String::new();
            there.read_to_string(&mut answer).await.unwrap();
            there.write_all(&[RECEIVED]).await.unwrap();
            answer
        };
        let mut waiting = Some(agent);
        let (answer, ()) = tokio::join!(receive, pass_on(&mut questions, &mut waiting));
        assert!(answer.ends_with("How long? And: How much?"), "{answer}");
        assert!(questions.is_empty());
    }

    #[tokio::test]
    async fn the_lock_lasts_as_long_as_the_process() {
        let path = std::env::temp_dir().join(format!("call-me-test-{}.lock", std::process::id()));
        let lock = std::fs::File::create(&path).unwrap();
        lock.try_lock().unwrap();
        let mut call = Command::new("sleep").arg("5").stdin(lock).spawn().unwrap();
        let second = std::fs::File::create(&path).unwrap();
        assert!(second.try_lock().is_err(), "the call is running");
        call.kill().await.unwrap();
        assert!(second.try_lock().is_ok(), "the call is over");
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn notices_an_agent_that_stopped_waiting() {
        let path = std::env::temp_dir().join(format!("call-me-test-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        drop(UnixStream::connect(&path).await.unwrap()); // Must not count as a command.
        let mut command = UnixStream::connect(&path).await.unwrap();
        command.write_all(b"wait\x04").await.unwrap();
        let mut waiting = Some(Agent::next(&listener).await.unwrap());
        std::fs::remove_file(&path).unwrap();
        let moment = Duration::from_millis(100);
        assert!(timeout(moment, gone(&mut waiting)).await.is_err(), "still there");
        assert!(waiting.is_some());
        drop(command);
        assert!(timeout(moment, gone(&mut waiting)).await.is_ok());
        assert!(waiting.is_none());
    }
}
