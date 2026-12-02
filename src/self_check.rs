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
use surf_audio::render::{RenderOptions, render_with_instrument};
use surf_audio::soundfont::{SoundFontBank, synthetic_gm_test_sf2, synthetic_test_sf2};
use surf_core::document::Document;
use surf_core::project::{Note, Project, Region, Track};
use surf_core::song::{
    CC_SUSTAIN, DRUM_CHANNEL, Hand, Tempo, TempoCurve, TimedControl, TimedNote, Timeline,
};
use surf_core::visual::{AspectPreset, VisualColorMode, VisualConfig, VisualTheme};
use surf_plugin::client::{RenderNote, TEST_PLUGIN_EXTENSION, VstClient};
use surf_visual::{ActiveBackend, RendererBackend, StageRenderer, export::write_png};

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

    let (sf_live_peak, sf_render_peak) =
        verify_soundfont_engine(dir.path()).context("SoundFont 2 self-check failed")?;
    let tempo_err_ms = verify_hands_and_tempo_curves(dir.path())
        .context("hands & tempo curves self-check failed")?;
    let visual_backend =
        verify_visual_renderer(dir.path()).context("visual stage renderer self-check failed")?;

    println!(
        "surf self-check passed (live_peak={live_peak:.3}, render_peak={render_peak:.3}, sf_peak={sf_live_peak:.3}, sf_render={sf_render_peak:.3}, tempo_err={tempo_err_ms:.2}ms, visual={}, wav={duration:.2}s, state={saved_bytes}B)",
        visual_backend.short_label()
    );
    Ok(())
}

