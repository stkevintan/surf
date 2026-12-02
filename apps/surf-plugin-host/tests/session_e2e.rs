//! Out-of-process `Session` acceptance tests wired to the real `surf-vst-host`
//! binary (not `FakeHost`).
//!
//! Verifies the full application orchestration layer end-to-end: async non-blocking
//! plugin loads, `.surf` project save/reopen with persisted plugin state, off-thread
//! WAV stem export, and automatic fallback to the built-in piano when a helper
//! subprocess crashes mid-session.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use surf_core::document::Document;
use surf_plugin::client::TEST_PLUGIN_EXTENSION;
use surf_ui::session::{SaveOutcome, Saved, Session};

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "surf-session-e2e-{label}-{}-{nanos}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp session test dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write_plugin(&self, stem: &str, json: &str) -> PathBuf {
        let path = self.0.join(format!("{stem}.{TEST_PLUGIN_EXTENSION}"));
        std::fs::write(&path, json).expect("write test plugin fixture");
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tick_until(
    session: &mut Session,
    timeout: Duration,
    mut pred: impl FnMut(&mut Session) -> bool,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        session.tick();
        if pred(session) {
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    session.tick();
    assert!(
        pred(session),
        "condition timed out after {timeout:?}; status={:?}, loading={}, hosts={}, failed={:?}",
        session.status,
        session.loading_plugin_count(),
        session.rack.hosts.len(),
        session.rack.failed,
    );
}

#[test]
fn session_async_load_save_reopen_and_wav_export_roundtrip() {
    let dir = TestDir::new("roundtrip");
    let plugin = dir.write_plugin(
        "studio",
        r#"{"name":"Studio Synth","default_gain":0.8,"delay_load_ms":80,"stdout_noise":true}"#,
    );

    let mut session = Session::new_with_test_plugin_host();
    let track_id = session.project.tracks[0].id;
    // 1. Async load returns immediately without blocking the UI thread.
    let started = Instant::now();
    session.set_instrument(track_id, Some(plugin.clone()));
    assert!(
        session.is_loading_plugins(),
        "expected real helper load to be asynchronous"
    );
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "set_instrument blocked for {:?}",
        started.elapsed()
    );

    // 2. Wait for the real `surf-vst-host` process to come up and attach.
    tick_until(&mut session, Duration::from_secs(10), |s| {
        !s.is_loading_plugins() && s.rack.host(&plugin).is_some()
    });
    assert_eq!(session.rack.host(&plugin).unwrap().name, "Studio Synth");

    // 3. Save `.surf` project asynchronously and confirm plugin state is persisted.
    let surf_file = dir.path().join("demo.surf");
    assert_eq!(session.save_project_to(surf_file.clone()), Saved::Pending);
    let mut save_outcome = None;
    tick_until(&mut session, Duration::from_secs(10), |s| {
        if let Some(outcome) = s.take_save_outcome() {
            save_outcome = Some(outcome);
            true
        } else {
            false
        }
    });
    assert_eq!(save_outcome, Some(SaveOutcome::Saved));

    let doc = Document::load(&surf_file).expect("load saved .surf project");
    let persisted_state = doc
        .plugin_states
        .get(&plugin)
        .expect("saved .surf must embed plugin state blob");
    let state_text = String::from_utf8_lossy(persisted_state);
    assert!(
        state_text.contains("gain=0.8000"),
        "unexpected persisted plugin state: {state_text:?}"
    );

    // 4. Export WAV stem off-thread through the real helper and verify non-silent audio.
    let wav_file = dir.path().join("mix.wav");
    assert!(session.can_export_wav());
    session.export_wav_to(wav_file.clone());
    assert!(session.rendering, "expected async WAV export to start");
    tick_until(&mut session, Duration::from_secs(15), |s| !s.rendering);
    assert!(
        wav_file.exists(),
        "expected exported WAV at {}; status={:?}",
        wav_file.display(),
        session.status
    );

    let mut reader = hound::WavReader::open(&wav_file).expect("open exported WAV");
    let spec = reader.spec();
    assert_eq!(spec.channels, 2);
    assert_eq!(spec.bits_per_sample, 24);
    let max_val = ((1i64 << (spec.bits_per_sample - 1)) - 1) as f32;
    let peak = reader
        .samples::<i32>()
        .map(|s| (s.expect("sample") as f32 / max_val).abs())
        .fold(0.0f32, f32::max);
    assert!(
        peak > 0.01,
        "exported WAV stem from real plugin host was silent (peak={peak})"
    );

    // 5. Reopen the `.surf` project in a brand-new `Session` after changing the
    //    fixture's default gain, and verify the real helper relaunches and restores
    //    the embedded project state rather than falling back to the new default.
    drop(session);
    std::fs::write(&plugin, r#"{"name":"Studio Synth","default_gain":0.1}"#)
        .expect("update fixture default gain");

    let mut reopened = Session::new_with_test_plugin_host();
    reopened.open_project(&surf_file);
    tick_until(&mut reopened, Duration::from_secs(10), |s| {
        !s.is_loading_plugins() && s.rack.host(&plugin).is_some()
    });
    assert_eq!(reopened.rack.host(&plugin).unwrap().name, "Studio Synth");
    assert_eq!(
        reopened.project.tracks[0].instrument.as_deref(),
        Some(plugin.as_path())
    );

    let reopened_file = dir.path().join("reopened.surf");
    assert_eq!(
        reopened.save_project_to(reopened_file.clone()),
        Saved::Pending
    );
    let mut reopened_save = None;
    tick_until(&mut reopened, Duration::from_secs(10), |s| {
        if let Some(outcome) = s.take_save_outcome() {
            reopened_save = Some(outcome);
            true
        } else {
            false
        }
    });
    assert_eq!(reopened_save, Some(SaveOutcome::Saved));

    let reopened_doc = Document::load(&reopened_file).expect("load re-saved .surf project");
    let restored_state = reopened_doc
        .plugin_states
        .get(&plugin)
        .expect("re-saved .surf must embed restored plugin state blob");
    assert_eq!(
        restored_state, persisted_state,
        "reopened helper should restore persisted gain=0.8000 instead of fixture default gain=0.1000"
    );
}

#[test]
fn session_falls_back_to_builtin_piano_when_helper_crashes() {
    let dir = TestDir::new("crash-fallback");
    let plugin = dir.write_plugin(
        "unstable",
        r#"{"name":"Unstable Synth","crash_on_save":true}"#,
    );

    let mut session = Session::new_with_test_plugin_host();
    session.load_vst_path(plugin.clone());
    tick_until(&mut session, Duration::from_secs(10), |s| {
        !s.is_loading_plugins() && s.rack.host(&plugin).is_some()
    });

    // Triggering a save crashes the real `surf-vst-host` subprocess (exit 42).
    // Session must survive, mark the plugin failed, and drop the dead host so
    // the track falls back cleanly to the built-in piano.
    session.save_vst_state();
    tick_until(&mut session, Duration::from_secs(10), |s| {
        s.rack.host(&plugin).is_none() && s.rack.failed.contains(&plugin)
    });
    assert!(
        session.rack.hosts.is_empty(),
        "crashed helper should be removed from rack"
    );
}

#[test]
fn session_clears_rendering_and_drops_host_when_helper_crashes_during_export() {
    let dir = TestDir::new("render-crash");
    let plugin = dir.write_plugin(
        "render-crash",
        r#"{"name":"RenderCrash Synth","crash_on_render":true}"#,
    );

    let mut session = Session::new_with_test_plugin_host();
    let track_id = session.project.tracks[0].id;
    session.set_instrument(track_id, Some(plugin.clone()));
    tick_until(&mut session, Duration::from_secs(10), |s| {
        !s.is_loading_plugins() && s.rack.host(&plugin).is_some()
    });

    // Exporting WAV triggers `Render` on the real helper, which exits with code 42.
    // Session must report failure promptly, clear `rendering`, create no output WAV,
    // and remove the dead host so the track falls back to the built-in piano.
    let wav_file = dir.path().join("aborted.wav");
    assert!(session.can_export_wav());
    session.export_wav_to(wav_file.clone());
    assert!(session.rendering, "expected async WAV export to start");
    tick_until(&mut session, Duration::from_secs(10), |s| {
        !s.rendering && s.rack.host(&plugin).is_none() && s.rack.failed.contains(&plugin)
    });
    assert!(
        !wav_file.exists(),
        "aborted render must not leave an output WAV behind at {}",
        wav_file.display()
    );
    assert!(
        session.rack.hosts.is_empty(),
        "crashed render helper should be removed from rack"
    );
}
