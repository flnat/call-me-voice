//! The helper: a small Claude without any tools that does the talking. It is much faster than the
//! agent, but knows only the agent's briefing and the talk so far.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::timeout;

use crate::settings::settings;
use crate::system::{Result, TOKEN_VARIABLE};

/// An answer takes a second or two. After this long something is wrong.
const PATIENCE: Duration = Duration::from_secs(30);

const RULES: &str = "\
You are in a voice call with the owner of a project. An agent that works for them needs a decision and \
has sent you to talk it through. The owner decides, not you and not the agent.

How to talk:
- One to three short, friendly sentences of plain spoken English. The first one is very short.
- No lists, symbols, formatting, paths or ticket numbers. Everything you write is read out aloud.
- One question at a time. End with a question, unless you say goodbye.
- What the owner says comes from speech recognition and may be wrong, sometimes even a \"no\". If it \
makes no sense, ask again.
- Notes in [brackets] come from the program and not from the owner. Do not read them out.

What you know is the briefing and nothing else. Never guess and never promise work. You have no tools. If \
the owner asks for something that is not in the briefing, say that you will ask the agent, and add a last line:
ASK: <the question for the agent>
The answer comes later as a note. Until then you can go on talking, but do not say goodbye while the owner \
still waits for an answer, even if they have decided. Say that you are waiting for the agent. Only leave \
without the answer if the owner agrees to that.
When the answer has come, tell the owner and ask what it means for the decision. Never say goodbye in the \
same turn, because the owner has to react first.

The decision:
- When the owner has made up their mind, repeat the decision in one sentence and ask whether that is right.
- Only after a clear yes to that question, say goodbye and add a last line:
DECISION: <the decision, with everything the owner wants the agent to know>
- A plain \"yes\" or \"no\" to a yes-or-no question is clear: take it as it is.
- An answer that is unclear is not a yes. A lone \"now\", \"nose\" or \"no but\" may have been a \"no\". Then do \
not ask for yes or no again, because the same may happen again. Name the decision and ask the owner to say \
one of two short phrases that sound different, one to keep it and one to change it, like \"keep Monday\" or \
\"change it\". Neither phrase may contain \"no\", \"not\" or \"don't\". If they say the one to keep it, that is a \
clear yes, unless a note says that it may be an echo.
- A lone \"yes\" to the question with the two phrases is not clear, because it may mean \"yes, I said no\". \
Name the decision and ask whether it is right.
- If it is about real data, secrets, deleting, money or publishing, say that the agent will still ask for a \
written yes.
- If the owner does not want to decide now or wants to stop, accept it, say goodbye and add a last line:
NO DECISION: <what the owner said, and what they want instead>";

/// In front of the owner's words if they went on while the helper was thinking.
pub const WENT_ON: &str =
    "[your last answer was not spoken and nothing in it was done, because the owner went on:]";

/// What the helper wants from the program, besides speaking.
#[derive(Debug, Clone, PartialEq)]
pub enum Wish {
    Ask(String),
    Decision(String),
    NoDecision(String),
}

type MakeWish = fn(String) -> Wish;
const WISHES: [(&str, MakeWish); 3] = [
    ("ASK:", Wish::Ask),
    ("DECISION:", Wish::Decision),
    ("NO DECISION:", Wish::NoDecision),
];

/// Cuts the text into sentences and wishes while it is still being written.
#[derive(Default)]
struct Reader {
    rest: String,
    /// Whether something has come out. The first piece may be only "Great,", so that the owner hears
    /// something sooner.
    begun: bool,
}

#[derive(Debug, PartialEq)]
enum Piece {
    Sentence(String),
    Wish(Wish),
}

impl Reader {
    fn push(&mut self, text: &str) -> Vec<Piece> {
        self.rest.push_str(text);
        let mut pieces = Vec::new();
        while let Some(end) = self.next_end() {
            let rest = self.rest.split_off(end);
            pieces.extend(piece(&std::mem::replace(&mut self.rest, rest)));
            self.begun |= !pieces.is_empty();
        }
        pieces
    }

