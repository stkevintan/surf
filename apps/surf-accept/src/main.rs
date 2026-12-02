//! `surf-accept`: Gate 2 real-machine acceptance runner for Surf.
//!
//! Runs three structured stages and writes `report.md`, `report.json`,
//! `screenshots/*.png`, and `wav/*.wav` into `--out <dir>`:
//!   1. **binary**: `surf --version`, `surf --self-check`, audio output & MIDI input survey
//!   2. **ui**: launch `surf` across `SURF_UI` presets, capture & validate OS-native window PNGs, assert clean close
//!   3. **plugin**: real-plugin scan, load/ping, live SHM audio peak, editor open/close, state round-trip, offline WAV render, and multi-track Session + crash recovery

mod plugin_suite;
mod report;
mod ui_capture;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait};
use surf_midi::MidiHub;

use crate::plugin_suite::{PluginSuiteConfig, run_plugin_suite};
use crate::report::{AcceptanceReport, AudioDeviceInfo, CaseResult, CaseStatus, EnvironmentInfo};
use crate::ui_capture::{DEFAULT_UI_VIEWS, UiCaptureConfig, run_ui_suite};

#[derive(Clone, Debug, PartialEq, Eq)]
struct CliArgs {
    surf_bin: Option<PathBuf>,
    out_dir: PathBuf,
    skip_ui: bool,
    skip_plugin: bool,
    ui_views: Vec<String>,
    settle_ms: u64,
    plugins: Vec<PathBuf>,
    state_path: Option<PathBuf>,
    scan_dirs: Vec<PathBuf>,
    allow_silence: bool,
    no_editor: bool,
    load_timeout_secs: u64,
    show_help: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            surf_bin: None,
            out_dir: PathBuf::from("acceptance-out"),
            skip_ui: false,
            skip_plugin: false,
            ui_views: DEFAULT_UI_VIEWS.iter().map(|s| (*s).to_string()).collect(),
            settle_ms: 1200,
            plugins: Vec::new(),
            state_path: None,
            scan_dirs: Vec::new(),
            allow_silence: false,
            no_editor: false,
            load_timeout_secs: 240,
            show_help: false,
        }
    }
}

fn parse_args<I, S>(iter: I) -> Result<CliArgs>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = CliArgs::default();
    let mut it = iter.into_iter().map(|s| s.as_ref().to_string());
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "-h" | "--help" => {
                args.show_help = true;
                return Ok(args);
            }
            "--surf-bin" => {
                args.surf_bin = Some(PathBuf::from(next_value(&mut it, "--surf-bin")?));
            }
            "--out" => {
                args.out_dir = PathBuf::from(next_value(&mut it, "--out")?);
            }
            "--skip-ui" => args.skip_ui = true,
            "--skip-plugin" => args.skip_plugin = true,
            "--ui-views" => {
                let raw = next_value(&mut it, "--ui-views")?;
                let views: Vec<String> = raw
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if views.is_empty() {
                    bail!("--ui-views requires at least one view name");
                }
                args.ui_views = views;
            }
            "--settle-ms" => {
                let raw = next_value(&mut it, "--settle-ms")?;
                args.settle_ms = raw
                    .parse::<u64>()
                    .with_context(|| format!("invalid --settle-ms value '{raw}'"))?;
            }
            "--plugin" => {
                args.plugins
                    .push(PathBuf::from(next_value(&mut it, "--plugin")?));
            }
            "--state" => {
                args.state_path = Some(PathBuf::from(next_value(&mut it, "--state")?));
            }
            "--scan-dir" => {
                args.scan_dirs
                    .push(PathBuf::from(next_value(&mut it, "--scan-dir")?));
            }
            "--allow-silence" => args.allow_silence = true,
            "--no-editor" => args.no_editor = true,
            "--load-timeout-secs" => {
                let raw = next_value(&mut it, "--load-timeout-secs")?;
                args.load_timeout_secs = raw
                    .parse::<u64>()
                    .with_context(|| format!("invalid --load-timeout-secs value '{raw}'"))?;
            }
            other => bail!("unknown argument '{other}' (run with --help for usage)"),
        }
    }
    if args.state_path.is_some() && args.plugins.len() != 1 {
        bail!("--state requires exactly one --plugin argument");
    }
    Ok(args)
}

fn next_value(it: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    it.next().ok_or_else(|| anyhow!("missing value for {flag}"))
}

