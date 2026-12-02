//! SeeMusic-grade `wgpu` visual stage renderer and deterministic MP4 exporter.
//!
//! Built around a pure-data [`SceneFrame`] and shared deterministic particle
//! simulation ([`ParticleSystem`]) that drive both the multi-pass `wgpu` GPU
//! pipeline ([`GpuRenderer`]) and a matching CPU fallback ([`CpuRenderer`]).

pub mod cpu;
pub mod export;
pub mod gpu;
pub mod palette;
pub mod particles;
pub mod scene;

use std::path::Path;

use anyhow::Result;
use surf_core::project::Project;
pub use surf_core::visual::{
    AspectPreset, VideoResolution, VisualColorMode, VisualConfig, VisualTheme,
};

use crate::cpu::CpuRenderer;
use crate::gpu::GpuRenderer;
use crate::particles::ParticleSystem;
use crate::scene::{SceneFrame, VisualTimeline, keyboard_layout, stage_metrics};

/// Caller-selected renderer backend policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RendererBackend {
    /// Prefer `wgpu` (hardware GPU or software fallback adapter), falling back
    /// transparently to the shared-rule CPU renderer if no adapter exists.
    #[default]
    Auto,
    /// Require `wgpu` (`GpuRenderer`); fail if no adapter is available.
    Gpu,
    /// Force the deterministic CPU software renderer (`CpuRenderer`).
    Cpu,
}

/// Active renderer backend actually chosen by [`StageRenderer::new`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActiveBackend {
    Gpu { adapter_name: String },
    Cpu,
}

impl ActiveBackend {
    pub fn short_label(&self) -> &'static str {
        match self {
            Self::Gpu { .. } => "GPU",
            Self::Cpu => "CPU",
        }
    }
}

enum BackendImpl {
    Gpu(Box<GpuRenderer>),
    Cpu(CpuRenderer),
}

/// Unified concert-stage renderer supporting headless RGBA frames, PNG export,
/// deterministic MP4 streaming, and direct `wgpu::TextureView` presentation.
pub struct StageRenderer {
    inner: BackendImpl,
    active: ActiveBackend,
}

impl StageRenderer {
    pub fn new(width: u32, height: u32, backend: RendererBackend) -> Result<Self> {
        match backend {
            RendererBackend::Cpu => Ok(Self {
                inner: BackendImpl::Cpu(CpuRenderer::new(width, height)),
                active: ActiveBackend::Cpu,
            }),
            RendererBackend::Gpu => {
                let gpu = GpuRenderer::new(width, height)?;
                let adapter_name = gpu.adapter_name().to_string();
                Ok(Self {
                    inner: BackendImpl::Gpu(Box::new(gpu)),
                    active: ActiveBackend::Gpu { adapter_name },
                })
            }
            RendererBackend::Auto => match GpuRenderer::new(width, height) {
                Ok(gpu) => {
                    let adapter_name = gpu.adapter_name().to_string();
                    Ok(Self {
                        inner: BackendImpl::Gpu(Box::new(gpu)),
                        active: ActiveBackend::Gpu { adapter_name },
                    })
                }
                Err(_) => Ok(Self {
                    inner: BackendImpl::Cpu(CpuRenderer::new(width, height)),
                    active: ActiveBackend::Cpu,
                }),
            },
        }
    }

    pub fn backend(&self) -> &ActiveBackend {
        &self.active
    }

    pub fn dimensions(&self) -> (u32, u32) {
        match &self.inner {
            BackendImpl::Gpu(g) => g.dimensions(),
            BackendImpl::Cpu(c) => c.dimensions(),
        }
    }

    /// Access the underlying `gpu::GpuRenderer` when running on the GPU backend.
    pub fn gpu_mut(&mut self) -> Option<&mut gpu::GpuRenderer> {
        match &mut self.inner {
            BackendImpl::Gpu(gpu) => Some(gpu),
            BackendImpl::Cpu(_) => None,
        }
    }

