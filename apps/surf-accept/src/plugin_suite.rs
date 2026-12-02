//! Stage 3: End-to-end real-plugin acceptance suite.
//!
//! Exercises the real out-of-process `surf-vst-host` pipeline against a real
//! VST3/VST2 plugin installed on the machine:
//!   1. Scan discovery (`scan_plugin_paths` + `--scan-dir`)
//!   2. Load & ping latency (`VstClient::load`)
//!   3. Live SHM audio peak & heartbeat
//!   4. Plugin state save & reload round-trip
//!   5. Offline WAV render (`Song::demo()`)
//!   6. Plugin editor open/close lifecycle (optional via `--no-editor`)
//!   7. Multi-track `Session` host sharing, `.surf` save, and crash recovery

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use surf_audio::Instrument;
use surf_core::song::Song;
use surf_plugin::client::{RenderNote, VstClient};
use surf_plugin::scan;
use surf_ui::session::{SaveOutcome, Saved, Session};

use crate::report::{CaseResult, CaseStatus};
use crate::ui_capture::{force_kill_pid, sanitize_name};

const SAMPLE_RATE: u32 = 48_000;
const BLOCK_FRAMES: usize = 512;
const SILENCE_FLOOR: f32 = 0.005;

#[derive(Clone, Debug)]
pub struct PluginSuiteConfig {
    pub plugins: Vec<PathBuf>,
    pub state_path: Option<PathBuf>,
    pub scan_dirs: Vec<PathBuf>,
    pub out_dir: PathBuf,
    pub allow_silence: bool,
    pub has_audio_output: bool,
    pub open_editor: bool,
    pub load_timeout: Duration,
}

/// Run plugin discovery + the 7-step acceptance chain for each configured plugin.
pub fn run_plugin_suite(cfg: &PluginSuiteConfig) -> Vec<CaseResult> {
    let mut results = Vec::new();

    // Step 0: Scan installed plugins across standard roots + any --scan-dir roots.
    let scan_start = Instant::now();
    let mut discovered = scan::scan_plugin_paths();
    for dir in &cfg.scan_dirs {
        discovered.extend(scan::scan_folder(dir));
    }
    discovered.sort_by(|a, b| a.path.cmp(&b.path));
    discovered.dedup_by(|a, b| a.path == b.path);

    let sample_names: Vec<String> = discovered
        .iter()
        .take(6)
        .map(|p| {
            let kind = if p.vst2 { "VST2" } else { "VST3" };
            format!("{} ({kind})", p.name)
        })
        .collect();
    let scan_detail = if discovered.is_empty() {
        "0 plugins found in standard folders".to_string()
    } else {
        format!(
            "{} plugins found: {}{}",
            discovered.len(),
            sample_names.join(", "),
            if discovered.len() > 6 { ", ..." } else { "" }
        )
    };
    results.push(CaseResult {
        id: "plugin.scan".into(),
        stage: "plugin".into(),
        status: CaseStatus::Pass,
        duration_ms: scan_start.elapsed().as_millis() as u64,
        detail: scan_detail,
        artifact: None,
    });

    if cfg.plugins.is_empty() {
        results.push(CaseResult {
            id: "plugin.e2e".into(),
            stage: "plugin".into(),
            status: CaseStatus::Skip,
            duration_ms: 0,
            detail: "no --plugin specified (pass --plugin <path> to run real-plugin verification)"
                .into(),
            artifact: None,
        });
        return results;
    }

    for (idx, plugin) in cfg.plugins.iter().enumerate() {
        let prefix = if cfg.plugins.len() == 1 {
            "plugin".to_string()
        } else {
            let stem = plugin.file_stem().and_then(|s| s.to_str()).unwrap_or("vst");
            format!("plugin.{}_{}", idx + 1, sanitize_name(stem))
        };
        let state = if cfg.plugins.len() == 1 {
            cfg.state_path.as_deref()
        } else {
            None
        };
        run_one_plugin(cfg, &prefix, plugin, state, &mut results);
    }

    results
}