fn usage() -> &'static str {
    "surf-accept — Gate 2 real-machine acceptance runner for Surf

USAGE:
  surf-accept [OPTIONS]

OPTIONS:
  --surf-bin <PATH>          Path to the `surf` binary (default: sibling `surf` next to `surf-accept`)
  --out <DIR>                Output directory for report.md, report.json, screenshots/, wav/ (default: acceptance-out)
  --skip-ui                  Skip Stage 2 GUI view launch & screenshot capture
  --ui-views <LIST>          Comma-separated SURF_UI view presets (default: tracks,perform,mixer,events,library,duet)
  --settle-ms <MS>           Wait time after window appears before screenshot (default: 1200)
  --skip-plugin              Skip Stage 3 plugin scan and real-plugin checks
  --plugin <PATH>            Real VST3/VST2 plugin to verify end-to-end (repeatable)
  --state <PATH>             Saved .vststate preset to load (requires a single --plugin)
  --scan-dir <DIR>           Extra folder to include in plugin scan (repeatable)
  --allow-silence            Accept 0% peak in live/WAV checks (useful for empty sampler racks like Kontakt)
  --no-editor                Skip opening the plugin's native editor window
  --load-timeout-secs <SEC>  Timeout for each VST plugin helper load handshake (default: 240)
  -h, --help                 Show this help message"
}