    /// Render `scene` directly into a `wgpu::TextureView` when running on the
    /// GPU backend. Returns `false` if this renderer is using the CPU fallback.
    pub fn render_to_view(&mut self, scene: &SceneFrame, target: &wgpu::TextureView) -> bool {
        match &mut self.inner {
            BackendImpl::Gpu(gpu) => {
                gpu.render_to_view(scene, target);
                true
            }
            BackendImpl::Cpu(_) => false,
        }
    }

    /// Render `scene` into tightly packed RGBA8 bytes (`width * height * 4`).
    pub fn render_frame_rgba(&mut self, scene: &SceneFrame) -> Result<Vec<u8>> {
        match &mut self.inner {
            BackendImpl::Gpu(gpu) => gpu.render_frame_rgba(scene),
            BackendImpl::Cpu(cpu) => Ok(cpu.render_frame_rgba(scene)),
        }
    }

    /// Render a single deterministic timestamp of `project` into RGBA8 bytes.
    pub fn render_project_frame(
        &mut self,
        project: &Project,
        time_secs: f64,
        config: &VisualConfig,
    ) -> Result<Vec<u8>> {
        let mut cfg = config.clone();
        cfg.repair();
        let (w, h) = self.dimensions();
        let timeline = VisualTimeline::from_project(project, &cfg);
        let (hit_y, _) = stage_metrics(w, h, cfg.aspect);
        let keys = keyboard_layout(w as f32);
        let mut particles = ParticleSystem::new();
        particles.advance_to(time_secs, &timeline, &cfg, w as f32, hit_y, &keys);
        let scene = SceneFrame::build(w, h, time_secs, &timeline, &cfg, particles.instances());
        self.render_frame_rgba(&scene)
    }

    /// Render a single deterministic timestamp of `project` and save it as PNG.
    pub fn export_snapshot_png(
        &mut self,
        project: &Project,
        config: &VisualConfig,
        time_secs: f64,
        path: &Path,
    ) -> Result<()> {
        let (w, h) = self.dimensions();
        let rgba = self.render_project_frame(project, time_secs, config)?;
        export::write_png(path, w, h, &rgba)
    }
}

/// Convenience helper: render a single frame of `project` at `time_secs` using
/// `config.dimensions()` and write it as a PNG file, returning the active backend.
pub fn export_snapshot_png(
    project: &Project,
    time_secs: f64,
    mut config: VisualConfig,
    backend: RendererBackend,
    path: &Path,
) -> Result<ActiveBackend> {
    config.repair();
    let (w, h) = config.dimensions();
    let mut renderer = StageRenderer::new(w, h, backend)?;
    renderer.export_snapshot_png(project, &config, time_secs, path)?;
    Ok(renderer.backend().clone())
}

