//! Speech recognition: NVIDIA's Parakeet, running on this computer through sherpa-onnx.
//! The owner's voice stays in the memory and is never written to the disk.
//!
//! Parakeet hears a "Yeah." or a "Thank you." in every second noise, and a cough must not decide
//! anything. That is why Silero checks whether there is a voice at all.

use std::path::Path;
use std::sync::Arc;

use sherpa_onnx::{
    OfflineRecognizer, OfflineRecognizerConfig, OfflineTransducerModelConfig, SileroVadModelConfig,
    VadModelConfig, VoiceActivityDetector,
};

use crate::segment::SAMPLE_RATE;
use crate::settings::settings;
use crate::system::{log, Result};

/// How much the names from the settings are preferred. With more, other words turn into names.
const NAMES_SCORE: f32 = 2.0;

/// How sure Silero must be that there is a voice. Its usual 0.5 misses many a short, quiet "no".
const MAYBE_A_VOICE: f32 = 0.3;
const SURELY_A_VOICE: f32 = 0.7;
/// The shortest voice, in seconds. With Silero's usual 0.25, "no" and "yes" are too short.
const MIN_VOICE: f32 = 0.1;
/// All that Parakeet made of 318 noises. For these words there must surely be a voice.
const HEARD_IN_NOISE: [&str; 7] = ["thank you", "yeah", "mm", "oh", "uh uh", "mm-hmm", "a"];
/// How many samples Silero looks at in one go.
const WINDOW: usize = 512;

#[derive(Clone)]
pub struct Hearing(Arc<OfflineRecognizer>);

impl Hearing {
    pub fn load() -> Result<Self> {
        let model =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8");
        let file = |name: &str| Some(model.join(name).to_string_lossy().into_owned());
        let mut config = OfflineRecognizerConfig::default();
        config.model_config.transducer = OfflineTransducerModelConfig {
            encoder: file("encoder.int8.onnx"),
            decoder: file("decoder.int8.onnx"),
            joiner: file("joiner.int8.onnx"),
        };
        config.model_config.tokens = file("tokens.txt");
        config.model_config.model_type = Some("nemo_transducer".into());
        config.model_config.num_threads = 4;
        // These options come with the model and save about a gigabyte of memory.
        config.model_config.provider = Some(format!("cpu:{}", model.join("ort.config").display()));
        // Only this way of decoding knows names.
        config.decoding_method = Some("modified_beam_search".into());
        config.max_active_paths = 4;
        config.model_config.modeling_unit = Some("bpe".into());
        config.model_config.bpe_vocab = file("bpe.vocab");
        config.hotwords_score = NAMES_SCORE;
        let recognizer = OfflineRecognizer::create(&config).ok_or_else(|| {
            format!(
                "no usable speech recognition in {}, see the README",
                model.display()
            )
        })?;
        Ok(Self(Arc::new(recognizer)))
    }

    /// Shows whether everything works. The first words also take longer than all others.
    pub async fn warm_up(&self) -> Result<()> {
        let hearing = self.clone();
        tokio::task::spawn_blocking(move || {
            let silence = [0.0; SAMPLE_RATE as usize];
            has_voice(&silence, MAYBE_A_VOICE)?;
            hearing.recognize(&silence)?;
            Ok(())
        })
        .await?
    }

    /// Turns what the owner said into words. Empty if there are none.
    pub async fn words(&self, sound: &[i16]) -> Result<String> {
        let samples: Vec<f32> = sound.iter().map(|&s| f32::from(s) / 32768.0).collect();
        let hearing = self.clone();
        tokio::task::spawn_blocking(move || {
            if !has_voice(&samples, MAYBE_A_VOICE)? {
                log("a noise without a voice");
                return Ok(String::new());
            }
            let words = hearing.recognize(&samples)?;
            if is_typical_of_noise(&words) && !has_voice(&samples, SURELY_A_VOICE)? {
                log(&format!("probably a noise: {words}"));
                return Ok(String::new());
            }
            Ok(words)
        })
        .await?
    }

    fn recognize(&self, samples: &[f32]) -> Result<String> {
        let stream = self.0.create_stream_with_hotwords(&settings().names.join("/"));
        stream.accept_waveform(SAMPLE_RATE as i32, samples);
        self.0.decode(&stream);
        let result = stream.get_result().ok_or("the speech recognition failed")?;
        Ok(result.text.trim().to_owned())
    }
}

fn is_typical_of_noise(words: &str) -> bool {
    let words = words.trim_end_matches(['.', '!', '?', ',']).to_lowercase();
    HEARD_IN_NOISE.contains(&words.as_str())
}