fn run_one_plugin(
    cfg: &PluginSuiteConfig,
    prefix: &str,
    plugin: &Path,
    state: Option<&Path>,
    out: &mut Vec<CaseResult>,
) {
    let tmp_dir = cfg.out_dir.join(".tmp-plugin").join(sanitize_name(prefix));
    let _ = fs::create_dir_all(&tmp_dir);

    // 1. Load & ping.
    let load_start = Instant::now();
    let mut client = match VstClient::load(plugin, SAMPLE_RATE, state) {
        Ok(mut client) => {
            if let Some(state_path) = state
                && !client.state_restored()
            {
                out.push(CaseResult {
                    id: format!("{prefix}.load_and_ping"),
                    stage: "plugin".into(),
                    status: CaseStatus::Fail,
                    duration_ms: load_start.elapsed().as_millis() as u64,
                    detail: format!(
                        "loaded '{}' (helper pid {}) but preset state restore failed for {}",
                        client.name,
                        client.pid(),
                        state_path.display()
                    ),
                    artifact: None,
                });
                let _ = fs::remove_dir_all(&tmp_dir);
                return;
            }
            match client.ping() {
                Ok(()) => {
                    out.push(CaseResult {
                        id: format!("{prefix}.load_and_ping"),
                        stage: "plugin".into(),
                        status: CaseStatus::Pass,
                        duration_ms: load_start.elapsed().as_millis() as u64,
                        detail: format!(
                            "loaded '{}' (helper pid {}) and ping OK{}",
                            client.name,
                            client.pid(),
                            if state.is_some() {
                                " with preset state"
                            } else {
                                ""
                            }
                        ),
                        artifact: None,
                    });
                    client
                }
                Err(err) => {
                    out.push(CaseResult {
                        id: format!("{prefix}.load_and_ping"),
                        stage: "plugin".into(),
                        status: CaseStatus::Fail,
                        duration_ms: load_start.elapsed().as_millis() as u64,
                        detail: format!("loaded '{}' but ping failed: {err:#}", client.name),
                        artifact: None,
                    });
                    let _ = fs::remove_dir_all(&tmp_dir);
                    return;
                }
            }
        }
        Err(err) => {
            out.push(CaseResult {
                id: format!("{prefix}.load_and_ping"),
                stage: "plugin".into(),
                status: CaseStatus::Fail,
                duration_ms: load_start.elapsed().as_millis() as u64,
                detail: format!("VstClient::load({}) failed: {err:#}", plugin.display()),
                artifact: None,
            });
            let _ = fs::remove_dir_all(&tmp_dir);
            return;
        }
    };

    // 2. Live SHM audio peak & heartbeat.
    let live_start = Instant::now();
    match run_live_audio_check(&mut client, cfg.allow_silence) {
        Ok((peak, beats_delta)) => out.push(CaseResult {
            id: format!("{prefix}.live_audio"),
            stage: "plugin".into(),
            status: CaseStatus::Pass,
            duration_ms: live_start.elapsed().as_millis() as u64,
            detail: format!(
                "peak={:.4} ({:.1}%), heartbeat +{beats_delta} beats{}",
                peak,
                peak * 100.0,
                if peak < SILENCE_FLOOR && cfg.allow_silence {
                    " (silence allowed)"
                } else {
                    ""
                }
            ),
            artifact: None,
        }),
        Err(err) => out.push(CaseResult {
            id: format!("{prefix}.live_audio"),
            stage: "plugin".into(),
            status: CaseStatus::Fail,
            duration_ms: live_start.elapsed().as_millis() as u64,
            detail: format!("{err:#}"),
            artifact: None,
        }),
    }

    // 3. Editor open / ping / close / ping lifecycle (optional).
    if cfg.open_editor {
        let ed_start = Instant::now();
        match run_editor_lifecycle_check(&mut client) {
            Ok(detail) => out.push(CaseResult {
                id: format!("{prefix}.editor_lifecycle"),
                stage: "plugin".into(),
                status: CaseStatus::Pass,
                duration_ms: ed_start.elapsed().as_millis() as u64,
                detail,
                artifact: None,
            }),
            Err(err) => out.push(CaseResult {
                id: format!("{prefix}.editor_lifecycle"),
                stage: "plugin".into(),
                status: CaseStatus::Fail,
                duration_ms: ed_start.elapsed().as_millis() as u64,
                detail: format!("{err:#}"),
                artifact: None,
            }),
        }
    } else {
        out.push(CaseResult {
            id: format!("{prefix}.editor_lifecycle"),
            stage: "plugin".into(),
            status: CaseStatus::Skip,
            duration_ms: 0,
            detail: "skipped via --no-editor".into(),
            artifact: None,
        });
    }

    // 4. State save & reload round-trip.
    let saved_state_path = tmp_dir.join("saved.vststate");
    let state_start = Instant::now();
    match run_state_roundtrip_check(&mut client, plugin, &saved_state_path) {
        Ok(bytes) => out.push(CaseResult {
            id: format!("{prefix}.state_roundtrip"),
            stage: "plugin".into(),
            status: CaseStatus::Pass,
            duration_ms: state_start.elapsed().as_millis() as u64,
            detail: format!("saved {bytes} bytes and reloaded cleanly in fresh helper"),
            artifact: None,
        }),
        Err(err) => out.push(CaseResult {
            id: format!("{prefix}.state_roundtrip"),
            stage: "plugin".into(),
            status: CaseStatus::Fail,
            duration_ms: state_start.elapsed().as_millis() as u64,
            detail: format!("{err:#}"),
            artifact: None,
        }),
    }

    // 5. Offline WAV render.
    let wav_dir = cfg.out_dir.join("wav");
    let _ = fs::create_dir_all(&wav_dir);
    let wav_name = wav_file_name(prefix, plugin);
    let wav_path = wav_dir.join(&wav_name);
    let rel_wav = format!("wav/{wav_name}");
    let wav_start = Instant::now();
    match run_wav_render_check(&mut client, &wav_path, cfg.allow_silence) {
        Ok((duration_secs, peak, samples)) => out.push(CaseResult {
            id: format!("{prefix}.wav_render"),
            stage: "plugin".into(),
            status: CaseStatus::Pass,
            duration_ms: wav_start.elapsed().as_millis() as u64,
            detail: format!(
                "{duration_secs:.2}s, {samples} samples, peak={peak:.4} ({:.1}%){}",
                peak * 100.0,
                if peak < SILENCE_FLOOR && cfg.allow_silence {
                    " (silence allowed)"
                } else {
                    ""
                }
            ),
            artifact: Some(rel_wav),
        }),
        Err(err) => out.push(CaseResult {
            id: format!("{prefix}.wav_render"),
            stage: "plugin".into(),
            status: CaseStatus::Fail,
            duration_ms: wav_start.elapsed().as_millis() as u64,
            detail: format!("{err:#}"),
            artifact: wav_path.exists().then_some(rel_wav),
        }),
    }

    // Release the standalone client before spinning up a multi-track Session.
    drop(client);

    // 6. Multi-track Session sharing, `.surf` save, and helper crash recovery.
    let session_start = Instant::now();
    let surf_path = tmp_dir.join("multi-track.surf");
    match run_session_multi_track_and_crash_check(
        plugin,
        &surf_path,
        cfg.load_timeout,
        cfg.allow_silence,
        cfg.has_audio_output,
    ) {
        Ok(detail) => out.push(CaseResult {
            id: format!("{prefix}.session_and_crash_recovery"),
            stage: "plugin".into(),
            status: CaseStatus::Pass,
            duration_ms: session_start.elapsed().as_millis() as u64,
            detail,
            artifact: None,
        }),
        Err(err) => out.push(CaseResult {
            id: format!("{prefix}.session_and_crash_recovery"),
            stage: "plugin".into(),
            status: CaseStatus::Fail,
            duration_ms: session_start.elapsed().as_millis() as u64,
            detail: format!("{err:#}"),
            artifact: None,
        }),
    }

    let _ = fs::remove_dir_all(&tmp_dir);
}

