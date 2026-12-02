//! Headless smoke check (`surf --self-check`) for CI and packaged releases.
//!
//! Verifies that the installed `surf` binary locates its sibling `surf-vst-host`
//! helper, survives non-protocol stdout chatter, completes the IPC + shared-memory
//! audio round-trip, persists plugin state, and renders a non-silent WAV stem —
//! all without opening a GUI window or touching an audio device.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use surf_audio::Instrument;
use surf_plugin::client::{RenderNote, TEST_PLUGIN_EXTENSION, VstClient};

const SAMPLE_RATE: u32 = 48_000;

struct TempDir(PathBuf);

impl TempDir {
    fn create() -> Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("surf-self-check-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path)
            .with_context(|| format!("could not create temp dir {}", path.display()))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sibling_helper_name() -> &'static str {
    if cfg!(windows) {
        "surf-vst-host.exe"
    } else {
        "surf-vst-host"
    }
}

fn verify_sibling_helper_in_dir(dir: &Path) -> Result<()> {
    let helper_name = sibling_helper_name();
    let helper = dir.join(helper_name);
    if !helper.is_file() {
        bail!(
            "sibling VST helper missing at {} (package `surf` and `{helper_name}` together)",
            helper.display()
        );
    }
    Ok(())
}

pub fn run() -> Result<()> {
    let exe = std::env::current_exe().context("could not resolve current executable path")?;
    let exe_dir = exe
        .parent()
        .context("current executable path has no parent directory")?;
    verify_sibling_helper_in_dir(exe_dir)?;

    let dir = TempDir::create()?;
    let plugin = dir.path().join(format!("smoke.{TEST_PLUGIN_EXTENSION}"));
    let state_file = dir.path().join("state.bin");
    let wav_file = dir.path().join("stem.wav");

    std::fs::write(
        &plugin,
        r#"{"name":"SelfCheck Synth","default_gain":1.0,"stdout_noise":true}"#,
    )
    .context("could not write self-check plugin fixture")?;

    let mut client = VstClient::load_test(&plugin, SAMPLE_RATE, None)
        .context("failed to load sibling surf-vst-host")?;
    if client.name != "SelfCheck Synth" {
        bail!("unexpected helper plugin name: {:?}", client.name);
    }

    client.ping().context("helper ping failed")?;

    // Exercise live MIDI -> SHM -> audio ring round-trip.
    let mut instrument = client.instrument();
    instrument.note_on(0, 60, 110);
    let mut live_peak = 0.0f32;
    let mut buf = [0.0f32; 512];
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && live_peak < 0.01 {
        instrument.process(&mut buf, 256);
        for &s in &buf {
            live_peak = live_peak.max(s.abs());
        }
        if live_peak < 0.01 {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    instrument.all_notes_off();
    if live_peak < 0.01 {
        bail!("live shared-memory audio ring returned silence (peak {live_peak:.4})");
    }

    // Exercise state save + reload round-trip.
    let saved_bytes = client
        .save_state(&state_file)
        .context("helper save_state failed")?;
    if saved_bytes == 0 {
        bail!("helper save_state wrote 0 bytes");
    }
    client
        .load_state(&state_file)
        .context("helper load_state failed")?;

    // Exercise offline WAV render.
    let notes = vec![RenderNote {
        key: 60,
        velocity: 100,
        channel: 0,
        start: 0.0,
        end: 0.2,
    }];
    let (rendered_path, duration, render_peak) = client
        .render(&wav_file, notes, 0.25, SAMPLE_RATE, 0.1, Vec::new())
        .context("helper offline render failed")?;
    if render_peak < 0.01 {
        bail!("offline render produced silence (peak {render_peak:.4})");
    }
    let wav_bytes = std::fs::read(&wav_file)
        .with_context(|| format!("rendered WAV missing at {rendered_path}"))?;
    if wav_bytes.len() <= 44 || &wav_bytes[0..4] != b"RIFF" || &wav_bytes[8..12] != b"WAVE" {
        bail!(
            "rendered file is not a valid WAV ({} bytes)",
            wav_bytes.len()
        );
    }

    drop(instrument);
    drop(client);

    println!(
        "surf self-check passed (live_peak={live_peak:.3}, render_peak={render_peak:.3}, wav={duration:.2}s, state={saved_bytes}B)"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{TempDir, sibling_helper_name, verify_sibling_helper_in_dir};

    #[test]
    fn self_check_requires_helper_next_to_exe_not_in_parent() {
        let root = TempDir::create().unwrap();
        let nested = root.path().join("pkg");
        std::fs::create_dir_all(&nested).unwrap();

        // A stray helper only in the parent directory must NOT satisfy the
        // packaged sibling check.
        std::fs::write(root.path().join(sibling_helper_name()), b"stub").unwrap();
        let err = verify_sibling_helper_in_dir(&nested).unwrap_err();
        assert!(
            err.to_string().contains("sibling VST helper missing"),
            "unexpected error: {err:#}"
        );

        // Once the sibling helper is placed in the package directory itself,
        // the check passes.
        std::fs::write(nested.join(sibling_helper_name()), b"stub").unwrap();
        verify_sibling_helper_in_dir(&nested).unwrap();
    }
}
