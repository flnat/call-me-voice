//! What macOS does for us: the keychain and the clock.

use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Instant;

use tokio::process::Command;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub const KEYCHAIN_ITEM: &str = "call-me-discord";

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
    run(Command::new("/usr/bin/security").args(["find-generic-password", "-s", KEYCHAIN_ITEM, "-w"]))
        .await
        .map_err(|why| format!("no bot token in the keychain under \"{KEYCHAIN_ITEM}\" ({why})").into())
}

/// The minutes since midnight on the owner's clock.
pub async fn minute_of_day() -> Result<u32> {
    let time = run(Command::new("/bin/date").arg("+%H:%M")).await?;
    let (hour, minute) = time.split_once(':').ok_or("no time from the Mac")?;
    Ok(hour.parse::<u32>()? * 60 + minute.parse::<u32>()?)
}

/// The day and time in so many minutes, such as "Friday 15:40".
pub async fn time_in(minutes: u32) -> Result<String> {
    let shift = format!("-v+{minutes}M");
    run(Command::new("/bin/date")
        .env("LC_ALL", "C")
        .args([&shift, "+%A %H:%M"]))
    .await
}