fn run_live_audio_check(client: &mut VstClient, allow_silence: bool) -> Result<(f32, u64)> {
    let beats_before = client.heartbeat_count();
    let mut inst = client.instrument();
    let mut buf = vec![0.0f32; BLOCK_FRAMES * 2];

    // Warm up two blocks, trigger C-major triad, then render 1 second paced at
    // real-time sample rate so plugins keep up without artificial underruns.
    for _ in 0..2 {
        inst.process(&mut buf, BLOCK_FRAMES);
        std::thread::sleep(Duration::from_secs_f64(
            BLOCK_FRAMES as f64 / SAMPLE_RATE as f64,
        ));
    }
    for &key in &[60u8, 64, 67] {
        inst.note_on(0, key, 100);
    }

    let blocks = (SAMPLE_RATE as usize) / BLOCK_FRAMES;
    let loop_start = Instant::now();
    let mut peak = 0.0f32;
    for i in 0..blocks {
        if i == blocks / 2 {
            for &key in &[60u8, 64, 67] {
                inst.note_off(0, key);
            }
        }
        buf.fill(0.0);
        inst.process(&mut buf, BLOCK_FRAMES);
        for &s in &buf {
            peak = peak.max(s.abs());
        }
        let next_tick = loop_start
            + Duration::from_secs_f64(((i + 1) * BLOCK_FRAMES) as f64 / SAMPLE_RATE as f64);
        if let Some(remaining) = next_tick.checked_duration_since(Instant::now()) {
            std::thread::sleep(remaining);
        }
    }

    let beats_after = client.heartbeat_count();
    let alive = client.is_alive();
    if !alive {
        bail!("helper died or heartbeat stalled during live SHM playback");
    }
    if beats_after <= beats_before {
        bail!(
            "helper audio heartbeat did not advance during live SHM playback (before={beats_before}, after={beats_after})"
        );
    }
    if !allow_silence && peak < SILENCE_FLOOR {
        bail!(
            "live audio silent (peak={peak:.4} < {SILENCE_FLOOR}); pass --state <file> with a loaded patch or --allow-silence for empty sampler racks"
        );
    }
    Ok((peak, beats_after - beats_before))
}