/// Convenience helper: render a single frame of `project` at `time_secs` at
/// `(width, height)` into RGBA8 pixels using `backend`.
pub fn render_project_frame(
    project: &Project,
    config: &VisualConfig,
    width: u32,
    height: u32,
    time_secs: f64,
    backend: RendererBackend,
) -> Result<(Vec<u8>, ActiveBackend)> {
    let mut cfg = config.clone();
    cfg.repair();
    let mut renderer = StageRenderer::new(width, height, backend)?;
    let timeline = VisualTimeline::from_project(project, &cfg);
    let (hit_y, _) = stage_metrics(width, height, cfg.aspect);
    let keys = keyboard_layout(width as f32);
    let mut particles = ParticleSystem::new();
    particles.advance_to(time_secs, &timeline, &cfg, width as f32, hit_y, &keys);
    let scene = SceneFrame::build(
        width,
        height,
        time_secs,
        &timeline,
        &cfg,
        particles.instances(),
    );
    let rgba = renderer.render_frame_rgba(&scene)?;
    Ok((rgba, renderer.backend().clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use surf_core::project::ControlEvent;
    use surf_core::song::{CC_SUSTAIN, Hand, Song, Tempo};

    fn demo_project() -> Project {
        let mut p = Project::from_song(&Song::demo());
        for n in &mut p.tracks[0].regions[0].notes {
            n.hand = Some(if n.key < 60 { Hand::Left } else { Hand::Right });
        }
        let cid_on = p.alloc();
        let cid_off = p.alloc();
        p.tracks[0].regions[0].controls.push(ControlEvent {
            id: cid_on,
            controller: CC_SUSTAIN,
            tick: 0,
            value: 127,
        });
        p.tracks[0].regions[0].controls.push(ControlEvent {
            id: cid_off,
            controller: CC_SUSTAIN,
            tick: 1920,
            value: 0,
        });
        p.tempos = vec![Tempo::ramp(0, 112.0), Tempo::step(1920, 128.0)];
        p.repair();
        p
    }

    fn avg_luma(rgba: &[u8]) -> f64 {
        let mut sum = 0.0f64;
        let pixels = (rgba.len() / 4).max(1) as f64;
        for px in rgba.as_chunks::<4>().0 {
            sum += 0.2126 * px[0] as f64 + 0.7152 * px[1] as f64 + 0.0722 * px[2] as f64;
        }
        sum / pixels
    }

    #[test]
    fn particles_and_scene_are_deterministic_and_sustain_aware() {
        let p = demo_project();
        let cfg = VisualConfig::default();
        let tl = VisualTimeline::from_project(&p, &cfg);
        assert!(!tl.notes.is_empty());
        assert!(!tl.sustains.is_empty());
        assert!(!tl.beats.is_empty());

        let (hit_y, _) = stage_metrics(640, 360, cfg.aspect);
        let keys = keyboard_layout(640.0);

        let mut ps1 = ParticleSystem::new();
        let mut ps2 = ParticleSystem::new();
        ps1.advance_to(0.65, &tl, &cfg, 640.0, hit_y, &keys);
        ps2.advance_to(0.65, &tl, &cfg, 640.0, hit_y, &keys);
        let i1 = ps1.instances();
        let i2 = ps2.instances();
        assert!(!i1.is_empty(), "active demo notes should emit particles");
        assert_eq!(i1.len(), i2.len());
        for (a, b) in i1.iter().zip(i2.iter()) {
            assert_eq!(a.pos_size, b.pos_size);
            assert_eq!(a.color, b.color);
        }

        let scene = SceneFrame::build(640, 360, 0.65, &tl, &cfg, i1);
        assert!(!scene.notes.is_empty());
        assert!(scene.sustain_energy > 0.5);
        assert!(scene.hit_line_energy > 0.0);
        assert_eq!(scene.key_instances().len(), 88);
    }

    #[test]
    fn auto_and_cpu_backends_render_16x9_and_9x16_non_blank_frames() {
        let p = demo_project();
        for aspect in AspectPreset::ALL {
            let cfg = VisualConfig {
                aspect,
                theme: VisualTheme::Obsidian,
                ..VisualConfig::default()
            };
            let (w, h) = match aspect {
                AspectPreset::Landscape16x9 => (320, 180),
                AspectPreset::Portrait9x16 => (180, 320),
            };
            let (rgba_auto, backend) =
                render_project_frame(&p, &cfg, w, h, 0.65, RendererBackend::Auto).unwrap();
            assert_eq!(rgba_auto.len(), (w * h * 4) as usize);
            let luma = avg_luma(&rgba_auto);
            assert!(
                luma > 10.0 && luma < 245.0,
                "rendered frame ({aspect:?}, {backend:?}) looks blank or washed out: luma={luma:.2}"
            );

            // CPU fallback must also be deterministic bit-for-bit across runs.
            let (rgba_cpu_a, _) =
                render_project_frame(&p, &cfg, w, h, 0.65, RendererBackend::Cpu).unwrap();
            let (rgba_cpu_b, _) =
                render_project_frame(&p, &cfg, w, h, 0.65, RendererBackend::Cpu).unwrap();
            assert_eq!(rgba_cpu_a, rgba_cpu_b);
        }
    }

    #[test]
    fn png_snapshot_writes_valid_png_signature() {
        let p = demo_project();
        let cfg = VisualConfig::default();
        let dir = std::env::temp_dir().join(format!("surf-visual-png-{}", std::process::id()));
        let out = dir.join("frame.png");
        let mut renderer = StageRenderer::new(320, 180, RendererBackend::Auto).unwrap();
        renderer.export_snapshot_png(&p, &cfg, 0.65, &out).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.len() > 64);
        assert_eq!(&bytes[0..8], b"\x89PNG\r\n\x1a\n");

        // Top-level convenience helper also succeeds across portrait aspect.
        let out2 = dir.join("portrait.png");
        let portrait_cfg = VisualConfig {
            aspect: AspectPreset::Portrait9x16,
            resolution: VideoResolution::Hd720,
            theme: VisualTheme::Aurora,
            ..VisualConfig::default()
        };
        export_snapshot_png(&p, 0.65, portrait_cfg, RendererBackend::Cpu, &out2).unwrap();
        let bytes2 = std::fs::read(&out2).unwrap();
        assert_eq!(&bytes2[0..8], b"\x89PNG\r\n\x1a\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gpu_render_to_view_and_cpu_luma_parity() {
        let p = demo_project();
        let cfg = VisualConfig {
            theme: VisualTheme::Ember,
            color_mode: VisualColorMode::ByVelocity,
            ..VisualConfig::default()
        };
        let (rgba_cpu, _) =
            render_project_frame(&p, &cfg, 320, 180, 0.65, RendererBackend::Cpu).unwrap();
        let cpu_luma = avg_luma(&rgba_cpu);

        let mut renderer = StageRenderer::new(320, 180, RendererBackend::Auto).unwrap();
        let tl = VisualTimeline::from_project(&p, &cfg);
        let (hit_y, _) = stage_metrics(320, 180, cfg.aspect);
        let keys = keyboard_layout(320.0);
        let mut particles = ParticleSystem::new();
        particles.advance_to(0.65, &tl, &cfg, 320.0, hit_y, &keys);
        let scene = SceneFrame::build(320, 180, 0.65, &tl, &cfg, particles.instances());

        if let Some(gpu) = renderer.gpu_mut() {
            let rgba_gpu = gpu.render_frame_rgba(&scene).unwrap();
            let gpu_luma = avg_luma(&rgba_gpu);
            assert!(
                (gpu_luma - cpu_luma).abs() < 25.0,
                "GPU ({gpu_luma:.1}) and CPU ({cpu_luma:.1}) diverged too far"
            );

            // Exercise the live-preview `render_to_view` entrypoint against a
            // real `wgpu::TextureView` on the same device.
            let target = gpu.device().create_texture(&wgpu::TextureDescriptor {
                label: Some("test-live-view"),
                size: wgpu::Extent3d {
                    width: 320,
                    height: 180,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            let view = target.create_view(&wgpu::TextureViewDescriptor::default());
            gpu.render_to_view(&scene, &view);
        }
    }

    #[test]
    fn ffmpeg_args_configure_h264_yuv420p_aac_faststart() {
        let args: Vec<String> =
            export::ffmpeg_args(1920, 1080, 60, Path::new("mix.wav"), Path::new("out.mp4"))
                .into_iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect();
        assert!(args.contains(&"1920x1080".to_string()));
        assert!(args.contains(&"60".to_string()));
        assert!(args.contains(&"libx264".to_string()));
        assert!(args.contains(&"yuv420p".to_string()));
        assert!(args.contains(&"aac".to_string()));
        assert!(args.contains(&"+faststart".to_string()));
    }
}