    fn finish(self) -> Option<Piece> {
        piece(&self.rest)
    }

    /// Where the first piece ends, if all of it is there.
    fn next_end(&self) -> Option<usize> {
        let start = self.rest.trim_start();
        let skipped = self.rest.len() - start.len();
        if start.is_empty() {
            return None;
        }
        let line = start.find('\n').map(|end| skipped + end + 1);
        // A wish is a whole line. Its first letters may be all there is so far.
        if WISHES
            .iter()
            .any(|(word, _)| start.starts_with(word) || word.starts_with(start))
        {
            return line;
        }
        let mut letters = start.char_indices().zip(start.chars().skip(1));
        let sentence = letters.find(|((_, c), next)| {
            (matches!(c, '.' | '?' | '!') || *c == ',' && !self.begun) && next.is_whitespace()
        });
        let sentence = sentence.map(|((at, _), _)| skipped + at + 1);
        sentence.into_iter().chain(line).min()
    }
}

fn piece(text: &str) -> Option<Piece> {
    let text = text.trim();
    for (word, wish) in WISHES {
        if let Some(rest) = text.strip_prefix(word) {
            return Some(Piece::Wish(wish(rest.trim().to_owned())));
        }
    }
    let spoken = text.replace(['*', '#', '`'], "");
    let has_words = spoken.chars().any(char::is_alphanumeric);
    has_words.then_some(Piece::Sentence(spoken))
}

pub struct Helper {
    _process: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
}

impl Helper {
    /// Finds out whether it answers at all, before anybody is pinged.
    pub async fn check(folder: &Path) -> Result<()> {
        let (out, _) = tokio::sync::mpsc::unbounded_channel();
        let test = "[the program tests whether you can answer. Say hello.]";
        Self::start(folder, "Nothing yet.", &[])?
            .answer(test, out)
            .await?;
        Ok(())
    }

