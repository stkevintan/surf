//! Structured report types and Markdown / JSON renderers for `surf-accept`.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CaseStatus {
    Pass,
    Fail,
    Skip,
}

impl CaseStatus {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct CaseResult {
    pub id: String,
    pub stage: String,
    pub status: CaseStatus,
    pub duration_ms: u64,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AudioDeviceInfo {
    pub name: String,
    pub is_default: bool,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub buffer_frames: Option<(u32, u32)>,
}

#[derive(Clone, Debug, Serialize)]
pub struct EnvironmentInfo {
    pub os: String,
    pub arch: String,
    pub hostname: String,
    pub surf_bin: String,
    pub surf_version: Option<String>,
    pub audio_host: String,
    pub audio_devices: Vec<AudioDeviceInfo>,
    pub midi_ports: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SummaryCounts {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub total: usize,
    pub total_duration_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct AcceptanceReport {
    pub generated_unix_secs: u64,
    pub environment: EnvironmentInfo,
    pub summary: SummaryCounts,
    pub cases: Vec<CaseResult>,
}

impl AcceptanceReport {
    pub fn new(
        generated_unix_secs: u64,
        environment: EnvironmentInfo,
        cases: Vec<CaseResult>,
    ) -> Self {
        let passed = cases
            .iter()
            .filter(|c| c.status == CaseStatus::Pass)
            .count();
        let failed = cases
            .iter()
            .filter(|c| c.status == CaseStatus::Fail)
            .count();
        let skipped = cases
            .iter()
            .filter(|c| c.status == CaseStatus::Skip)
            .count();
        let total = cases.len();
        let total_duration_ms = cases.iter().map(|c| c.duration_ms).sum();
        Self {
            generated_unix_secs,
            environment,
            summary: SummaryCounts {
                passed,
                failed,
                skipped,
                total,
                total_duration_ms,
            },
            cases,
        }
    }

    pub fn passed(&self) -> bool {
        self.summary.failed == 0
    }

    pub fn to_markdown(&self) -> String {
        let mut md = String::new();
        let verdict = if self.passed() { "PASS" } else { "FAIL" };
        let _ = writeln!(md, "# Surf Gate 2 Acceptance Report — {verdict}\n");
        let _ = writeln!(
            md,
            "- **Result**: {verdict} ({} passed, {} failed, {} skipped, {:.2}s total)",
            self.summary.passed,
            self.summary.failed,
            self.summary.skipped,
            self.summary.total_duration_ms as f64 / 1000.0
        );
        let _ = writeln!(
            md,
            "- **Host**: `{}` ({} / {})",
            self.environment.hostname, self.environment.os, self.environment.arch
        );
        let _ = writeln!(md, "- **Binary**: `{}`", self.environment.surf_bin);
        if let Some(version) = &self.environment.surf_version {
            let _ = writeln!(md, "- **Version**: `{version}`");
        }
        let _ = writeln!(
            md,
            "- **Audio Host**: `{}` ({} output devices)",
            self.environment.audio_host,
            self.environment.audio_devices.len()
        );
        let _ = writeln!(
            md,
            "- **MIDI Input Ports**: {}",
            if self.environment.midi_ports.is_empty() {
                "(none)".to_string()
            } else {
                self.environment.midi_ports.join(", ")
            }
        );

        let _ = writeln!(md, "\n## Checks\n");
        let _ = writeln!(md, "| Stage | Check | Status | Time | Detail |");
        let _ = writeln!(md, "|---|---|---|---:|---|");
        for case in &self.cases {
            let detail = escape_md_cell(&case.detail);
            let _ = writeln!(
                md,
                "| {} | `{}` | **{}** | {} ms | {} |",
                escape_md_cell(&case.stage),
                escape_md_cell(&case.id),
                case.status.badge(),
                case.duration_ms,
                detail
            );
        }

        let screenshots: Vec<&CaseResult> = self
            .cases
            .iter()
            .filter(|c| {
                c.artifact
                    .as_deref()
                    .is_some_and(|a| a.to_ascii_lowercase().ends_with(".png"))
            })
            .collect();
        if !screenshots.is_empty() {
            let _ = writeln!(md, "\n## UI Screenshots\n");
            for shot in screenshots {
                if let Some(rel) = &shot.artifact {
                    let _ = writeln!(md, "### `{}` ({})\n", shot.id, shot.status.badge());
                    let _ = writeln!(md, "{}\n", shot.detail);
                    let _ = writeln!(md, "![{}]({})\n", shot.id, rel.replace('\\', "/"));
                }
            }
        }

        let wavs: Vec<&CaseResult> = self
            .cases
            .iter()
            .filter(|c| {
                c.artifact
                    .as_deref()
                    .is_some_and(|a| a.to_ascii_lowercase().ends_with(".wav"))
            })
            .collect();
        if !wavs.is_empty() {
            let _ = writeln!(md, "\n## Rendered Audio Artifacts\n");
            for wav in wavs {
                if let Some(rel) = &wav.artifact {
                    let _ = writeln!(
                        md,
                        "- `{}`: `{}` — {}",
                        wav.id,
                        rel.replace('\\', "/"),
                        wav.detail
                    );
                }
            }
        }

        if !self.environment.audio_devices.is_empty() {
            let _ = writeln!(md, "\n## Audio Output Devices\n");
            let _ = writeln!(md, "| Device | Default | Format | Buffer Range |");
            let _ = writeln!(md, "|---|---|---|---|");
            for dev in &self.environment.audio_devices {
                let fmt = match (dev.sample_rate, dev.channels) {
                    (Some(sr), Some(ch)) => format!("{sr} Hz, {ch} ch"),
                    _ => "unavailable".to_string(),
                };
                let buf = match (dev.buffer_frames, dev.sample_rate) {
                    (Some((min, max)), Some(sr)) if sr > 0 => format!(
                        "{min}..{max} frames ({:.1}..{:.1} ms)",
                        min as f64 * 1000.0 / sr as f64,
                        max as f64 * 1000.0 / sr as f64
                    ),
                    _ => "unknown".to_string(),
                };
                let _ = writeln!(
                    md,
                    "| {} | {} | {} | {} |",
                    escape_md_cell(&dev.name),
                    if dev.is_default { "yes" } else { "" },
                    fmt,
                    buf
                );
            }
        }

        md
    }

    pub fn write_to_dir(&self, out_dir: &Path) -> Result<()> {
        fs::create_dir_all(out_dir)
            .with_context(|| format!("create output directory {}", out_dir.display()))?;
        let md_path = out_dir.join("report.md");
        let json_path = out_dir.join("report.json");
        fs::write(&md_path, self.to_markdown())
            .with_context(|| format!("write {}", md_path.display()))?;
        let json = serde_json::to_string_pretty(self).context("serialize report.json")?;
        fs::write(&json_path, json).with_context(|| format!("write {}", json_path.display()))?;
        Ok(())
    }
}

fn escape_md_cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_env() -> EnvironmentInfo {
        EnvironmentInfo {
            os: "windows".into(),
            arch: "x86_64".into(),
            hostname: "DESKTOP-TEST".into(),
            surf_bin: "target/release/surf.exe".into(),
            surf_version: Some("surf 0.1.0".into()),
            audio_host: "Wasapi".into(),
            audio_devices: vec![AudioDeviceInfo {
                name: "Speakers (Realtek)".into(),
                is_default: true,
                sample_rate: Some(48_000),
                channels: Some(2),
                buffer_frames: Some((480, 480)),
            }],
            midi_ports: vec!["Keystation 88".into()],
        }
    }

    #[test]
    fn report_counts_and_verdict_follow_failed_cases() {
        let report = AcceptanceReport::new(
            1_700_000_000,
            sample_env(),
            vec![
                CaseResult {
                    id: "binary.version".into(),
                    stage: "binary".into(),
                    status: CaseStatus::Pass,
                    duration_ms: 40,
                    detail: "surf 0.1.0".into(),
                    artifact: None,
                },
                CaseResult {
                    id: "ui.tracks".into(),
                    stage: "ui".into(),
                    status: CaseStatus::Pass,
                    duration_ms: 1800,
                    detail: "1440x900 PNG, 212 distinct colors".into(),
                    artifact: Some("screenshots/tracks.png".into()),
                },
                CaseResult {
                    id: "plugin.editor".into(),
                    stage: "plugin".into(),
                    status: CaseStatus::Skip,
                    duration_ms: 0,
                    detail: "skipped via --no-editor".into(),
                    artifact: None,
                },
            ],
        );

        assert!(report.passed());
        assert_eq!(report.summary.passed, 2);
        assert_eq!(report.summary.failed, 0);
        assert_eq!(report.summary.skipped, 1);
        assert_eq!(report.summary.total_duration_ms, 1840);

        let md = report.to_markdown();
        assert!(md.contains("# Surf Gate 2 Acceptance Report — PASS"));
        assert!(md.contains("![ui.tracks](screenshots/tracks.png)"));
        assert!(md.contains("Speakers (Realtek)"));
        assert!(md.contains("Keystation 88"));
    }

    #[test]
    fn report_fails_when_any_case_fails_and_escapes_pipes() {
        let report = AcceptanceReport::new(
            1_700_000_000,
            sample_env(),
            vec![CaseResult {
                id: "plugin.live_audio".into(),
                stage: "plugin".into(),
                status: CaseStatus::Fail,
                duration_ms: 2100,
                detail: "peak=0.0 | silent\ncheck state".into(),
                artifact: None,
            }],
        );

        assert!(!report.passed());
        let md = report.to_markdown();
        assert!(md.contains("# Surf Gate 2 Acceptance Report — FAIL"));
        assert!(md.contains("peak=0.0 \\| silent check state"));
    }
}