fn run_editor_lifecycle_check(client: &mut VstClient) -> Result<String> {
    client.open_editor().context("open_editor")?;
    std::thread::sleep(Duration::from_millis(1200));
    if !client.editor_open() {
        bail!("plugin editor closed immediately after open_editor (editor_open() == false)");
    }
    client.ping().context("ping while editor is open")?;
    if !client.editor_open() {
        bail!("plugin editor closed during open-editor ping (editor_open() == false)");
    }
    client.close_editor().context("close_editor")?;
    std::thread::sleep(Duration::from_millis(200));
    client.ping().context("ping after editor closed")?;
    Ok("open_editor (verified open) -> ping -> close_editor -> ping OK".into())
}

fn run_state_roundtrip_check(
    client: &mut VstClient,
    plugin: &Path,
    state_path: &Path,
) -> Result<usize> {
    let bytes = client
        .save_state(state_path)
        .with_context(|| format!("save_state to {}", state_path.display()))?;
    if !state_path.exists() {
        bail!(
            "save_state succeeded but {} does not exist",
            state_path.display()
        );
    }
    let mut reloaded = VstClient::load(plugin, SAMPLE_RATE, Some(state_path))
        .context("reload plugin with saved state")?;
    if !reloaded.state_restored() {
        bail!(
            "reloaded helper did not confirm startup state restoration for {}",
            state_path.display()
        );
    }
    reloaded.ping().context("ping reloaded helper")?;
    Ok(bytes)
}

