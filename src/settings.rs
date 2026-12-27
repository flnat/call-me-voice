//! What differs from owner to owner. All of it is optional, see the README.

use std::path::Path;
use std::sync::OnceLock;

use serde::Deserialize;

use crate::system::Result;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// From when until when the owner may be pinged, every day.
    pub hours: (u32, u32),
    /// How loud the bot speaks, in decibels below full scale.
    pub loudness: f32,
    /// Names that the speech recognition should prefer.
    pub names: Vec<String>,
    /// The model that does the talking.
    pub model: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hours: (8, 18),
            loudness: -23.0,
            names: Vec::new(),
            model: "sonnet".into(),
        }
    }
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// The settings of this owner, or the defaults if none were loaded.
pub fn settings() -> &'static Settings {
    SETTINGS.get_or_init(Settings::default)
}

/// Reads `settings.json` in this folder, if there is one.
pub fn load() -> Result<()> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("settings.json");
    let settings = match std::fs::read_to_string(&file) {
        Ok(text) => parse(&text).map_err(|why| format!("{}: {why}", file.display()))?,
        Err(why) if why.kind() == std::io::ErrorKind::NotFound => Settings::default(),
        Err(why) => return Err(format!("{}: {why}", file.display()).into()),
    };
    SETTINGS
        .set(settings)
        .map_err(|_| "the settings are loaded twice".into())
}

fn parse(text: &str) -> Result<Settings> {
    let settings: Settings = serde_json::from_str(text)?;
    let (from, to) = settings.hours;
    if from >= to || to > 24 {
        return Err("\"hours\" must be two full hours of the same day, such as [8, 18]".into());
    }
    if !(-60.0..=-10.0).contains(&settings.loudness) {
        return Err("\"loudness\" must be between -60 and -10".into());
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_is_optional_but_must_make_sense() {
        assert_eq!(parse("{}").unwrap(), Settings::default());
        let night = parse(r#"{"hours": [0, 24], "names": ["Ada"]}"#).unwrap();
        assert_eq!((night.hours, night.names), ((0, 24), vec!["Ada".to_owned()]));
        assert!(parse(r#"{"hours": [20, 6]}"#).is_err(), "over midnight");
        assert!(parse(r#"{"loudness": 5}"#).is_err());
        assert!(parse(r#"{"hour": [8, 18]}"#).is_err(), "a typo");
    }

    #[test]
    fn the_example_in_the_readme_works() {
        let readme = include_str!("../README.md");
        let example = readme
            .split("```json")
            .nth(1)
            .unwrap()
            .split("```")
            .next()
            .unwrap();
        parse(example).unwrap();
    }
}