fn main() -> ExitCode {
    match run() {
        Ok(passed) => {
            if passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("surf-accept: error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<bool> {
    let mut args = parse_args(std::env::args().skip(1))?;
    if args.show_help {
        println!("{}", usage());
        return Ok(true);
    }

    // Resolve paths up front so out-of-process `surf-vst-host` (which chdirs
    // into the plugin's directory on Windows) receives unambiguous paths.
    args.out_dir = absolutize(&args.out_dir);
    args.surf_bin = args.surf_bin.as_deref().map(absolutize);
    args.plugins = args.plugins.iter().map(|p| absolutize(p)).collect();
    args.state_path = args.state_path.as_deref().map(absolutize);
    args.scan_dirs = args.scan_dirs.iter().map(|p| absolutize(p)).collect();

    if let Some(state_path) = args.state_path.as_deref() {
        validate_state_file(state_path)?;
    }

    let surf_bin = resolve_surf_bin(args.surf_bin.as_deref())?;
    // Pin out-of-process VST helper resolution to the binary beside `--surf-bin`
    // and enforce `--load-timeout-secs` inside `VstClient::load` so timed-out
    // helpers are killed and reaped instead of left orphaned.
    surf_plugin::client::set_helper_path_override(Some(helper_beside_surf(&surf_bin)));
    surf_plugin::client::set_load_timeout_override(Some(Duration::from_secs(
        args.load_timeout_secs,
    )));
    let mut cases = Vec::new();

    // Stage 1: Binary health (`--version`, `--self-check`) + hardware survey.
    let (version_case, surf_version) = run_version_check(&surf_bin);
    cases.push(version_case);
    cases.push(run_self_check(&surf_bin));

    let (audio_host, audio_devices, audio_case) = survey_audio_devices();
    cases.push(audio_case);

    let (midi_ports, midi_case) = survey_midi_ports();
    cases.push(midi_case);

    // Stage 2: GUI views + screenshots.
    if args.skip_ui {
        cases.push(CaseResult {
            id: "ui.suite".into(),
            stage: "ui".into(),
            status: CaseStatus::Skip,
            duration_ms: 0,
            detail: "skipped via --skip-ui".into(),
            artifact: None,
        });
    } else {
        let ui_cfg = UiCaptureConfig {
            surf_bin: surf_bin.clone(),
            out_dir: args.out_dir.clone(),
            views: args.ui_views.clone(),
            settle: Duration::from_millis(args.settle_ms),
            window_timeout: Duration::from_secs(15),
            close_timeout: Duration::from_secs(6),
        };
        cases.extend(run_ui_suite(&ui_cfg));
    }

    // Stage 3: Plugin scan + real-plugin E2E chain.
    if args.skip_plugin {
        cases.push(CaseResult {
            id: "plugin.suite".into(),
            stage: "plugin".into(),
            status: CaseStatus::Skip,
            duration_ms: 0,
            detail: "skipped via --skip-plugin".into(),
            artifact: None,
        });
    } else {
        let plugin_cfg = PluginSuiteConfig {
            plugins: args.plugins.clone(),
            state_path: args.state_path.clone(),
            scan_dirs: args.scan_dirs.clone(),
            out_dir: args.out_dir.clone(),
            allow_silence: args.allow_silence,
            has_audio_output: !audio_devices.is_empty(),
            open_editor: !args.no_editor,
            load_timeout: Duration::from_secs(args.load_timeout_secs),
        };
        cases.extend(run_plugin_suite(&plugin_cfg));
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let env = EnvironmentInfo {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        hostname: detect_hostname(),
        surf_bin: surf_bin.display().to_string(),
        surf_version,
        audio_host,
        audio_devices,
        midi_ports,
    };

    let report = AcceptanceReport::new(now, env, cases);
    report.write_to_dir(&args.out_dir)?;

    for case in &report.cases {
        println!(
            "[{:4}] {:<36} ({:>5} ms) {}",
            case.status.badge(),
            case.id,
            case.duration_ms,
            case.detail
        );
    }
    println!(
        "\nGate 2 {}: {} passed, {} failed, {} skipped ({:.2}s) -> {}",
        if report.passed() { "PASS" } else { "FAIL" },
        report.summary.passed,
        report.summary.failed,
        report.summary.skipped,
        report.summary.total_duration_ms as f64 / 1000.0,
        args.out_dir.join("report.md").display()
    );

    Ok(report.passed())
}

fn absolutize(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn resolve_surf_bin(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        bail!("--surf-bin not found: {}", path.display());
    }
    let exe = std::env::current_exe().context("locate current executable")?;
    let dir = exe
        .parent()
        .ok_or_else(|| anyhow!("current executable has no parent directory"))?;
    discover_surf_bin_in(dir)
}

fn discover_surf_bin_in(dir: &Path) -> Result<PathBuf> {
    let bin_name = format!("surf{}", std::env::consts::EXE_SUFFIX);
    let candidate = dir.join(&bin_name);
    if candidate.is_file() {
        return Ok(candidate);
    }
    bail!(
        "could not find `{bin_name}` beside `surf-accept` in {} (build `surf` first or pass --surf-bin)",
        dir.display()
    )
}

fn run_version_check(surf_bin: &Path) -> (CaseResult, Option<String>) {
    let start = Instant::now();
    match Command::new(surf_bin).arg("--version").output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if stdout.is_empty() {
                // On Windows GUI-subsystem builds, stdout may not attach when invoked directly
                // from a non-inheriting parent; exit code 0 still proves the binary runs cleanly.
                "exit 0 (GUI subsystem stdout detached)".to_string()
            } else {
                stdout.clone()
            };
            let version = (!stdout.is_empty()).then_some(stdout);
            (
                CaseResult {
                    id: "binary.version".into(),
                    stage: "binary".into(),
                    status: CaseStatus::Pass,
                    duration_ms: start.elapsed().as_millis() as u64,
                    detail,
                    artifact: None,
                },
                version,
            )
        }
        Ok(out) => (
            CaseResult {
                id: "binary.version".into(),
                stage: "binary".into(),
                status: CaseStatus::Fail,
                duration_ms: start.elapsed().as_millis() as u64,
                detail: format!(
                    "exit {}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                artifact: None,
            },
            None,
        ),
        Err(err) => (
            CaseResult {
                id: "binary.version".into(),
                stage: "binary".into(),
                status: CaseStatus::Fail,
                duration_ms: start.elapsed().as_millis() as u64,
                detail: format!("failed to run {}: {err}", surf_bin.display()),
                artifact: None,
            },
            None,
        ),
    }
}

fn run_self_check(surf_bin: &Path) -> CaseResult {
    let start = Instant::now();
    match Command::new(surf_bin).arg("--self-check").output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if stdout.is_empty() {
                "exit 0 (sibling surf-vst-host and core audio/project checks passed)".to_string()
            } else {
                stdout.lines().collect::<Vec<_>>().join("; ")
            };
            CaseResult {
                id: "binary.self_check".into(),
                stage: "binary".into(),
                status: CaseStatus::Pass,
                duration_ms: start.elapsed().as_millis() as u64,
                detail,
                artifact: None,
            }
        }
        Ok(out) => CaseResult {
            id: "binary.self_check".into(),
            stage: "binary".into(),
            status: CaseStatus::Fail,
            duration_ms: start.elapsed().as_millis() as u64,
            detail: format!(
                "exit {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            artifact: None,
        },
        Err(err) => CaseResult {
            id: "binary.self_check".into(),
            stage: "binary".into(),
            status: CaseStatus::Fail,
            duration_ms: start.elapsed().as_millis() as u64,
            detail: format!("failed to run {}: {err}", surf_bin.display()),
            artifact: None,
        },
    }
}

fn survey_audio_devices() -> (String, Vec<AudioDeviceInfo>, CaseResult) {
    let start = Instant::now();
    let host = cpal::default_host();
    let host_name = format!("{:?}", host.id());
    let default_name = host
        .default_output_device()
        .and_then(|d| d.description().ok().map(|desc| desc.name().to_string()));

    let mut devices = Vec::new();
    match host.output_devices() {
        Ok(iter) => {
            for dev in iter {
                let name = dev
                    .description()
                    .map(|d| d.name().to_string())
                    .unwrap_or_else(|_| "(unnamed)".to_string());
                let is_default = default_name.as_deref() == Some(name.as_str());
                let (sample_rate, channels, buffer_frames) = match dev.default_output_config() {
                    Ok(cfg) => {
                        let range = match cfg.buffer_size() {
                            cpal::SupportedBufferSize::Range { min, max } => Some((*min, *max)),
                            cpal::SupportedBufferSize::Unknown => None,
                        };
                        (Some(cfg.sample_rate()), Some(cfg.channels()), range)
                    }
                    Err(_) => (None, None, None),
                };
                devices.push(AudioDeviceInfo {
                    name,
                    is_default,
                    sample_rate,
                    channels,
                    buffer_frames,
                });
            }
            let detail = format!(
                "{host_name}: {} output devices (default: {})",
                devices.len(),
                default_name.as_deref().unwrap_or("none")
            );
            (
                host_name,
                devices,
                CaseResult {
                    id: "env.audio_devices".into(),
                    stage: "binary".into(),
                    status: CaseStatus::Pass,
                    duration_ms: start.elapsed().as_millis() as u64,
                    detail,
                    artifact: None,
                },
            )
        }
        Err(err) => (
            host_name,
            devices,
            CaseResult {
                id: "env.audio_devices".into(),
                stage: "binary".into(),
                status: CaseStatus::Fail,
                duration_ms: start.elapsed().as_millis() as u64,
                detail: format!("failed to enumerate audio output devices: {err}"),
                artifact: None,
            },
        ),
    }
}

fn classify_midi_survey(ports: &[String], error: Option<&str>) -> (CaseStatus, String) {
    match (ports.is_empty(), error) {
        (true, Some(err)) => (CaseStatus::Fail, format!("MIDI backend error: {err}")),
        (true, None) => (CaseStatus::Pass, "0 MIDI input ports connected".to_string()),
        (false, None) => (
            CaseStatus::Pass,
            format!("{} MIDI input ports: {}", ports.len(), ports.join(", ")),
        ),
        // `MidiHub::new` auto-opens port 0 after enumeration; on Windows WinMM
        // exclusive ports held by another app set `hub.error()` even though
        // MIDI enumeration succeeded, so report that as a warning rather than a
        // backend failure.
        (false, Some(err)) => (
            CaseStatus::Pass,
            format!(
                "{} MIDI input ports: {} (port open warning: {err})",
                ports.len(),
                ports.join(", ")
            ),
        ),
    }
}

fn survey_midi_ports() -> (Vec<String>, CaseResult) {
    let start = Instant::now();
    let hub = MidiHub::new(Arc::new(|_| {}));
    let ports = hub.ports();
    let (status, detail) = classify_midi_survey(&ports, hub.error());
    (
        ports,
        CaseResult {
            id: "env.midi_ports".into(),
            stage: "binary".into(),
            status,
            duration_ms: start.elapsed().as_millis() as u64,
            detail,
            artifact: None,
        },
    )
}

fn helper_beside_surf(surf_bin: &Path) -> PathBuf {
    let helper_name = if cfg!(windows) {
        "surf-vst-host.exe"
    } else {
        "surf-vst-host"
    };
    surf_bin
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(helper_name)
}

fn validate_state_file(path: &Path) -> Result<()> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("--state file is missing or unreadable: {}", path.display()))?;
    if bytes.is_empty() {
        bail!("--state file is empty: {}", path.display());
    }
    Ok(())
}

