//! Voice samples for tuning the microphone code, with the user's own ElevenLabs sign-in.
//!
//! `PUNIBOT_HOME=<scratch> cargo run -p punibot-core --example voice_lab -- <eleven_tts.py> usage`
//! `… -- <eleven_tts.py> say <out dir> <voice id,…> <name=text> …`  (16 kHz WAV files)
//! `… -- <eleven_tts.py> hear <stt model> <wav> …`
//!
//! `say` and `hear` spend the account's credits: keep the texts short.

use punibot_core::config::TtsConfig;
use punibot_core::tts;
use std::path::Path;

fn wav16(samples: &[i16]) -> Vec<u8> {
    let data = (samples.len() * 2) as u32;
    let mut w = Vec::with_capacity(44 + data as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data");
    w.extend_from_slice(&data.to_le_bytes());
    for s in samples {
        w.extend_from_slice(&s.to_le_bytes());
    }
    w
}

/// 24 kHz to 16 kHz: a short low-pass, then linear interpolation.
fn to_16k(pcm: &[u8]) -> Vec<i16> {
    let x: Vec<f32> = pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32).collect();
    let at = |i: isize| x.get(i.max(0) as usize).copied().unwrap_or(0.0);
    let smooth = |i: isize| 0.5 * at(i) + 0.25 * (at(i - 1) + at(i + 1));
    (0..x.len() * 2 / 3)
        .map(|n| {
            let p = n as f32 * 1.5;
            let (i, f) = (p as isize, p.fract());
            (smooth(i) * (1.0 - f) + smooth(i + 1) * f) as i16
        })
        .collect()
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    tts::import_web_session(Path::new(&args[0])).expect("import the session");
    let http = reqwest::Client::new();
    let mut cfg = TtsConfig::default();
    match args[1].as_str() {
        "usage" => {
            for (_, u) in tts::usage_all(&http, &cfg).await {
                match u {
                    Ok(u) => println!("used {} of {} ({})", u.used, u.limit, u.tier),
                    Err(e) => println!("{e}"),
                }
            }
            for v in tts::list_voices(&http, &cfg).await.unwrap_or_default() {
                println!("{} {}", v.id, v.name);
            }
        }
        "say" => {
            let dir = Path::new(&args[2]);
            std::fs::create_dir_all(dir).unwrap();
            let mut spent = 0;
            for voice in args[3].split(',') {
                cfg.voice_id = voice.to_string();
                for item in &args[4..] {
                    let (name, text) = item.split_once('=').expect("name=text");
                    let file = dir.join(format!("{name}_{}.wav", &voice[..5]));
                    if file.exists() {
                        continue;
                    }
                    match tts::synthesize_bytes(&http, &cfg, text, tts::Format::Pcm).await {
                        Ok(pcm) => {
                            spent += text.chars().count();
                            std::fs::write(&file, wav16(&to_16k(&pcm))).unwrap();
                        }
                        Err(e) => println!("{}: {e}", file.display()),
                    }
                }
            }
            println!("{spent} characters spent");
        }
        "hear" => {
            cfg.stt_model = args[2].clone();
            for f in &args[3..] {
                let t = std::time::Instant::now();
                let r = tts::transcribe(&http, &cfg, std::fs::read(f).unwrap(), "voice.wav", "audio/wav", None).await;
                println!("{:<28} {:>5} ms  {:?}", Path::new(f).file_stem().unwrap().to_string_lossy(), t.elapsed().as_millis(), r);
            }
        }
        other => println!("unknown command {other}"),
    }
}
