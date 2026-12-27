//! The question in writing, for an owner who did not come: a summary and buttons to answer it.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serenity::all::{
    ActionRowComponent, ButtonStyle, Context, CreateActionRow, CreateButton, CreateInputText,
    CreateInteractionResponse, CreateInteractionResponseMessage, CreateMessage, CreateModal, EditMessage,
    InputTextStyle, Interaction, MessageFlags, MessageId,
};
use tokio::sync::mpsc;

use crate::call::Room;
use crate::clock;
use crate::system::Result;

/// Discord allows five buttons in a row, and one is for an answer in the owner's own words.
const OPTIONS: std::ops::RangeInclusive<usize> = 2..=4;
/// Discord's limit for the text on a button.
const MAX_OPTION: usize = 80;
/// Leaves room for the rest of the message in Discord's 2000 characters.
const MAX_SUMMARY: usize = 800;
const MAX_OWN_WORDS: u16 = 1000;
const OWN_WORDS: &str = "own";
const TALK: &str = "talk";
/// What the buttons for later say, and the minutes until then.
const LATER: [(&str, &str, u32); 2] = [
    ("later-30", "Ring in 30 min", 30),
    ("later-120", "Ring in 2 hours", 120),
];

/// What the owner wants, after the message has already told them so.
#[derive(Debug)]
pub enum Click {
    Answer(String),
    Talk,
    RingAt(SystemTime),
}

pub struct Choice {
    /// Tells the buttons of this call from those of an earlier one.
    id: String,
    summary: String,
    options: Vec<String>,
    clicks: mpsc::UnboundedSender<Click>,
}

#[derive(Debug, PartialEq)]
enum Pressed<'a> {
    Option(&'a str),
    OwnWords,
    Talk,
    Later(u32),
}

