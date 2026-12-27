//! When the owner may be pinged.

use std::time::{Duration, SystemTime};

use crate::settings::settings;
use crate::system::{self, Result};

const DAY: u32 = 24 * 60;

pub async fn may_ping() -> Result<bool> {
    Ok(wait_minutes(system::minute_of_day().await?, 0, settings().hours) == 0)
}

/// The time to ring again after this many minutes, and how to say it. Moves to the next morning
/// if that is outside the hours.
pub async fn ring_at(delay: u32) -> Result<(SystemTime, String)> {
    let wait = wait_minutes(system::minute_of_day().await?, delay, settings().hours);
    let at = SystemTime::now() + Duration::from_secs(u64::from(wait) * 60);
    Ok((at, system::time_in(wait).await?))
}

fn wait_minutes(now: u32, delay: u32, (from, to): (u32, u32)) -> u32 {
    let at = (now + delay) % DAY;
    let (open, close) = (from * 60, to * 60);
    if at < open {
        delay + open - at
    } else if at < close {
        delay
    } else {
        delay + DAY - at + open
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rings_again_only_within_the_hours() {
        let at = |hour: u32, minute: u32| hour * 60 + minute;
        let wait = |now, delay| wait_minutes(now, delay, (8, 18));
        assert_eq!(wait(at(14, 0), 120), 120);
        assert_eq!(wait(at(17, 29), 30), 30, "17:59 is still fine");
        assert_eq!(wait(at(17, 30), 30), at(14, 30), "18:00 is not: 8:00 tomorrow");
        assert_eq!(wait(at(23, 0), 120), at(9, 0), "past midnight");
        assert_eq!(wait(at(7, 0), 30), 60);
        assert_eq!(wait(at(20, 0), 0), at(12, 0));
        assert_eq!(wait_minutes(at(23, 59), 30, (0, 24)), 30, "day and night");
    }

    #[tokio::test]
    async fn the_mac_tells_the_time() {
        assert!(system::minute_of_day().await.unwrap() < DAY);
        assert!(system::time_in(30).await.unwrap().contains(':'));
    }
}