fn run_wav_render_check(
    client: &mut VstClient,
    wav_path: &Path,
    allow_silence: bool,
) -> Result<(f64, f32, usize)> {
    let timeline = Song::demo().timeline();
    let notes: Vec<RenderNote> = timeline
        .notes
        .iter()
        .take(24)
        .map(|n| RenderNote {
            channel: 0,
            key: n.key,
            velocity: n.velocity,
            start: n.start,
            end: n.end,
        })
        .collect();
    let duration = notes.iter().map(|n| n.end).fold(1.0_f64, f64::max).min(6.0);
    const TAIL_SECS: f64 = 0.5;

    let (_out, rendered_secs, reported_peak) = client
        .render(
            wav_path,
            notes,
            duration,
            SAMPLE_RATE,
            TAIL_SECS,
            Vec::new(),
        )
        .with_context(|| format!("offline render to {}", wav_path.display()))?;

    let mut reader = hound::WavReader::open(wav_path)
        .with_context(|| format!("open rendered WAV {}", wav_path.display()))?;
    let spec = reader.spec();
    if spec.channels != 2 || spec.sample_rate != SAMPLE_RATE {
        bail!(
            "unexpected WAV spec: {} ch @ {} Hz (expected 2 ch @ {} Hz)",
            spec.channels,
            spec.sample_rate,
            SAMPLE_RATE
        );
    }

    let mut sample_count = 0usize;
    let mut measured_peak = 0.0f32;
    match spec.sample_format {
        hound::SampleFormat::Float => {
            for s in reader.samples::<f32>() {
                let v = s.context("read float WAV sample")?;
                measured_peak = measured_peak.max(v.abs());
                sample_count += 1;
            }
        }
        hound::SampleFormat::Int => {
            let scale = ((1i64 << (spec.bits_per_sample.saturating_sub(1))) as f32).max(1.0);
            for s in reader.samples::<i32>() {
                let v = s.context("read int WAV sample")? as f32 / scale;
                measured_peak = measured_peak.max(v.abs());
                sample_count += 1;
            }
        }
    }

    let channels = spec.channels as usize;
    if sample_count == 0 || !sample_count.is_multiple_of(channels) {
        bail!("rendered WAV has invalid sample count ({sample_count} samples for {channels} ch)");
    }
    let decoded_frames = sample_count / channels;
    let expected_frames = ((duration + TAIL_SECS) * SAMPLE_RATE as f64).ceil() as usize;
    if decoded_frames < expected_frames {
        bail!(
            "rendered WAV truncated: decoded {decoded_frames} frames < expected {expected_frames} frames ({duration:.2}s + {TAIL_SECS:.2}s tail @ {SAMPLE_RATE} Hz)"
        );
    }
    // Judge the WAV artifact strictly by the independently decoded samples so a
    // helper-reported peak cannot mask a silent output file.
    if !allow_silence && measured_peak < SILENCE_FLOOR {
        bail!(
            "rendered WAV silent (decoded_peak={measured_peak:.4} < {SILENCE_FLOOR}, helper_reported_peak={reported_peak:.4}); pass --state <file> or --allow-silence"
        );
    }
    Ok((rendered_secs, measured_peak, sample_count))
}

