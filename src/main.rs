#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod self_check;

use std::path::PathBuf;

use gpui::{App, AppContext, Application, Bounds, WindowBounds, WindowOptions, point, px, size};
use surf::ui::{Assets, SurfApp, fonts, menu};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--version" | "-V") => {
            println!("surf {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("--self-check") => {
            if let Err(err) = self_check::run() {
                eprintln!("surf self-check failed: {err:#}");
                std::process::exit(1);
            }
            return;
        }
        Some("--render-frame") => {
            if let Err(err) = render_frame_cli(&args[2..]) {
                eprintln!("surf --render-frame failed: {err:#}");
                std::process::exit(1);
            }
            return;
        }
        _ => {}
    }

    Application::new().with_assets(Assets).run(|cx: &mut App| {
        fonts::register(cx);
        menu::init(cx);
        // A fixed top-left origin behaves predictably on high-DPI Windows
        // displays. 1440x900 fits the full layout (inspector, tracks, editor).
        let bounds = Bounds {
            origin: point(px(40.0), px(40.0)),
            size: size(px(1440.0), px(900.0)),
        };
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(980.0), px(620.0))),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| SurfApp::new(window, cx)),
        )
        .expect("failed to open the Surf window");
        // `SURF_UI` is for scripted screenshots: open in the background so the
        // window doesn't take keyboard focus from whatever the user is doing.
        if std::env::var_os("SURF_UI").is_none() {
            cx.activate(true);
        }
    });
}

fn render_frame_cli(args: &[String]) -> anyhow::Result<()> {
    use anyhow::{Context, bail};
    use surf_core::document::Document;
    use surf_core::project::Project;
    use surf_core::visual::{AspectPreset, VideoResolution, VisualColorMode, VisualTheme};
    use surf_visual::{RendererBackend, export_snapshot_png};

    let mut out_path: Option<PathBuf> = None;
    let mut input_path: Option<PathBuf> = None;
    let mut time_secs = 2.5f64;
    let mut aspect: Option<AspectPreset> = None;
    let mut theme: Option<VisualTheme> = None;
    let mut color_mode: Option<VisualColorMode> = None;
    let mut resolution: Option<VideoResolution> = None;
    let mut backend = RendererBackend::Auto;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--aspect" => {
                i += 1;
                let v = args.get(i).context("missing value for --aspect")?;
                aspect = Some(match v.as_str() {
                    "16:9" | "landscape" => AspectPreset::Landscape16x9,
                    "9:16" | "portrait" => AspectPreset::Portrait9x16,
                    other => bail!("unknown --aspect '{other}' (expected 16:9 or 9:16)"),
                });
            }
            "--theme" => {
                i += 1;
                let v = args.get(i).context("missing value for --theme")?;
                theme = Some(match v.to_ascii_lowercase().as_str() {
                    "obsidian" => VisualTheme::Obsidian,
                    "concert" => VisualTheme::Concert,
                    "ember" => VisualTheme::Ember,
                    "aurora" => VisualTheme::Aurora,
                    other => bail!(
                        "unknown --theme '{other}' (expected obsidian, concert, ember, aurora)"
                    ),
                });
            }
            "--color" => {
                i += 1;
                let v = args.get(i).context("missing value for --color")?;
                color_mode = Some(match v.to_ascii_lowercase().as_str() {
                    "hand" => VisualColorMode::ByHand,
                    "track" => VisualColorMode::ByTrack,
                    "velocity" | "vel" => VisualColorMode::ByVelocity,
                    other => bail!("unknown --color '{other}' (expected hand, track, velocity)"),
                });
            }
            "--size" => {
                i += 1;
                let v = args.get(i).context("missing value for --size")?;
                resolution = Some(match v.to_ascii_lowercase().as_str() {
                    "720p" | "hd" => VideoResolution::Hd720,
                    "1080p" | "fhd" => VideoResolution::Fhd1080,
                    "4k" | "uhd" => VideoResolution::Uhd4k,
                    other => bail!("unknown --size '{other}' (expected 720p, 1080p, 4k)"),
                });
            }
            "--time" => {
                i += 1;
                let v = args.get(i).context("missing value for --time")?;
                time_secs = v.parse::<f64>().context("invalid --time value")?;
            }
            "--backend" => {
                i += 1;
                let v = args.get(i).context("missing value for --backend")?;
                backend = match v.to_ascii_lowercase().as_str() {
                    "auto" => RendererBackend::Auto,
                    "gpu" => RendererBackend::Gpu,
                    "cpu" => RendererBackend::Cpu,
                    other => bail!("unknown --backend '{other}' (expected auto, gpu, cpu)"),
                };
            }
            "--input" => {
                i += 1;
                let v = args.get(i).context("missing value for --input")?;
                input_path = Some(PathBuf::from(v));
            }
            val if val.starts_with('-') => bail!("unknown option '{val}'"),
            val => {
                if out_path.is_none() {
                    out_path = Some(PathBuf::from(val));
                } else if input_path.is_none() {
                    input_path = Some(PathBuf::from(val));
                } else {
                    bail!("unexpected positional argument '{val}'");
                }
            }
        }
        i += 1;
    }

    let out_path = out_path.context(
        "usage: surf --render-frame <out.png> [--aspect 16:9|9:16] [--theme obsidian|concert|ember|aurora] [--color hand|track|velocity] [--size 720p|1080p|4k] [--time <secs>] [--backend auto|gpu|cpu] [input.surf|input.mid]",
    )?;

    let project = match input_path {
        Some(path) if path.extension().and_then(|e| e.to_str()) == Some("surf") => {
            Document::load(&path)?.project
        }
        Some(path) => {
            let song = surf_midi::smf::load(&path)?;
            Project::from_song(&song)
        }
        None => Project::from_song(&surf_core::song::Song::demo()),
    };

    let mut cfg = project.visual.clone();
    if let Some(a) = aspect {
        cfg.aspect = a;
    }
    if let Some(t) = theme {
        cfg.theme = t;
    }
    if let Some(c) = color_mode {
        cfg.color_mode = c;
    }
    if let Some(r) = resolution {
        cfg.resolution = r;
    }
    cfg.repair();
    let (w, h) = cfg.dimensions();
    let active = export_snapshot_png(&project, time_secs, cfg, backend, &out_path)?;
    println!(
        "rendered {} ({w}x{h}, {})",
        out_path.display(),
        active.short_label()
    );
    Ok(())
}
