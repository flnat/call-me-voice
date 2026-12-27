//! Lets an agent talk with its owner in a Discord voice channel. See the README.

mod call;
mod choice;
mod clock;
mod ears;
mod hearing;
mod helper;
mod listener;
mod segment;
mod session;
mod settings;
mod system;
mod voice;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serenity::all::{
    ChannelType, Client, Context, EventHandler, GatewayIntents, Guild, Interaction, Ready, VoiceState,
};
use serenity::async_trait;
use songbird::driver::{Channels, DecodeConfig, DecodeMode, SampleRate};
use songbird::{Config, SerenityInit, Songbird};
use tokio::sync::{mpsc, watch};

use call::{Call, Room};
use choice::{Choice, Click};
use session::Session;
use system::{log, Result};

const USAGE: &str = "usage:
  call-me-voice call <ping> <summary> <briefing> <option> <option> [<option>...]
                                 ping the owner; a helper with this briefing talks with them. If they
                                 do not come, post the summary with the options as buttons.
                                 Prints the result, or a question of the owner
  call-me-voice wait             wait for the result, or the next question of the owner
  call-me-voice tell <answer>    answer a question of the owner, then wait
  call-me-voice end [<decision>] close the question";

struct Bot {
    calls: Arc<Songbird>,
    ping: String,
    briefing: String,
    choice: Arc<Choice>,
    clicks: Mutex<Option<mpsc::UnboundedReceiver<Click>>>,
    started: AtomicBool,
    room: Mutex<Option<Room>>,
    present: watch::Sender<bool>,
}

impl Bot {
    fn update_presence(&self, room: Room, guild: &Guild) {
        let state = guild.voice_states.get(&room.owner);
        self.present
            .send_replace(state.is_some_and(|s| s.channel_id == Some(room.voice)));
    }
}

#[async_trait]
impl EventHandler for Bot {
    /// Whoever owns the server is taken for the owner, so there must be no doubt which one it is.
    async fn ready(&self, _: Context, ready: Ready) {
        let servers = ready.guilds.len();
        if servers != 1 {
            log(&format!(
                "the bot must be in one server, yours, but it is in {servers}. See the setup in the README"
            ));
            std::process::exit(1);
        }
    }

    async fn guild_create(&self, ctx: Context, guild: Guild, _: Option<bool>) {
        if self.started.swap(true, Ordering::SeqCst) {
            // A reconnect, or a second server: only the first one counts.
            let room = *self.room.lock().unwrap();
            if let Some(room) = room.filter(|r| r.guild == guild.id) {
                self.update_presence(room, &guild);
            }
            return;
        }
        let first = |kind| {
            let channels = guild.channels.values().filter(|c| c.kind == kind);
            channels.min_by_key(|c| (c.position, c.id)).map(|c| c.id)
        };
        let (Some(text), Some(voice)) = (first(ChannelType::Text), first(ChannelType::Voice)) else {
            eprintln!("the server needs a text channel and a voice channel");
            std::process::exit(1);
        };
        let room = Room {
            guild: guild.id,
            voice,
            text,
            owner: guild.owner_id,
        };
        *self.room.lock().unwrap() = Some(room);
        self.update_presence(room, &guild);

        let (calls, present) = (self.calls.clone(), self.present.subscribe());
        let (ping, briefing) = (self.ping.clone(), self.briefing.clone());
        let choice = self.choice.clone();
        let clicks = self.clicks.lock().unwrap().take().expect("started once");
        tokio::spawn(async move {
            let done = async {
                let call = Call::prepare(ctx.clone(), calls, room, present).await?;
                Session::run(ctx, room, call, ping, briefing, choice, clicks).await
            };
            let result: Result<()> = done.await;
            let _ = std::fs::remove_file(session::socket());
            if let Err(why) = &result {
                log(&format!("stopped: {why}"));
            }
            std::process::exit(result.is_err().into());
        });
    }

    async fn voice_state_update(&self, _: Context, _: Option<VoiceState>, new: VoiceState) {
        let room = *self.room.lock().unwrap();
        if let Some(room) = room.filter(|r| r.owner == new.user_id) {
            self.present.send_replace(new.channel_id == Some(room.voice));
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        let room = *self.room.lock().unwrap();
        let Some(room) = room else { return };
        if let Err(why) = self.choice.react(&ctx, room, interaction).await {
            log(&format!("an answer in the text channel failed: {why}"));
        }
    }
}

/// The call itself. Runs until it is over, which can take until the next day.
async fn hold(ping: &str, summary: &str, briefing: &str, options: &[&str]) -> Result<()> {
    let (choice, clicks) = Choice::new(summary, options)?;
    settings::load()?;
    if !clock::may_ping().await? {
        let (from, to) = settings::settings().hours;
        return Err(format!("no pings outside {from}:00 to {to}:00, wait until then").into());
    }
    let token = system::bot_token().await?;
    let decode = DecodeConfig::new(Channels::Mono, SampleRate::Hz16000);
    let calls = Songbird::serenity_from_config(Config::default().decode_mode(DecodeMode::Decode(decode)));
    let bot = Bot {
        calls: calls.clone(),
        ping: ping.to_owned(),
        briefing: format!(
            "{briefing}\n\nIn short: {summary}\nThe options: {}",
            options.join(" / ")
        ),
        choice,
        clicks: Mutex::new(Some(clicks)),
        started: AtomicBool::new(false),
        room: Mutex::new(None),
        present: watch::Sender::new(false),
    };
    // No privileged intents: the bot cannot read messages.
    let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
    let mut client = Client::builder(token, intents)
        .event_handler(bot)
        .register_songbird_with(calls)
        .await?;
    client.start().await?;
    Ok(())
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["call", _, _, _, ..] => match session::start(&args[1..]).await {
            Ok(()) => session::request(&["wait"]).await,
            failed => failed,
        },
        ["hold", ping, summary, briefing, ref options @ ..] => hold(ping, summary, briefing, options).await,
        ["wait"] => session::request(&["wait"]).await,
        ["tell", text] => session::request(&["tell", text]).await,
        ["end"] => session::request(&["end", ""]).await,
        ["end", decision] => session::request(&["end", decision]).await,
        _ => Err(USAGE.into()),
    };
    if let Err(why) = result {
        eprintln!("{why}");
        std::process::exit(1);
    }
}