fn detect_hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown-host".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn classify_midi_survey_distinguishes_backend_error_from_busy_port() {
        let (status, detail) = classify_midi_survey(&[], Some("WinMM init failed"));
        assert_eq!(status, CaseStatus::Fail);
        assert!(detail.contains("MIDI backend error"));

        let (status, _) = classify_midi_survey(&[], None);
        assert_eq!(status, CaseStatus::Pass);

        let ports = vec!["USB MIDI".to_string()];
        let (status, detail) = classify_midi_survey(&ports, Some("device already in use"));
        assert_eq!(status, CaseStatus::Pass);
        assert!(detail.contains("port open warning"));
    }

    #[test]
    fn parse_args_defaults_and_overrides() {
        let defaults = parse_args::<[&str; 0], &str>([]).unwrap();
        assert!(!defaults.skip_ui);
        assert!(!defaults.skip_plugin);
        assert_eq!(defaults.ui_views.len(), DEFAULT_UI_VIEWS.len());
        assert_eq!(defaults.settle_ms, 1200);
        assert_eq!(defaults.load_timeout_secs, 240);

        let parsed = parse_args([
            "--surf-bin",
            "bin/surf",
            "--out",
            "out-dir",
            "--ui-views",
            "tracks, perform , mixer",
            "--settle-ms",
            "500",
            "--plugin",
            "C:\\VST3\\Kontakt 8.vst3",
            "--state",
            "piano.vststate",
            "--scan-dir",
            "D:\\Plugins",
            "--allow-silence",
            "--no-editor",
            "--load-timeout-secs",
            "90",
        ])
        .unwrap();
        assert_eq!(parsed.surf_bin, Some(PathBuf::from("bin/surf")));
        assert_eq!(parsed.out_dir, PathBuf::from("out-dir"));
        assert_eq!(parsed.ui_views, vec!["tracks", "perform", "mixer"]);
        assert_eq!(parsed.settle_ms, 500);
        assert_eq!(
            parsed.plugins,
            vec![PathBuf::from("C:\\VST3\\Kontakt 8.vst3")]
        );
        assert_eq!(parsed.state_path, Some(PathBuf::from("piano.vststate")));
        assert_eq!(parsed.scan_dirs, vec![PathBuf::from("D:\\Plugins")]);
        assert!(parsed.allow_silence);
        assert!(parsed.no_editor);
        assert_eq!(parsed.load_timeout_secs, 90);
    }

    #[test]
    fn parse_args_rejects_unknown_flag_and_state_without_single_plugin() {
        assert!(parse_args(["--bogus"]).is_err());
        assert!(parse_args(["--state", "a.vststate"]).is_err());
        assert!(
            parse_args([
                "--plugin",
                "a.vst3",
                "--plugin",
                "b.vst3",
                "--state",
                "a.vststate"
            ])
            .is_err()
        );
    }

    #[test]
    fn validate_state_file_rejects_missing_and_empty_files() {
        let dir =
            std::env::temp_dir().join(format!("surf-accept-state-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("does-not-exist.vststate");
        assert!(validate_state_file(&missing).is_err());

        let empty = dir.join("empty.vststate");
        fs::write(&empty, []).unwrap();
        assert!(validate_state_file(&empty).is_err());

        let ok = dir.join("ok.vststate");
        fs::write(&ok, b"vst3-state-bytes").unwrap();
        assert!(validate_state_file(&ok).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn helper_beside_surf_targets_selected_binary_directory() {
        let surf = PathBuf::from("/opt/surf-release/surf");
        let helper = helper_beside_surf(&surf);
        assert_eq!(helper.parent(), surf.parent());
        let expected = if cfg!(windows) {
            "surf-vst-host.exe"
        } else {
            "surf-vst-host"
        };
        assert_eq!(helper.file_name().unwrap(), expected);
    }

    #[test]
    fn discover_surf_bin_finds_sibling_binary() {
        let dir = std::env::temp_dir().join(format!("surf-accept-discover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(discover_surf_bin_in(&dir).is_err());

        let bin = dir.join(format!("surf{}", std::env::consts::EXE_SUFFIX));
        fs::write(&bin, b"stub").unwrap();
        assert_eq!(discover_surf_bin_in(&dir).unwrap(), bin);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn absolutize_resolves_relative_paths() {
        let abs = absolutize(Path::new("accept-out/sub"));
        assert!(abs.is_absolute(), "expected absolute path, got {abs:?}");
        assert!(abs.ends_with(Path::new("accept-out/sub")));
        assert_eq!(absolutize(&abs), abs);
    }
}