fn run_session_multi_track_and_crash_check(
    plugin: &Path,
    surf_path: &Path,
    load_timeout: Duration,
    allow_silence: bool,
    has_audio_output: bool,
) -> Result<String> {
    let mut session = Session::new();
    if session.audio.is_silent() && (!allow_silence || has_audio_output) {
        bail!(
            "Session audio engine fell back to silent clock (usable audio output stream failed to open); check your audio output device or driver"
        );
    }
    session.load_demo();

    // Ensure at least two tracks exist and assign both to the same plugin.
    while session.project.tracks.len() < 2 {
        let mut track = session.project.tracks[0].clone();
        track.id = session.project.alloc();
        track.name = format!("Track {}", session.project.tracks.len() + 1);
        track.channel = (session.project.tracks.len() as u8).min(15);
        track.regions.clear();
        let idx = session.project.tracks.len();
        session.apply(
            "Add Track",
            surf_core::edit::Edit::AddTrack { index: idx, track },
        );
    }
    let track0 = session.project.tracks[0].id;
    let track1 = session.project.tracks[1].id;
    let plugin_buf = plugin.to_path_buf();

    session.set_instrument(track0, Some(plugin_buf.clone()));
    session.set_instrument(track1, Some(plugin_buf.clone()));

    // `VstClient::load` enforces `load_timeout` via `set_load_timeout_override`
    // and kills/reaps the helper before returning an error; give `Session` a
    // short grace window beyond `load_timeout` so the background loader finishes
    // reaping the helper cleanly before we return.
    let deadline = Instant::now() + load_timeout + Duration::from_secs(5);
    while session.is_loading_plugins() {
        session.tick();
        if Instant::now() >= deadline {
            bail!(
                "timed out after {:.1}s waiting for Session async plugin load to finish",
                load_timeout.as_secs_f64()
            );
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    session.tick();

    if session.rack.hosts.len() != 1 {
        bail!(
            "expected 1 shared plugin host for 2 tracks, found {} (status: {})",
            session.rack.hosts.len(),
            session.status
        );
    }

    let helper_pid = session.rack.hosts[0]
        .pid()
        .ok_or_else(|| anyhow!("shared plugin host did not expose helper PID"))?;

    // Save `.surf` project asynchronously (capturing plugin state off the UI thread).
    match session.save_project_to(surf_path.to_path_buf()) {
        Saved::Yes => {}
        Saved::Pending => {
            let save_deadline = Instant::now() + Duration::from_secs(30);
            loop {
                session.tick();
                if let Some(outcome) = session.take_save_outcome() {
                    if !matches!(
                        outcome,
                        SaveOutcome::Saved | SaveOutcome::SavedWithPendingEdits
                    ) {
                        bail!(
                            "async .surf save ended with {outcome:?} (status: {})",
                            session.status
                        );
                    }
                    break;
                }
                if Instant::now() >= save_deadline {
                    bail!("timed out waiting for async .surf save");
                }
                std::thread::sleep(Duration::from_millis(30));
            }
        }
        other => bail!(
            "save_project_to returned {other:?} (status: {})",
            session.status
        ),
    }

    let saved_bytes = fs::metadata(surf_path)
        .with_context(|| format!("stat saved project {}", surf_path.display()))?
        .len();

    // Now hard-kill the helper PID and assert Session detects the crash and falls back cleanly.
    force_kill_pid(helper_pid).with_context(|| format!("kill helper pid {helper_pid}"))?;

    let recover_deadline = Instant::now() + Duration::from_secs(10);
    while !session.rack.hosts.is_empty() {
        session.tick();
        if Instant::now() >= recover_deadline {
            bail!(
                "Session did not detect helper crash (pid {helper_pid}) within 10s; hosts remaining: {}",
                session.rack.hosts.len()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    if !session.rack.failed.contains(&plugin_buf) {
        bail!("crashed plugin was dropped from rack.hosts but not marked in rack.failed");
    }

    Ok(format!(
        "2 tracks shared 1 helper (pid {helper_pid}), saved .surf ({saved_bytes} B), killed helper -> Session recovered to built-in piano"
    ))
}

fn wav_file_name(prefix: &str, plugin: &Path) -> String {
    if prefix == "plugin" {
        let stem = plugin
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("plugin");
        format!("{}.wav", sanitize_name(stem))
    } else {
        format!("{}.wav", sanitize_name(prefix))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_file_name_avoids_collisions_for_same_stem_plugins() {
        let vst3 = Path::new("/VST3/Kontakt 8.vst3");
        let vst2 = Path::new("/VST2/Kontakt 8.dll");
        assert_eq!(wav_file_name("plugin", vst3), "kontakt-8.wav");
        let a = wav_file_name("plugin.1_kontakt-8", vst3);
        let b = wav_file_name("plugin.2_kontakt-8", vst2);
        assert_ne!(a, b);
        assert_eq!(a, "plugin-1_kontakt-8.wav");
        assert_eq!(b, "plugin-2_kontakt-8.wav");
    }
}
