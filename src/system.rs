//! What differs between macOS and Linux: where the token is, the clock, and the private folder.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Instant;

use tokio::process::Command;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const KEYCHAIN_ITEM: &str = "call-me-discord";
/// Used instead of the keychain if it is set. The helper does not get to see it.
pub const TOKEN_VARIABLE: &str = "CALL_ME_DISCORD_TOKEN";

/// Prints a line with the seconds since the first one, to see the pauses in a call.
pub fn log(line: &str) {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    println!("[{:6.1}] {line}", START.elapsed().as_secs_f32());
}

async fn run(command: &mut Command) -> Result<String> {
    let out = command.stdin(Stdio::null()).kill_on_drop(true).output().await?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{}: {}", out.status, why.trim()).into());
    }
    Ok(String::from_utf8(out.stdout)?.trim_end().to_owned())
}

/// The bot token. It is never printed and never leaves for anywhere but Discord.
pub async fn bot_token() -> Result<String> {
    match std::env::var(TOKEN_VARIABLE) {
        Ok(token) if !token.trim().is_empty() => return Ok(token.trim().to_owned()),
        _ if cfg!(target_os = "macos") => {}
        _ => return Err(format!("no bot token in {TOKEN_VARIABLE}, see the README").into()),
    }
    run(Command::new("/usr/bin/security").args(["find-generic-password", "-s", KEYCHAIN_ITEM, "-w"]))
        .await
        .map_err(|why| format!("no bot token in the keychain under \"{KEYCHAIN_ITEM}\" ({why})").into())
}

/// Apple's own on a Mac, because Nix or Homebrew may put another one first, with other options.
const DATE: &str = if cfg!(target_os = "macos") {
    "/bin/date"
} else {
    "date"
};

/// The minutes since midnight on the owner's clock.
pub async fn minute_of_day() -> Result<u32> {
    let time = run(Command::new(DATE).arg("+%H:%M")).await?;
    let (hour, minute) = time.split_once(':').ok_or("no time from the computer")?;
    Ok(hour.parse::<u32>()? * 60 + minute.parse::<u32>()?)
}

/// The day and time in so many minutes, such as "Friday 15:40".
pub async fn time_in(minutes: u32) -> Result<String> {
    let shift = if cfg!(target_os = "macos") {
        format!("-v+{minutes}M")
    } else {
        format!("--date=+{minutes} minutes")
    };
    run(Command::new(DATE).env("LC_ALL", "C").args([&shift, "+%A %H:%M"])).await
}

/// Where the log, the socket and the bot's sound go. On Linux the usual folder for temporary files
/// belongs to everybody, so this takes the one that is only for this user, if there is one.
pub fn folder() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from)
}