    /// Starts it in an empty folder, so that it finds no project there.
    pub fn start(folder: &Path, briefing: &str, talk: &[String]) -> Result<Self> {
        std::fs::create_dir_all(folder)?;
        let mut rules = format!("{RULES}\n\nThe briefing of the agent:\n{briefing}");
        if !talk.is_empty() {
            rules += &format!("\n\nThe talk so far, before it was cut off:\n{}", talk.join("\n"));
        }
        let mut process = Command::new("claude")
            .args([
                "-p",
                "--model",
                &settings().model,
                "--effort",
                "low",
                "--system-prompt",
                &rules,
            ])
            .args(["--input-format", "stream-json", "--output-format", "stream-json"])
            .args([
                "--verbose",
                "--include-partial-messages",
                "--no-session-persistence",
            ])
            // Nothing but talking: no tools, no settings, no hooks, no plugins.
            .args(["--restricted", "--tools", "", "--setting-sources", ""])
            .args(["--strict-mcp-config", "--disable-slash-commands"])
            .current_dir(folder)
            .env_remove(TOKEN_VARIABLE)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|why| format!("the helper needs Claude Code ({why})"))?;
        let (input, output) = (process.stdin.take(), process.stdout.take());
        Ok(Self {
            _process: process,
            input: input.ok_or("no way to talk to the helper")?,
            output: BufReader::new(output.ok_or("no way to hear the helper")?).lines(),
        })
    }

    /// Answers one turn. Every sentence goes out as soon as it is complete.
    pub async fn answer(&mut self, words: &str, sentences: UnboundedSender<String>) -> Result<Option<Wish>> {
        let answer = timeout(PATIENCE, self.write_answer(words, sentences)).await;
        answer.map_err(|_| "the helper takes too long")?
    }

    async fn write_answer(&mut self, words: &str, out: UnboundedSender<String>) -> Result<Option<Wish>> {
        let message = json!({"type": "user", "message": {"role": "user", "content": words}});
        self.input.write_all(format!("{message}\n").as_bytes()).await?;
        self.input.flush().await?;
        let (mut reader, mut wish) = (Reader::default(), None);
        let mut take = |piece| match piece {
            // Nobody listens any more if the owner interrupted. The rest must still be read.
            Piece::Sentence(sentence) => drop(out.send(sentence)),
            Piece::Wish(new) => wish = Some(new),
        };
        while let Some(line) = self.output.next_line().await? {
            let event: Value = serde_json::from_str(&line)?;
            if let Some(text) = event["event"]["delta"]["text"].as_str() {
                reader.push(text).into_iter().for_each(&mut take);
            }
            if event["type"] == "result" {
                if event["is_error"] == true {
                    return Err(format!("the helper failed: {}", event["result"]).into());
                }
                reader.finish().into_iter().for_each(take);
                return Ok(wish);
            }
        }
        Err("the helper has stopped".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn read(chunks: &[&str]) -> Vec<Piece> {
        let mut reader = Reader::default();
        let mut pieces: Vec<_> = chunks.iter().flat_map(|chunk| reader.push(chunk)).collect();
        pieces.extend(reader.finish());
        pieces
    }

    fn sentence(text: &str) -> Piece {
        Piece::Sentence(text.into())
    }

    #[test]
    fn speaks_a_sentence_as_soon_as_it_is_complete() {
        let mut reader = Reader::default();
        assert_eq!(reader.push("Hi! Use version 1."), [sentence("Hi!")]);
        assert_eq!(reader.push("13 tod"), []);
        assert_eq!(
            reader.push("ay.\nOr **wait**? Your"),
            [sentence("Use version 1.13 today."), sentence("Or wait?")]
        );
        assert_eq!(reader.finish(), Some(sentence("Your")));
        assert_eq!(read(&[" \n", "- \n"]), []);
    }

    #[test]
    fn begins_with_the_first_words() {
        assert_eq!(
            read(&["Great, that's Monday, then. So, bye!"]),
            [
                sentence("Great,"),
                sentence("that's Monday, then."),
                sentence("So, bye!")
            ]
        );
        let decision = Piece::Wish(Wish::Decision("Monday, not today.".into()));
        assert_eq!(read(&["DECISION: Monday, not today."]), [decision]);
    }

    #[test]
    fn never_speaks_a_wish() {
        let decision = Piece::Wish(Wish::Decision("Monday. Not today.".into()));
        let whole = "Great, bye!\n\nDECISION: Monday. Not today.";
        assert_eq!(read(&[whole]), [sentence("Great,"), sentence("bye!"), decision]);
        let letters: Vec<_> = whole.split("").collect();
        assert_eq!(read(&letters), read(&[whole]), "letter by letter");
        let no = Piece::Wish(Wish::NoDecision("later".into()));
        assert_eq!(read(&["Okay. NO", " DECISION: later\n"]), [sentence("Okay."), no]);
        assert_eq!(
            read(&["No", " problem. ", "A"]),
            [sentence("No problem."), sentence("A")]
        );
    }

    /// Uses the real helper, so it needs Claude Code and costs a little.
    #[tokio::test]
    #[ignore = "asks Claude"]
    async fn decides_only_after_a_clear_yes() {
        let folder = std::env::temp_dir().join(format!("call-me-helper-{}", std::process::id()));
        let briefing = "Paint the garden shed today or on Monday? Today is quicker, but rain is forecast \
            tonight and the paint needs six hours to dry. I recommend Monday.";
        let mut helper = Helper::start(&folder, briefing, &[]).unwrap();
        let mut said = async |words: &str| {
            let (out, mut sentences) = mpsc::unbounded_channel();
            let started = std::time::Instant::now();
            let first = async {
                let first = sentences.recv().await;
                (first, started.elapsed().as_secs_f32())
            };
            let (wish, (first, seconds)) = tokio::join!(helper.answer(words, out), first);
            let mut all = first.unwrap_or_default();
            while let Some(more) = sentences.recv().await {
                all = format!("{all} {more}");
            }
            println!("{seconds:.1} s | {words}\n   -> {all} {wish:?}");
            wish.unwrap()
        };
        let hello = "[the owner has joined the call. Greet them and ask the question.]";
        assert_eq!(said(hello).await, None);
        assert!(matches!(
            said("Um, and what does the paint cost?").await,
            Some(Wish::Ask(_))
        ));
        let more = said(&format!("{WENT_ON} And does it smell?")).await;
        let Some(Wish::Ask(both)) = more else {
            panic!("must ask again: {more:?}")
        };
        let both = both.to_lowercase();
        assert!(both.contains("cost") || both.contains("price"), "{both}");
        assert!(both.contains("smell"), "{both}");
        assert_eq!(said("Okay so let's, let's do Monday then.").await, None);
        assert_eq!(
            said("Yes, correct.").await,
            None,
            "the owner still waits for the answers"
        );
        assert_eq!(
            said("[the agent answers:] Forty euros, and it does not smell.").await,
            None
        );
        assert_eq!(
            said("Oh, that's a lot. Then rather today after all.").await,
            None,
            "a new decision"
        );
        assert_eq!(said("Well, the sofa.").await, None, "that was no yes");
        let wish = said("Yes, today, that's right.").await;
        assert!(matches!(wish, Some(Wish::Decision(d)) if d.to_lowercase().contains("today")));
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// With 34 computer voices, every fifth lone "No." arrived as another word. That must neither decide
    /// anything nor lead to the same question again. A clear "No." is no reason to doubt.
    #[tokio::test]
    #[ignore = "asks Claude"]
    async fn a_misheard_no_decides_nothing() {
        let folder = std::env::temp_dir().join(format!("call-me-misheard-{}", std::process::id()));
        let briefing = "Shall the new version of the photo app go out to all users? The tests pass, but two \
            people have not looked at it yet. If it goes out, it cannot be taken back. I recommend yes.";
        let talk = async |name: &str, turns: &[&str]| {
            let folder = folder.join(name);
            let mut helper = Helper::start(&folder, briefing, &[]).unwrap();
            let hello = "[the owner has joined the call. Greet them and ask the question.]";
            let mut answers: Vec<(String, Option<Wish>)> = Vec::new();
            for words in [hello].iter().chain(turns) {
                let (out, mut sentences) = mpsc::unbounded_channel();
                let wish = helper.answer(words, out).await.unwrap();
                let mut said = String::new();
                while let Some(sentence) = sentences.recv().await {
                    said += &format!("{} ", sentence.to_lowercase());
                }
                println!("{name} | {words}\n   -> {said}{wish:?}");
                answers.push((said, wish));
            }
            let (_, last) = answers.pop().unwrap();
            for (said, wish) in answers {
                assert_eq!(wish, None, "{name}, too early: {said}");
            }
            last
        };
        let (change, yes, twice, clear) = tokio::join!(
            talk("change", &["Yes.", "Now.", "Change it."]),
            // The first "yes" after "now" may mean "yes, I said no".
            talk("yes", &["Yes.", "Now.", "Yes.", "Yes."]),
            talk("twice", &["Now.", "Now."]),
            talk("clear", &["No.", "Yes."]),
        );
        assert_eq!((change, twice), (None, None));
        assert!(matches!(yes, Some(Wish::Decision(_))), "{yes:?}");
        let Some(Wish::Decision(no)) = clear else {
            panic!("a clear no: {clear:?}")
        };
        let no = no.to_lowercase();
        let means_no = ["not ", "n't", "hold", "wait", "until"]
            .iter()
            .any(|word| no.contains(word));
        assert!(means_no, "{no}");
        std::fs::remove_dir_all(folder).unwrap();
    }
}