fn verify_soundfont_engine(dir: &Path) -> Result<(f32, f32)> {
    let sf2 = synthetic_test_sf2();
    let bank = SoundFontBank::from_bytes("SelfCheck Piano", &sf2)
        .context("failed to parse synthetic SoundFont 2 bank")?;
    let mut inst = bank
        .instantiate(SAMPLE_RATE)
        .context("failed to instantiate SoundFont instrument")?;

    // Exercise live SoundFont playback with CC 64 sustain holding past note-off.
    // Discard ~170 ms (> the synthetic bank's ~62 ms release) before measuring
    // so broken CC 64 handling cannot pass on the normal release tail.
    let mut buf = [0.0f32; 512];
    inst.set_sustain(0, true);
    inst.note_on(0, 60, 110);
    for _ in 0..2 {
        inst.process(&mut buf, 256);
    }
    inst.note_off(0, 60);
    for _ in 0..32 {
        inst.process(&mut buf, 256);
    }
    let mut sf_live_peak = 0.0f32;
    for _ in 0..8 {
        inst.process(&mut buf, 256);
        for &s in &buf {
            sf_live_peak = sf_live_peak.max(s.abs());
        }
    }
    if sf_live_peak < 0.01 {
        bail!("SoundFont live sustain produced silence past release tail (peak {sf_live_peak:.4})");
    }
    // Releasing the sustain pedal must let the held note decay cleanly.
    inst.set_sustain(0, false);
    for _ in 0..32 {
        inst.process(&mut buf, 256);
    }
    let mut sf_released_peak = 0.0f32;
    for _ in 0..8 {
        inst.process(&mut buf, 256);
        for &s in &buf {
            sf_released_peak = sf_released_peak.max(s.abs());
        }
    }
    inst.all_notes_off();
    if sf_released_peak >= sf_live_peak * 0.25 {
        bail!(
            "SoundFont sustain pedal release did not decay (sustained={sf_live_peak:.4}, released={sf_released_peak:.4})"
        );
    }

    // Exercise offline WAV render with SoundFont + CC 64 sustain.
    let timeline = Timeline {
        notes: vec![TimedNote {
            key: 60,
            velocity: 100,
            channel: 0,
            track: 0,
            track_id: 0,
            start: 0.0,
            end: 0.12,
            hand: None,
            voice: 0,
        }],
        controls: vec![
            TimedControl {
                controller: CC_SUSTAIN,
                value: 127,
                channel: 0,
                track: 0,
                track_id: 0,
                time: 0.0,
            },
            TimedControl {
                controller: CC_SUSTAIN,
                value: 0,
                channel: 0,
                track: 0,
                track_id: 0,
                time: 0.25,
            },
        ],
        duration: 0.3,
    };
    let sf_wav = dir.join("sf2-stem.wav");
    let mut offline = bank
        .instantiate(SAMPLE_RATE)
        .context("failed to instantiate offline SoundFont instrument")?;
    let report = render_with_instrument(
        &timeline,
        &mut offline,
        &sf_wav,
        &RenderOptions {
            sample_rate: SAMPLE_RATE,
            tail_secs: 0.1,
            gain: 1.0,
        },
    )
    .context("SoundFont offline WAV render failed")?;
    if report.peak < 0.01 {
        bail!(
            "SoundFont offline render produced silence (peak {:.4})",
            report.peak
        );
    }
    let wav_bytes = std::fs::read(&sf_wav)
        .with_context(|| format!("SoundFont WAV missing at {}", sf_wav.display()))?;
    if wav_bytes.len() <= 44 || &wav_bytes[0..4] != b"RIFF" || &wav_bytes[8..12] != b"WAVE" {
        bail!(
            "SoundFont rendered file is not a valid WAV ({} bytes)",
            wav_bytes.len()
        );
    }

    // Exercise multi-preset GM SoundFont program selection (melodic + channel 10 drums)
    // and SMF Bank Select + Program Change round-trip.
    let gm_sf2 = synthetic_gm_test_sf2();
    let gm_bank = SoundFontBank::from_bytes("SelfCheck GM", &gm_sf2)
        .context("failed to parse synthetic GM SoundFont 2 bank")?;
    if !gm_bank.has_percussion_bank() {
        bail!("synthetic GM SoundFont missing bank 128 percussion preset");
    }
    let mut gm_inst = gm_bank
        .instantiate(SAMPLE_RATE)
        .context("failed to instantiate GM SoundFont instrument")?;
    gm_inst.program_change(0, 0, 40);
    gm_inst.note_on(0, 60, 100);
    let mut violin_peak = 0.0f32;
    for _ in 0..4 {
        gm_inst.process(&mut buf, 256);
        for &s in &buf {
            violin_peak = violin_peak.max(s.abs());
        }
    }
    gm_inst.all_notes_off();
    if violin_peak < 0.01 {
        bail!("GM SoundFont melodic program 40 produced silence (peak {violin_peak:.4})");
    }

    gm_inst.program_change(DRUM_CHANNEL, 0, 0);
    gm_inst.note_on(DRUM_CHANNEL, 36, 110);
    let mut drum_peak = 0.0f32;
    for _ in 0..4 {
        gm_inst.process(&mut buf, 256);
        for &s in &buf {
            drum_peak = drum_peak.max(s.abs());
        }
    }
    gm_inst.all_notes_off();
    if drum_peak < 0.01 {
        bail!("GM SoundFont channel 10 drum kit produced silence (peak {drum_peak:.4})");
    }

    let mut gm_proj = Project::empty();
    gm_proj.tracks[0].program = 40;
    gm_proj.tracks[0].bank = 0;
    let gm_reg = gm_proj.alloc();
    let gm_note = gm_proj.alloc();
    gm_proj.tracks[0].regions.push(Region {
        id: gm_reg,
        name: "Violin".to_string(),
        start: 0,
        len: 480,
        notes: vec![Note {
            id: gm_note,
            key: 64,
            velocity: 96,
            start: 0,
            len: 480,
            hand: None,
            voice: 0,
        }],
        controls: Vec::new(),
    });
    let smf_bytes =
        surf_midi::smf::to_bytes(&gm_proj.to_song()).context("failed to encode GM SMF")?;
    let reloaded =
        surf_midi::smf::from_bytes(&smf_bytes, "gm-check").context("failed to decode GM SMF")?;
    if reloaded.channel_programs.get(&0) != Some(&(0, 40)) {
        bail!(
            "GM Program Change did not round-trip through SMF: {:?}",
            reloaded.channel_programs
        );
    }

    Ok((sf_live_peak, report.peak))
}

