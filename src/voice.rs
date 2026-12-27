//! The bot's voice: Kokoro, running on this computer through sherpa-onnx.

use std::path::Path;
use std::sync::Arc;

use sherpa_onnx::{GenerationConfig, OfflineTts, OfflineTtsConfig};

use crate::segment::write_wav;
use crate::settings::settings;
use crate::system::Result;

/// The voice "Heart". The model has more than fifty, see the list of speakers at
/// <https://k2-fsa.github.io/sherpa/onnx/tts/pretrained_models/kokoro.html>.
const HEART: i32 = 3;

#[derive(Clone)]
pub struct Voice(Arc<OfflineTts>);

impl Voice {
    pub fn load() -> Result<Self> {
        let model = Path::new(env!("CARGO_MANIFEST_DIR")).join("models/kokoro-multi-lang-v1_0");
        let file = |name: &str| Some(model.join(name).to_string_lossy().into_owned());
        let mut config = OfflineTtsConfig::default();
        config.model.kokoro.model = file("model.onnx");
        config.model.kokoro.voices = file("voices.bin");
        config.model.kokoro.tokens = file("tokens.txt");
        config.model.kokoro.lexicon = file("lexicon-us-en.txt");
        // Pronounces the words that are not in the lexicon.
        config.model.kokoro.data_dir = file("espeak-ng-data");
        config.model.num_threads = 4;
        let tts = OfflineTts::create(&config)
            .ok_or_else(|| format!("no usable voice in {}, see the README", model.display()))?;
        Ok(Self(Arc::new(tts)))
    }

    /// Speaks into a WAV file. Returns the length in seconds.
    pub async fn speak_to_file(&self, text: &str, file: &Path) -> Result<f32> {
        let (tts, text, file) = (self.0.clone(), text.to_owned(), file.to_owned());
        tokio::task::spawn_blocking(move || {
            let config = GenerationConfig {
                sid: HEART,
                ..Default::default()
            };
            let sound = tts
                .generate_with_config(&text, &config, None::<fn(&[f32], f32) -> bool>)
                .ok_or("the voice made no sound")?;
            let rate = sound.sample_rate() as u32;
            write_wav(&file, rate, &level(sound.samples(), settings().loudness))?;
            Ok(sound.samples().len() as f32 / rate as f32)
        })
        .await?
    }
}

#[cfg(test)]
impl Voice {
    /// The bot's own voice, as if the owner had said it: at 16 kHz, from the first loud moment on.
    pub async fn sound_for_tests(&self, text: &str) -> Vec<i16> {
        use crate::segment::SAMPLE_RATE;
        static NUMBER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let number = NUMBER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file = std::env::temp_dir().join(format!("call-me-test-{}-{number}.wav", std::process::id()));
        self.speak_to_file(text, &file).await.unwrap();
        let bytes = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        let rate = i32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let sound = bytes[44..].as_chunks().0.iter();
        let sound: Vec<_> = sound.map(|&b| f32::from(i16::from_le_bytes(b))).collect();
        let resampler = sherpa_onnx::LinearResampler::create(rate, SAMPLE_RATE as i32).unwrap();
        let sound = resampler.resample(&sound, true).into_iter();
        sound.map(|s| s as i16).skip_while(|s| s.abs() < 500).collect()
    }
}

/// Brings speech to this level, without ever clipping.
fn level(samples: &[f32], decibels: f32) -> Vec<i16> {
    let speech = || samples.iter().filter(|s| s.abs() > 0.005);
    let average = (speech().map(|s| s * s).sum::<f32>() / speech().count().max(1) as f32).sqrt();
    let peak = samples.iter().fold(0f32, |peak, s| peak.max(s.abs()));
    if average == 0.0 {
        return vec![0; samples.len()];
    }
    let gain = (10f32.powf(decibels / 20.0) / average).min(0.9 / peak);
    let to_i16 = |s: &f32| (s * gain * i16::MAX as f32) as i16;
    samples.iter().map(to_i16).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loud_and_quiet_speech_end_up_equal() {
        let wave = |peak: f32| -> Vec<f32> { (0..4800).map(|i| (i as f32 * 0.1).sin() * peak).collect() };
        let peak = |s: Vec<i16>| s.into_iter().max().unwrap();
        let (loud, quiet) = (peak(level(&wave(0.9), -33.0)), peak(level(&wave(0.1), -33.0)));
        assert!((loud - quiet).abs() < 20, "{loud} {quiet}");
        assert!((930..1120).contains(&loud), "{loud}");
        assert_eq!(level(&[0.0; 10], -33.0), [0; 10]);
    }

    #[tokio::test]
    #[ignore = "needs the models, see the README"]
    async fn songbird_can_play_the_voice() {
        use songbird::input::codecs::{get_codec_registry, get_probe};
        use songbird::input::{File, Input};

        let file = std::env::temp_dir().join(format!("call-me-play-{}.wav", std::process::id()));
        let voice = Voice::load().unwrap();
        voice.speak_to_file("Hi!", &file).await.unwrap();
        let playable = Input::from(File::new(file.clone()))
            .make_playable_async(get_codec_registry(), get_probe())
            .await;
        std::fs::remove_file(&file).unwrap();
        assert!(playable.is_ok_and(|p| p.is_playable()));
    }
}