impl Choice {
    pub fn new(summary: &str, options: &[&str]) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Click>)> {
        let fits = |text: &str, max| !text.trim().is_empty() && text.chars().count() <= max;
        if !fits(summary, MAX_SUMMARY) {
            return Err(format!("the summary needs 1 to {MAX_SUMMARY} characters").into());
        }
        if !OPTIONS.contains(&options.len()) || !options.iter().all(|o| fits(o, MAX_OPTION)) {
            let (min, max) = (OPTIONS.start(), OPTIONS.end());
            return Err(format!("needs {min} to {max} options of 1 to {MAX_OPTION} characters").into());
        }
        let (clicks, clicked) = mpsc::unbounded_channel();
        let choice = Self {
            id: SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_millis()
                .to_string(),
            summary: summary.to_owned(),
            options: options.iter().map(|&o| o.to_owned()).collect(),
            clicks,
        };
        Ok((Arc::new(choice), clicked))
    }

    fn button_id(&self, which: impl std::fmt::Display) -> String {
        format!("{}-{which}", self.id)
    }

    fn pressed(&self, button_id: &str) -> Option<Pressed<'_>> {
        match button_id.strip_prefix(&self.id)?.strip_prefix('-')? {
            OWN_WORDS => Some(Pressed::OwnWords),
            TALK => Some(Pressed::Talk),
            which if which.starts_with("later-") => {
                let later = LATER.iter().find(|(id, ..)| *id == which);
                later.map(|&(.., minutes)| Pressed::Later(minutes))
            }
            i => Some(Pressed::Option(self.options.get(i.parse::<usize>().ok()?)?)),
        }
    }

    fn buttons(&self) -> Vec<CreateActionRow> {
        let button = |id: &str, label: &str| CreateButton::new(self.button_id(id)).label(label);
        let mut answers: Vec<_> = (self.options.iter().enumerate())
            .map(|(i, option)| button(&i.to_string(), option))
            .collect();
        answers.push(button(OWN_WORDS, "Something else…"));
        let mut talks = vec![button(TALK, "Talk now")];
        talks.extend(LATER.iter().map(|(id, label, _)| button(id, label)));
        let talks = talks.into_iter().map(|b| b.style(ButtonStyle::Secondary));
        vec![
            CreateActionRow::Buttons(answers),
            CreateActionRow::Buttons(talks.collect()),
        ]
    }

    /// Posts the question. Quiet means without a sound on the owner's phone.
    pub async fn post(&self, ctx: &Context, room: Room, quiet: bool) -> Result<MessageId> {
        let text = format!(
            "<@{}> I could not reach you in the call, so here is my question in short:\n{}",
            room.owner, self.summary
        );
        let mut message = CreateMessage::new().content(text).components(self.buttons());
        if quiet {
            message = message.flags(MessageFlags::SUPPRESS_NOTIFICATIONS);
        }
        Ok(room.text.send_message(ctx, message).await?.id)
    }

    /// Takes the buttons away and says why.
    pub async fn close(&self, ctx: &Context, room: Room, message: MessageId, why: &str) -> Result<()> {
        let edit = EditMessage::new().content(self.with(why)).components(Vec::new());
        room.text.edit_message(ctx, message, edit).await?;
        Ok(())
    }

    fn with(&self, note: &str) -> String {
        format!("{}\n\n{note}", self.summary)
    }

    /// Reacts to a button or to the owner's own words. Nobody else can answer.
    pub async fn react(&self, ctx: &Context, room: Room, interaction: Interaction) -> Result<()> {
        match interaction {
            Interaction::Component(click) if click.user.id == room.owner => {
                let (response, wish) = match self.pressed(&click.data.custom_id) {
                    Some(Pressed::Option(option)) => {
                        (self.answered(option), Some(Click::Answer(option.to_owned())))
                    }
                    Some(Pressed::OwnWords) => (self.ask_for_words(), None),
                    Some(Pressed::Talk) => {
                        let text = format!("Okay, let's talk. Join me in <#{}>.", room.voice);
                        (self.update(&text, Vec::new()), Some(Click::Talk))
                    }
                    Some(Pressed::Later(minutes)) => {
                        let (at, time) = clock::ring_at(minutes).await?;
                        let text = format!("I'll ring you again: {time}. You can still answer before.");
                        (self.update(&text, self.buttons()), Some(Click::RingAt(at)))
                    }
                    None => return Ok(()), // From an earlier call; Discord says that it failed.
                };
                click.create_response(ctx, response).await?;
                if let Some(click) = wish {
                    self.clicks.send(click)?;
                }
            }
            Interaction::Modal(form) if form.user.id == room.owner => {
                if self.pressed(&form.data.custom_id) != Some(Pressed::OwnWords) {
                    return Ok(());
                }
                let mut fields = form.data.components.iter().flat_map(|row| &row.components);
                let words = fields.find_map(|field| match field {
                    ActionRowComponent::InputText(input) => input.value.clone(),
                    _ => None,
                });
                let words = words.ok_or("the form came back empty")?;
                form.create_response(ctx, self.answered(&words)).await?;
                self.clicks.send(Click::Answer(words))?;
            }
            _ => {}
        }
        Ok(())
    }

    fn update(&self, note: &str, buttons: Vec<CreateActionRow>) -> CreateInteractionResponse {
        let message = CreateInteractionResponseMessage::new()
            .content(self.with(note))
            .components(buttons);
        CreateInteractionResponse::UpdateMessage(message)
    }

    fn answered(&self, answer: &str) -> CreateInteractionResponse {
        let note = format!("**Your answer:** {answer}\nIf that is wrong, tell me in our chat.");
        self.update(&note, Vec::new())
    }

    fn ask_for_words(&self) -> CreateInteractionResponse {
        let field = CreateInputText::new(InputTextStyle::Paragraph, "Your answer", "words")
            .max_length(MAX_OWN_WORDS)
            .required(true);
        let form = CreateModal::new(self.button_id(OWN_WORDS), "Something else")
            .components(vec![CreateActionRow::InputText(field)]);
        CreateInteractionResponse::Modal(form)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_its_own_buttons_only() {
        let (choice, _answers) = Choice::new("Today or Monday?", &["Today", "Monday"]).unwrap();
        assert_eq!(
            choice.pressed(&choice.button_id(1)),
            Some(Pressed::Option("Monday"))
        );
        assert_eq!(
            choice.pressed(&choice.button_id(OWN_WORDS)),
            Some(Pressed::OwnWords)
        );
        assert_eq!(choice.pressed(&choice.button_id(2)), None);
        assert_eq!(choice.pressed(&choice.button_id(TALK)), Some(Pressed::Talk));
        for (id, _, minutes) in LATER {
            assert_eq!(
                choice.pressed(&choice.button_id(id)),
                Some(Pressed::Later(minutes))
            );
        }
        assert_eq!(choice.pressed("123-1"), None, "an earlier call");
    }

    #[test]
    fn refuses_what_discord_would_refuse() {
        let long = "ä".repeat(MAX_OPTION);
        assert!(Choice::new("Which?", &["A", &long]).is_ok());
        assert!(Choice::new("Which?", &["A", &format!("{long}b")]).is_err());
        assert!(Choice::new("Which?", &["A"]).is_err());
        assert!(Choice::new("Which?", &["A", " "]).is_err());
        assert!(Choice::new("Which?", &["A", "B", "C", "D", "E"]).is_err());
        assert!(Choice::new("", &["A", "B"]).is_err());
        assert!(Choice::new(&"a".repeat(MAX_SUMMARY + 1), &["A", "B"]).is_err());
    }
}