fn verify_hands_and_tempo_curves(dir: &Path) -> Result<f64> {
    let mut project = Project::empty();
    project.name = "SelfCheck Phase 4C".to_string();
    project.tempos = vec![Tempo::ramp(0, 60.0), Tempo::step(1920, 120.0)];

    let r_id = project.alloc();
    let n1_id = project.alloc();
    let n2_id = project.alloc();
    let t_id = project.alloc();
    project.tracks = vec![Track {
        id: t_id,
        name: "Grand Piano".to_string(),
        channel: 0,
        color: 0,
        hand: Some(Hand::Right),
        mute: false,
        solo: false,
        volume: 0.85,
        instrument: Default::default(),
        bank: 0,
        program: 0,
        regions: vec![Region {
            id: r_id,
            name: "Rubato".to_string(),
            start: 0,
            len: 2880,
            notes: vec![
                Note {
                    id: n1_id,
                    key: 48,
                    velocity: 96,
                    start: 0,
                    len: 480,
                    hand: Some(Hand::Left),
                    voice: 2,
                },
                Note {
                    id: n2_id,
                    key: 72,
                    velocity: 108,
                    start: 1920,
                    len: 480,
                    hand: None,
                    voice: 1,
                },
            ],
            controls: Vec::new(),
        }],
    }];

    // 1. `.surf` v3 round-trip preserves track hand, note hand/voice, and ramp curve.
    let surf_path = dir.join("phase4c.surf");
    let doc = Document {
        project: project.clone(),
        plugin_states: Default::default(),
    };
    doc.save(&surf_path).context("failed to save v3 .surf")?;
    let loaded = Document::load(&surf_path)
        .context("failed to reload v3 .surf")?
        .project;
    if loaded.tracks[0].hand != Some(Hand::Right) {
        bail!("track hand did not round-trip");
    }
    if loaded.tracks[0].regions[0].notes[0].hand != Some(Hand::Left)
        || loaded.tracks[0].regions[0].notes[0].voice != 2
        || loaded.tracks[0].regions[0].notes[1].voice != 1
    {
        bail!("note hand/voice did not round-trip");
    }
    if loaded.tempos.len() != 2 || loaded.tempos[0].curve != TempoCurve::Ramp {
        bail!("tempo ramp curve did not round-trip");
    }

    // 2. Discretized SMF export matches analytic ramp timing within 5 ms.
    let analytic = loaded.tick_to_sec(1920);
    let smf_bytes =
        surf_midi::smf::to_bytes(&loaded.to_song()).context("failed to encode ramp SMF")?;
    let reloaded_song =
        surf_midi::smf::from_bytes(&smf_bytes, "phase4c").context("failed to decode ramp SMF")?;
    let smf_sec = reloaded_song.tick_to_sec(1920);
    let err_ms = (smf_sec - analytic).abs() * 1000.0;
    if err_ms > 5.0 {
        bail!(
            "SMF ramp discretization drifted by {err_ms:.2} ms (analytic={analytic:.4}s, smf={smf_sec:.4}s)"
        );
    }

    // 3. Offline render under the ramp tempo curve produces a valid non-silent WAV.
    let ramp_wav = dir.join("phase4c-ramp.wav");
    let mut piano = surf_audio::synth::Synth::new(SAMPLE_RATE as f32);
    let report = render_with_instrument(
        &loaded.timeline(),
        &mut piano,
        &ramp_wav,
        &RenderOptions {
            sample_rate: SAMPLE_RATE,
            tail_secs: 0.1,
            gain: 1.0,
        },
    )
    .context("ramp-tempo offline WAV render failed")?;
    if report.peak < 0.01 {
        bail!("ramp-tempo offline render produced silence");
    }

    Ok(err_ms)
}