/// Whether somebody speaks in this sound. It must begin with the first loud moment: with silence
/// in front of them, Silero takes half of the noises for a voice.
fn has_voice(samples: &[f32], threshold: f32) -> Result<bool> {
    let model = Path::new(env!("CARGO_MANIFEST_DIR")).join("models/silero_vad.onnx");
    let config = VadModelConfig {
        silero_vad: SileroVadModelConfig {
            model: Some(model.to_string_lossy().into_owned()),
            threshold,
            min_silence_duration: 0.25,
            min_speech_duration: MIN_VOICE,
            window_size: WINDOW as i32,
            max_speech_duration: 60.0,
        },
        sample_rate: SAMPLE_RATE as i32,
        num_threads: 1,
        ..Default::default()
    };
    // A new one every time takes 3 ms and remembers nothing of the last sound.
    let detector = VoiceActivityDetector::create(&config, 60.0)
        .ok_or_else(|| format!("no usable {}, see the README", model.display()))?;
    Ok(samples.chunks(WINDOW).any(|part| {
        detector.accept_waveform(part);
        detector.detected()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::{Segmenter, SAMPLES_PER_TICK};
    use crate::voice::Voice;

    #[tokio::test]
    #[ignore = "needs the models, see the README"]
    async fn understands_the_voice_of_the_bot() {
        let file = std::env::temp_dir().join(format!("call-me-test-{}.wav", std::process::id()));
        let voice = Voice::load().unwrap();
        voice
            .speak_to_file("Please wait until Monday.", &file)
            .await
            .unwrap();
        let bytes = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        let rate = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let sound: Vec<_> = bytes[44..]
            .as_chunks()
            .0
            .iter()
            .map(|&b| f32::from(i16::from_le_bytes(b)))
            .collect();
        let sound: Vec<_> = sherpa_onnx::LinearResampler::create(rate as i32, SAMPLE_RATE as i32)
            .unwrap()
            .resample(&sound, true)
            .into_iter()
            .map(|s| s as i16)
            .skip_while(|s| s.abs() < 500)
            .collect();
        let words = Hearing::load().unwrap().words(&sound).await.unwrap();
        assert!(words.to_lowercase().contains("wait until monday"), "{words}");
    }

    #[test]
    fn only_a_lone_yeah_is_typical_of_noise() {
        assert!(is_typical_of_noise("Yeah."));
        assert!(is_typical_of_noise("Thank you."));
        for words in ["No.", "Yes.", "Stop.", "Yeah, Monday.", ""] {
            assert!(!is_typical_of_noise(words), "{words}");
        }
    }

    #[tokio::test]
    #[ignore = "needs the models, see the README"]
    async fn hears_no_words_in_noise() {
        let hearing = Hearing::load().unwrap();
        let mut random = 1u32;
        let mut heard_without_silero = 0;
        for loudness in [400.0, 1500.0, 5000.0] {
            for ticks in [15, 25, 40, 65] {
                // A hiss that fades out, and the silence that ends every utterance.
                let length = ticks * SAMPLES_PER_TICK;
                let mut sound = vec![0; length + SAMPLE_RATE as usize * 6 / 5];
                for (i, sample) in sound[..length].iter_mut().enumerate() {
                    random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let hiss = f64::from(random) / f64::from(u32::MAX) * 2.0 - 1.0;
                    *sample = (hiss * loudness * (1.0 - i as f64 / length as f64)) as i16;
                }
                let words = hearing.words(&sound).await.unwrap();
                assert_eq!(words, "", "loudness {loudness}, {ticks} ticks");
                let samples: Vec<_> = sound.iter().map(|&s| f32::from(s) / 32768.0).collect();
                heard_without_silero += usize::from(!hearing.recognize(&samples).unwrap().is_empty());
            }
        }
        assert!(heard_without_silero > 0, "Silero is not needed any more");
    }

    /// For trying things out: prints what it makes of the WAV files (16 kHz, mono) in $SOUNDS.
    #[tokio::test]
    #[ignore = "prints instead of testing"]
    async fn listen_to_files() {
        let Ok(folder) = std::env::var("SOUNDS") else {
            return;
        };
        crate::settings::load().unwrap();
        let hearing = Hearing::load().unwrap();
        let mut files: Vec<_> = std::fs::read_dir(folder)
            .unwrap()
            .map(|f| f.unwrap().path())
            .collect();
        files.sort();
        for path in files {
            let bytes = std::fs::read(&path).unwrap();
            let start = bytes.windows(4).position(|w| w == b"data").unwrap() + 8;
            let sound: Vec<_> = bytes[start..]
                .as_chunks()
                .0
                .iter()
                .map(|&b| i16::from_le_bytes(b))
                .collect();
            // Cut like in a call, where nothing comes after the owner has spoken.
            let mut segmenter = Segmenter::default();
            let ticks = sound
                .as_chunks::<SAMPLES_PER_TICK>()
                .0
                .iter()
                .map(|t| Some(&t[..]));
            for tick in ticks.chain([None; 100]) {
                if let Some(utterance) = segmenter.tick(tick) {
                    let words = hearing.words(&utterance).await.unwrap();
                    println!("{} | {words}", path.file_stem().unwrap().display());
                }
            }
        }
    }
}
