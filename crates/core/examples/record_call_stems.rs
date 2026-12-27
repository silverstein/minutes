//! Records a call for some seconds through the public recording path, and prints
//! what each stem holds. Use it to test system-audio capture on real devices.
//!
//! ```text
//! cargo run -p minutes-core --no-default-features --features streaming \
//!     --example record_call_stems -- <seconds> <folder> [call source] [system-only]
//! ```
//!
//! Play something on this computer while it runs. The call source defaults to
//! "auto". On Windows that records the default output with no virtual cable. The
//! folder then has `call.wav`, `call.voice.wav` and `call.system.wav`. On a
//! computer with no microphone, add `system-only` as the fourth argument.
//!
//! Minutes keeps its state in `<folder>/minutes`, not in your own data folder. Only the
//! microphone mute of a recording is always in your home folder, and the end of each
//! recording deletes it. So this does not run while your microphone is muted there.

use minutes_core::config::{Config, SourcesConfig};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(seconds), Some(folder)) = (args.next(), args.next()) else {
        return Err(
            "usage: record_call_stems <seconds> <folder> [call source] [system-only]".into(),
        );
    };
    let seconds: u64 = seconds.parse()?;
    let folder = PathBuf::from(folder);
    std::fs::create_dir_all(folder.join("minutes"))?;
    let folder = std::path::absolute(folder)?;
    // Nothing else runs yet, so no other thread can read the environment now.
    std::env::set_var("MINUTES_DATA_DIR", folder.join("minutes"));

    let mut config = Config::default();
    config.live_transcript.recording_sidecar = false;
    config.recording.sources = Some(SourcesConfig {
        voice: Some("default".into()),
        call: Some(args.next().unwrap_or_else(|| "auto".into())),
    });

    if args.next().as_deref() == Some("system-only") {
        let path = folder.join("call.system.wav");
        record_system_only(&config, Duration::from_secs(seconds), &path)?;
        return print_levels("system", &path);
    }

    let muted = minutes_core::streaming::mic_mute_sentinel_path();
    if muted.exists() {
        return Err(format!(
            "the microphone of a recording is muted, and this would unmute it: {}",
            muted.display()
        )
        .into());
    }

    let stop = Arc::new(AtomicBool::new(false));
    let timer = Arc::clone(&stop);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(seconds));
        timer.store(true, Ordering::Release);
    });
    let recording = folder.join("call.wav");
    minutes_core::capture::record_to_wav(&recording, stop, &config)?;

    let stems = minutes_core::capture::stem_paths_for(&recording).ok_or("no stem paths")?;
    print_levels("voice", &stems.voice)?;
    print_levels("system", &stems.system)?;
    Ok(())
}

/// Writes the chunks of the call backend in the order of their index, as the
/// recorder does. A missing chunk becomes silence.
fn record_system_only(
    config: &Config,
    length: Duration,
    path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let source = config.recording.sources.as_ref();
    let source = source.and_then(|sources| sources.call.clone());
    let mut backend = minutes_core::system_audio_backend::system_audio_backend_for_config(
        config,
        source.unwrap_or_default(),
    )?;
    let (sink, chunks) = crossbeam_channel::bounded(64);
    let deadline = std::time::Instant::now() + length;
    let stream = backend.start(sink)?;
    println!("route: {:?}", stream.route());

    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)?;
    let mut expected = 0;
    while let Ok(chunk) = chunks.recv_deadline(deadline) {
        for _ in expected..chunk.index {
            println!("a chunk is missing before {}", chunk.index);
            (0..minutes_core::streaming::CHUNK_SAMPLES)
                .try_for_each(|_| writer.write_sample(0_i16))?;
        }
        expected = chunk.index + 1;
        for sample in chunk.samples {
            writer.write_sample((sample * 32_767.0) as i16)?;
        }
    }
    println!("lost: {}, route: {:?}", stream.has_error(), stream.route());
    Ok(writer.finalize()?)
}

/// One number per second: the level in dBFS, or `-` for digital silence.
fn print_levels(name: &str, path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let samples = hound::WavReader::open(path)?
        .into_samples::<i16>()
        .collect::<Result<Vec<_>, _>>()?;
    let levels: Vec<String> = samples
        .chunks(16_000)
        .map(|second| {
            let energy: f64 = second.iter().map(|&s| f64::from(s).powi(2)).sum();
            let rms = (energy / second.len() as f64).sqrt() / 32_768.0;
            if rms == 0.0 {
                "-".into()
            } else {
                format!("{:.0}", 20.0 * rms.log10())
            }
        })
        .collect();
    let seconds = samples.len() as f64 / 16_000.0;
    println!(
        "{name}: {seconds:.1} s, dBFS per second: {}",
        levels.join(" ")
    );
    Ok(())
}