fn verify_visual_renderer(dir: &Path) -> Result<ActiveBackend> {
    let mut project = Project::from_song(&surf_core::song::Song::demo());
    project.visual = VisualConfig {
        aspect: AspectPreset::Landscape16x9,
        theme: VisualTheme::Obsidian,
        color_mode: VisualColorMode::ByHand,
        ..VisualConfig::default()
    };

    // 1. `.surf` v5 round-trip preserves VisualConfig.
    let v5_path = dir.join("phase4d.surf");
    Document {
        project: project.clone(),
        plugin_states: Default::default(),
    }
    .save(&v5_path)
    .context("failed to save v5 .surf")?;
    let loaded = Document::load(&v5_path)
        .context("failed to reload v5 .surf")?
        .project;
    if loaded.visual != project.visual {
        bail!("VisualConfig did not round-trip through .surf v5");
    }

    // 2. Render both 16:9 landscape and 9:16 portrait frames and validate PNG output.
    let mut landscape = StageRenderer::new(320, 180, RendererBackend::Auto)
        .context("failed to create 16:9 StageRenderer")?;
    let backend = landscape.backend().clone();
    let rgba_16x9 = landscape
        .render_project_frame(&loaded, 2.5, &loaded.visual)
        .context("failed to render 16:9 frame")?;
    let png_16x9 = dir.join("stage-16x9.png");
    write_png(&png_16x9, 320, 180, &rgba_16x9).context("failed to write 16:9 PNG")?;
    let png_bytes = std::fs::read(&png_16x9)?;
    if png_bytes.len() < 128 || &png_bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        bail!("invalid 16:9 PNG output ({} bytes)", png_bytes.len());
    }
    let avg_luma: f64 = rgba_16x9
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| 0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64)
        .sum::<f64>()
        / (320.0 * 180.0);
    if !(avg_luma > 3.0 && avg_luma < 245.0) {
        bail!("16:9 stage render has unexpected luminance: {avg_luma:.2}");
    }

    let mut portrait_cfg = loaded.visual.clone();
    portrait_cfg.aspect = AspectPreset::Portrait9x16;
    portrait_cfg.theme = VisualTheme::Aurora;
    let mut portrait = StageRenderer::new(180, 320, RendererBackend::Auto)
        .context("failed to create 9:16 StageRenderer")?;
    let rgba_9x16 = portrait
        .render_project_frame(&loaded, 2.5, &portrait_cfg)
        .context("failed to render 9:16 frame")?;
    let png_9x16 = dir.join("stage-9x16.png");
    write_png(&png_9x16, 180, 320, &rgba_9x16).context("failed to write 9:16 PNG")?;
    let p_bytes = std::fs::read(&png_9x16)?;
    if p_bytes.len() < 128 || &p_bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        bail!("invalid 9:16 PNG output ({} bytes)", p_bytes.len());
    }

    Ok(backend)
}

#[cfg(test)]
mod tests {
    use super::{
        TempDir, sibling_helper_name, verify_hands_and_tempo_curves, verify_sibling_helper_in_dir,
        verify_soundfont_engine, verify_visual_renderer,
    };

    #[test]
    fn self_check_verifies_visual_renderer() {
        let dir = TempDir::create().unwrap();
        let backend = verify_visual_renderer(dir.path()).unwrap();
        assert!(!backend.short_label().is_empty());
    }

    #[test]
    fn self_check_verifies_soundfont_engine() {
        let dir = TempDir::create().unwrap();
        let (live_peak, render_peak) = verify_soundfont_engine(dir.path()).unwrap();
        assert!(live_peak >= 0.01, "live_peak={live_peak}");
        assert!(render_peak >= 0.01, "render_peak={render_peak}");
    }

    #[test]
    fn self_check_verifies_hands_and_tempo_curves() {
        let dir = TempDir::create().unwrap();
        let err_ms = verify_hands_and_tempo_curves(dir.path()).unwrap();
        assert!(err_ms <= 5.0, "err_ms={err_ms}");
    }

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
