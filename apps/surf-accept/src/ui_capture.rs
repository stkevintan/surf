//! Stage 2: Launch Surf across `SURF_UI` view presets, capture OS-native window
//! screenshots, validate the PNGs are non-blank, and assert clean window close.

use std::collections::HashSet;
use std::fs::{self, File};
#[cfg(any(windows, test))]
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::report::{CaseResult, CaseStatus};

/// Default view presets exercised by Gate 2.
pub const DEFAULT_UI_VIEWS: &[&str] = &["tracks", "perform", "mixer", "events", "library", "duet"];

/// Minimum acceptable window screenshot dimensions (logical/physical pixels).
const MIN_WIDTH: u32 = 320;
const MIN_HEIGHT: u32 = 240;

/// Minimum number of distinct quantized RGB colors required to consider a
/// captured frame rendered rather than a blank/uniform surface.
const MIN_DISTINCT_COLORS: usize = 8;

/// Minimum luminance span (0..=255) across sampled pixels.
const MIN_LUMA_SPAN: u8 = 12;

#[derive(Clone, Debug)]
pub struct UiCaptureConfig {
    pub surf_bin: PathBuf,
    pub out_dir: PathBuf,
    pub views: Vec<String>,
    pub settle: Duration,
    pub window_timeout: Duration,
    pub close_timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageMetrics {
    pub width: u32,
    pub height: u32,
    pub distinct_colors: usize,
    pub luma_span: u8,
    pub file_bytes: u64,
}

/// Run the GUI screenshot + clean-exit sweep for every requested view preset.
pub fn run_ui_suite(cfg: &UiCaptureConfig) -> Vec<CaseResult> {
    if let Some(reason) = headless_skip_reason() {
        return cfg
            .views
            .iter()
            .map(|view| CaseResult {
                id: format!("ui.{view}"),
                stage: "ui".into(),
                status: CaseStatus::Skip,
                duration_ms: 0,
                detail: reason.clone(),
                artifact: None,
            })
            .collect();
    }

    let shots_dir = cfg.out_dir.join("screenshots");
    if let Err(err) = fs::create_dir_all(&shots_dir) {
        return vec![CaseResult {
            id: "ui.setup".into(),
            stage: "ui".into(),
            status: CaseStatus::Fail,
            duration_ms: 0,
            detail: format!("failed to create {}: {err}", shots_dir.display()),
            artifact: None,
        }];
    }

    let tmp_root = cfg.out_dir.join(".tmp-ui");
    let mut results = Vec::with_capacity(cfg.views.len());
    for view in &cfg.views {
        let start = Instant::now();
        let state_dir = tmp_root.join(format!("state-{}", sanitize_name(view)));
        let shot_name = format!("{}.png", sanitize_name(view));
        let shot_path = shots_dir.join(&shot_name);
        let rel_artifact = format!("screenshots/{shot_name}");

        let outcome = capture_single_view(cfg, view, &state_dir, &shot_path);
        let _ = fs::remove_dir_all(&state_dir);

        let duration_ms = start.elapsed().as_millis() as u64;
        match outcome {
            Ok(metrics) => results.push(CaseResult {
                id: format!("ui.{view}"),
                stage: "ui".into(),
                status: CaseStatus::Pass,
                duration_ms,
                detail: format!(
                    "{}x{} PNG ({} KiB, {} colors, luma span {}), clean exit",
                    metrics.width,
                    metrics.height,
                    metrics.file_bytes.div_ceil(1024),
                    metrics.distinct_colors,
                    metrics.luma_span
                ),
                artifact: Some(rel_artifact),
            }),
            Err(err) => {
                let artifact = shot_path.exists().then_some(rel_artifact);
                results.push(CaseResult {
                    id: format!("ui.{view}"),
                    stage: "ui".into(),
                    status: CaseStatus::Fail,
                    duration_ms,
                    detail: format!("{err:#}"),
                    artifact,
                });
            }
        }
    }
    let _ = fs::remove_dir_all(&tmp_root);
    results
}

fn capture_single_view(
    cfg: &UiCaptureConfig,
    view: &str,
    state_dir: &Path,
    shot_path: &Path,
) -> Result<ImageMetrics> {
    let _ = fs::remove_dir_all(state_dir);
    fs::create_dir_all(state_dir)
        .with_context(|| format!("create isolated state dir {}", state_dir.display()))?;
    let _ = fs::remove_file(shot_path);

    let mut cmd = Command::new(&cfg.surf_bin);
    cmd.env("SURF_UI", view)
        .env("SURF_STATE_DIR", state_dir)
        .env("SURF_NO_EDITOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("launch {}", cfg.surf_bin.display()))?;

    let result = drive_and_capture(&mut child, cfg, shot_path);

    // Ensure the child never leaks if capture or close failed.
    if matches!(child.try_wait(), Ok(None)) {
        let _ = child.kill();
        let _ = child.wait();
    }

    result
}

fn drive_and_capture(
    child: &mut Child,
    cfg: &UiCaptureConfig,
    shot_path: &Path,
) -> Result<ImageMetrics> {
    let pid = child.id();

    let window_id = wait_for_window(child, pid, cfg.window_timeout)?;

    // Let the first few GPUI frames render and settle while checking for early panics.
    let settle_deadline = Instant::now() + cfg.settle;
    while Instant::now() < settle_deadline {
        if let Some(status) = child.try_wait().context("poll surf process")? {
            let stderr = drain_stderr(child);
            bail!("surf exited prematurely ({status}) during settle: {stderr}");
        }
        std::thread::sleep(Duration::from_millis(80));
    }

    capture_window_png(window_id, shot_path)?;
    let metrics = validate_png_file(shot_path)?;

    // Confirm the process is still healthy right after capture, then ask it to close cleanly.
    if let Some(status) = child.try_wait().context("poll surf after capture")? {
        let stderr = drain_stderr(child);
        bail!("surf exited unexpectedly ({status}) after capture: {stderr}");
    }

    let close_kind = request_clean_close(window_id, pid)?;
    let close_deadline = Instant::now() + cfg.close_timeout;
    loop {
        if let Some(status) = child.try_wait().context("wait for clean close")? {
            if !exit_status_is_clean(status, close_kind) {
                let stderr = drain_stderr(child);
                bail!("surf exited with non-zero status {status} on close: {stderr}");
            }
            break;
        }
        if Instant::now() >= close_deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "surf did not close within {:.1}s after close request",
                cfg.close_timeout.as_secs_f64()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    Ok(metrics)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseKind {
    Graceful,
    #[cfg(unix)]
    Signal(i32),
}

fn exit_status_is_clean(status: std::process::ExitStatus, close_kind: CloseKind) -> bool {
    if status.success() {
        return true;
    }
    #[cfg(unix)]
    if let CloseKind::Signal(sig) = close_kind {
        use std::os::unix::process::ExitStatusExt;
        return status.signal() == Some(sig);
    }
    #[cfg(not(unix))]
    let _ = close_kind;
    false
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}...", &s[..idx]),
        None => s.to_string(),
    }
}

fn drain_stderr(child: &mut Child) -> String {
    use std::io::Read;
    let mut buf = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut buf);
    }
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        "(no stderr)".into()
    } else {
        truncate_chars(trimmed, 400)
    }
}

pub fn sanitize_name(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = clean.trim_matches('-');
    if trimmed.is_empty() {
        "view".into()
    } else {
        trimmed.to_string()
    }
}

/// Write an RGB24 buffer to `path` as a compressed PNG.
#[cfg(any(windows, test))]
pub fn write_rgb_png(path: &Path, width: u32, height: u32, rgb: &[u8]) -> Result<()> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| anyhow::anyhow!("image dimensions overflow"))?;
    if rgb.len() != expected {
        bail!(
            "RGB buffer size mismatch: got {}, expected {} ({width}x{height}x3)",
            rgb.len(),
            expected
        );
    }
    let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
    let writer = BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder.write_header().context("write PNG header")?;
    png_writer
        .write_image_data(rgb)
        .context("write PNG image data")?;
    Ok(())
}

/// Decode a PNG on disk and verify its dimensions and pixel diversity so a
/// black/blank/corrupted capture fails Gate 2 instead of silently passing.
pub fn validate_png_file(path: &Path) -> Result<ImageMetrics> {
    let file_bytes = fs::metadata(path)
        .with_context(|| format!("stat screenshot {}", path.display()))?
        .len();
    let file = File::open(path).with_context(|| format!("open screenshot {}", path.display()))?;
    let mut decoder = png::Decoder::new(file);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .with_context(|| format!("decode PNG header {}", path.display()))?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .with_context(|| format!("decode PNG frame {}", path.display()))?;
    let bytes = &buf[..info.buffer_size()];

    if info.width < MIN_WIDTH || info.height < MIN_HEIGHT {
        bail!(
            "screenshot too small: {}x{} (minimum {}x{})",
            info.width,
            info.height,
            MIN_WIDTH,
            MIN_HEIGHT
        );
    }

    let (distinct_colors, luma_span) =
        measure_pixel_diversity(bytes, info.color_type, info.width, info.height)?;
    if distinct_colors < MIN_DISTINCT_COLORS || luma_span < MIN_LUMA_SPAN {
        bail!(
            "screenshot appears blank or uniform ({}x{}, {} distinct colors, luma span {})",
            info.width,
            info.height,
            distinct_colors,
            luma_span
        );
    }

    Ok(ImageMetrics {
        width: info.width,
        height: info.height,
        distinct_colors,
        luma_span,
        file_bytes,
    })
}

fn measure_pixel_diversity(
    bytes: &[u8],
    color_type: png::ColorType,
    width: u32,
    height: u32,
) -> Result<(usize, u8)> {
    let bpp: usize = match color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Indexed => bail!("unexpected unexpanded indexed PNG"),
    };
    let total_pixels = (width as usize).saturating_mul(height as usize);
    if bytes.len() < total_pixels.saturating_mul(bpp) {
        bail!("truncated PNG pixel buffer");
    }

    // Sample on a coarse stride (~4000 pixels) so validation is instant even on 4K displays.
    let stride = (total_pixels / 4096).max(1);
    let mut buckets: HashSet<u16> = HashSet::new();
    let mut min_luma = u8::MAX;
    let mut max_luma = 0u8;

    for px in (0..total_pixels).step_by(stride) {
        let off = px * bpp;
        let (r, g, b) = match bpp {
            1 | 2 => (bytes[off], bytes[off], bytes[off]),
            _ => (bytes[off], bytes[off + 1], bytes[off + 2]),
        };
        let key = (((r as u16) >> 4) << 8) | (((g as u16) >> 4) << 4) | ((b as u16) >> 4);
        buckets.insert(key);
        let luma = ((r as u32 * 77 + g as u32 * 150 + b as u32 * 29) >> 8) as u8;
        min_luma = min_luma.min(luma);
        max_luma = max_luma.max(luma);
    }

    Ok((buckets.len(), max_luma.saturating_sub(min_luma)))
}

// ---------------------------------------------------------------------------
// Platform-specific window lookup, screenshot capture, and clean close
// ---------------------------------------------------------------------------

#[cfg(windows)]
type WindowHandle = isize;

#[cfg(not(windows))]
type WindowHandle = u64;

#[cfg(windows)]
fn headless_skip_reason() -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn headless_skip_reason() -> Option<String> {
    None
}

#[cfg(all(unix, not(target_os = "macos")))]
fn headless_skip_reason() -> Option<String> {
    let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    if !has_display {
        return Some("headless Linux environment (no DISPLAY or WAYLAND_DISPLAY)".into());
    }
    None
}

#[cfg(windows)]
fn wait_for_window(child: &mut Child, pid: u32, timeout: Duration) -> Result<WindowHandle> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child
            .try_wait()
            .context("poll surf while waiting for window")?
        {
            let stderr = drain_stderr(child);
            bail!("surf exited ({status}) before opening a window: {stderr}");
        }
        if let Some(hwnd) = find_main_window_for_pid(pid) {
            return Ok(hwnd);
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out after {:.1}s waiting for Surf window (pid {pid})",
                timeout.as_secs_f64()
            );
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

#[cfg(windows)]
fn find_main_window_for_pid(target_pid: u32) -> Option<WindowHandle> {
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
    };
    use windows::core::BOOL;

    struct Search {
        pid: u32,
        best: Option<(isize, i64)>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let state = &mut *(lparam.0 as *mut Search);
            let mut win_pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut win_pid));
            if win_pid != state.pid || !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_ok() {
                let w = (rect.right - rect.left) as i64;
                let h = (rect.bottom - rect.top) as i64;
                if w >= MIN_WIDTH as i64 && h >= MIN_HEIGHT as i64 {
                    let area = w * h;
                    if state.best.is_none_or(|(_, best_area)| area > best_area) {
                        state.best = Some((hwnd.0 as isize, area));
                    }
                }
            }
            BOOL(1)
        }
    }

    let mut search = Search {
        pid: target_pid,
        best: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut search as *mut Search as isize));
    }
    search.best.map(|(hwnd, _)| hwnd)
}

#[cfg(windows)]
fn capture_window_png(hwnd_raw: WindowHandle, out_path: &Path) -> Result<()> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    let mut rect = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut rect).context("GetWindowRect failed")?;
    }
    let width = (rect.right - rect.left).max(0) as u32;
    let height = (rect.bottom - rect.top).max(0) as u32;
    if width < MIN_WIDTH || height < MIN_HEIGHT {
        bail!("window rect too small for capture: {width}x{height}");
    }

    let rgb = unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            bail!("GetDC(NULL) returned invalid handle");
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen_dc);
            bail!("CreateCompatibleDC failed");
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bitmap =
            match CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bmp) if !bmp.is_invalid() && !bits.is_null() => bmp,
                Ok(_) => {
                    let _ = DeleteDC(mem_dc);
                    ReleaseDC(None, screen_dc);
                    bail!("CreateDIBSection returned null bitmap");
                }
                Err(err) => {
                    let _ = DeleteDC(mem_dc);
                    ReleaseDC(None, screen_dc);
                    return Err(err).context("CreateDIBSection failed");
                }
            };

        let prev = SelectObject(mem_dc, bitmap.into());
        let pixel_bytes = (width as usize) * (height as usize) * 4;
        std::ptr::write_bytes(bits as *mut u8, 0, pixel_bytes);

        // PW_RENDERFULLCONTENT = 2 captures DirectX / DirectComposition GPUI surfaces.
        let printed = PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(2)).as_bool();
        let mut bgra = std::slice::from_raw_parts(bits as *const u8, pixel_bytes).to_vec();

        // Fallback to desktop BitBlt if PrintWindow failed or returned a uniform black buffer.
        if !printed || is_uniform_bgra(&bgra, width, height) {
            let _ = BitBlt(
                mem_dc,
                0,
                0,
                width as i32,
                height as i32,
                Some(screen_dc),
                rect.left,
                rect.top,
                SRCCOPY,
            );
            bgra.copy_from_slice(std::slice::from_raw_parts(bits as *const u8, pixel_bytes));
        }

        SelectObject(mem_dc, prev);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);

        bgra_to_rgb(&bgra)
    };

    write_rgb_png(out_path, width, height, &rgb)
}

#[cfg(windows)]
fn is_uniform_bgra(bgra: &[u8], width: u32, height: u32) -> bool {
    let total = (width as usize).saturating_mul(height as usize);
    if total == 0 || bgra.len() < total * 4 {
        return true;
    }
    let stride = (total / 1024).max(1);
    let first = &bgra[0..3];
    for px in (0..total).step_by(stride) {
        let off = px * 4;
        if &bgra[off..off + 3] != first {
            return false;
        }
    }
    true
}

#[cfg(windows)]
fn bgra_to_rgb(bgra: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((bgra.len() / 4) * 3);
    for chunk in bgra.as_chunks::<4>().0 {
        rgb.push(chunk[2]);
        rgb.push(chunk[1]);
        rgb.push(chunk[0]);
    }
    rgb
}

#[cfg(windows)]
fn request_clean_close(hwnd_raw: WindowHandle, _pid: u32) -> Result<CloseKind> {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    unsafe {
        PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0))
            .context("PostMessageW(WM_CLOSE) failed")?;
    }
    Ok(CloseKind::Graceful)
}

#[cfg(target_os = "macos")]
fn wait_for_window(child: &mut Child, pid: u32, timeout: Duration) -> Result<WindowHandle> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child
            .try_wait()
            .context("poll surf while waiting for window")?
        {
            let stderr = drain_stderr(child);
            bail!("surf exited ({status}) before opening a window: {stderr}");
        }
        if let Some(wid) = find_macos_window_id(pid) {
            return Ok(wid);
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out after {:.1}s waiting for Surf macOS window (pid {pid})",
                timeout.as_secs_f64()
            );
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

#[cfg(target_os = "macos")]
fn find_macos_window_id(pid: u32) -> Option<WindowHandle> {
    let script = format!(
        "import CoreGraphics\n\
         let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] ?? []\n\
         for w in list {{\n\
           if (w[kCGWindowOwnerPID as String] as? Int) == {pid},\n\
              let b = w[kCGWindowBounds as String] as? [String: Any],\n\
              let width = b[\"Width\"] as? Double, let height = b[\"Height\"] as? Double,\n\
              width >= {MIN_WIDTH}, height >= {MIN_HEIGHT},\n\
              let num = w[kCGWindowNumber as String] as? UInt64 {{\n\
             print(num); break\n\
           }}\n\
         }}"
    );
    let out = Command::new("swift").arg("-e").arg(script).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .ok()
}

#[cfg(target_os = "macos")]
fn capture_window_png(window_id: WindowHandle, out_path: &Path) -> Result<()> {
    let status = Command::new("screencapture")
        .args(["-x", "-o", "-l", &window_id.to_string()])
        .arg(out_path)
        .status()
        .context("run screencapture")?;
    if !status.success() {
        bail!("screencapture failed with {status} (check macOS Screen Recording permission)");
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn wait_for_window(child: &mut Child, pid: u32, timeout: Duration) -> Result<WindowHandle> {
    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let mut try_xdotool = !is_wayland && std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let wait = if try_xdotool {
        timeout
    } else {
        timeout.min(Duration::from_millis(800))
    };
    let deadline = Instant::now() + wait;
    let fallback_deadline = Instant::now() + timeout.min(Duration::from_millis(800));
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().context("poll surf during startup")? {
            let stderr = drain_stderr(child);
            bail!("surf exited ({status}) during startup: {stderr}");
        }
        if try_xdotool {
            match find_x11_window_id(pid) {
                Ok(Some(wid)) => return Ok(wid),
                Ok(None) => {}
                Err(()) => try_xdotool = false,
            }
        }
        if !try_xdotool && Instant::now() >= fallback_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    Ok(0)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn find_x11_window_id(pid: u32) -> std::result::Result<Option<WindowHandle>, ()> {
    let out = Command::new("xdotool")
        .args(["search", "--onlyvisible", "--pid", &pid.to_string()])
        .output()
        .map_err(|_| ())?;
    if !out.status.success() {
        return Ok(None);
    }
    let wid = String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| line.trim().parse::<u64>().ok());
    Ok(wid)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn capture_window_png(_window_id: WindowHandle, out_path: &Path) -> Result<()> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
        let status = Command::new("grim").arg(out_path).status();
        if let Ok(s) = status
            && s.success()
        {
            return Ok(());
        }
    }
    for (tool, args) in [("import", vec!["-window", "root"]), ("scrot", vec!["-o"])] {
        let mut cmd = Command::new(tool);
        cmd.args(&args).arg(out_path);
        if let Ok(status) = cmd.status()
            && status.success()
        {
            return Ok(());
        }
    }
    bail!("no Linux screenshot tool succeeded (install `grim`, ImageMagick `import`, or `scrot`)")
}

#[cfg(target_os = "macos")]
fn request_clean_close(_window_id: WindowHandle, pid: u32) -> Result<CloseKind> {
    let script = format!(
        "import AppKit\n\
         if let app = NSRunningApplication(processIdentifier: {pid}), app.terminate() {{\n\
           print(\"ok\")\n\
         }}"
    );
    if let Ok(out) = Command::new("swift").arg("-e").arg(script).output()
        && out.status.success()
        && String::from_utf8_lossy(&out.stdout).trim() == "ok"
    {
        return Ok(CloseKind::Graceful);
    }
    send_sigterm(pid)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn request_clean_close(window_id: WindowHandle, pid: u32) -> Result<CloseKind> {
    let target = if window_id != 0 {
        Some(window_id)
    } else {
        find_x11_window_id(pid).ok().flatten()
    };
    if let Some(wid) = target {
        let hex_wid = format!("0x{wid:x}");
        if let Ok(status) = Command::new("wmctrl")
            .args(["-i", "-c", &hex_wid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            && status.success()
        {
            return Ok(CloseKind::Graceful);
        }
        if let Ok(status) = Command::new("xdotool")
            .args(["windowquit", &wid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            && status.success()
        {
            return Ok(CloseKind::Graceful);
        }
    }
    send_sigterm(pid)
}

#[cfg(unix)]
fn send_sigterm(pid: u32) -> Result<CloseKind> {
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    if rc != 0 {
        bail!(
            "SIGTERM to pid {pid} failed: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(CloseKind::Signal(libc::SIGTERM))
}

/// Force-terminate a process by OS PID (used by Stage 3 plugin crash recovery).
pub fn force_kill_pid(pid: u32) -> Result<()> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, false, pid)
                .with_context(|| format!("OpenProcess(PROCESS_TERMINATE, {pid})"))?;
            let term = TerminateProcess(handle, 1);
            let _ = CloseHandle(handle);
            term.with_context(|| format!("TerminateProcess({pid})"))?;
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        if rc != 0 {
            bail!(
                "SIGKILL pid {pid} failed: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_png_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("surf-accept-png-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        dir.join(name)
    }

    #[test]
    fn png_roundtrip_accepts_rendered_frame_and_rejects_blank_frame() {
        let w = 400u32;
        let h = 300u32;

        // 1. Rendered gradient with UI-like contrast should pass.
        let mut rendered = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                rendered.push(((x * 255) / w) as u8);
                rendered.push(((y * 255) / h) as u8);
                rendered.push((((x + y) * 128) / (w + h)) as u8);
            }
        }
        let good = temp_png_path("good.png");
        write_rgb_png(&good, w, h, &rendered).unwrap();
        let metrics = validate_png_file(&good).unwrap();
        assert_eq!(metrics.width, w);
        assert_eq!(metrics.height, h);
        assert!(metrics.distinct_colors >= MIN_DISTINCT_COLORS);
        assert!(metrics.luma_span >= MIN_LUMA_SPAN);
        let _ = fs::remove_file(&good);

        // 2. Solid black frame should be rejected as blank.
        let blank = vec![0u8; (w * h * 3) as usize];
        let bad = temp_png_path("blank.png");
        write_rgb_png(&bad, w, h, &blank).unwrap();
        let err = validate_png_file(&bad).unwrap_err().to_string();
        assert!(err.contains("blank or uniform"), "unexpected error: {err}");
        let _ = fs::remove_file(&bad);
    }

    #[test]
    fn sanitize_name_handles_compound_surf_ui_specs() {
        assert_eq!(
            sanitize_name("perform,no-inspector"),
            "perform-no-inspector"
        );
        assert_eq!(sanitize_name("Tracks"), "tracks");
        assert_eq!(sanitize_name("///"), "view");
    }

    #[test]
    fn truncate_chars_preserves_multibyte_utf8_boundaries() {
        let sample = "Ready · ⌘S … 钢琴测试".repeat(40);
        let out = truncate_chars(&sample, 400);
        assert!(out.ends_with("..."));
        assert_eq!(out.chars().count(), 403);
        assert_eq!(truncate_chars("short · ⌘", 400), "short · ⌘");
    }

    #[cfg(unix)]
    #[test]
    fn exit_status_is_clean_accepts_expected_sigterm_only() {
        use std::os::unix::process::ExitStatusExt;
        let term = std::process::ExitStatus::from_raw(libc::SIGTERM);
        let kill = std::process::ExitStatus::from_raw(libc::SIGKILL);
        assert!(exit_status_is_clean(term, CloseKind::Signal(libc::SIGTERM)));
        assert!(!exit_status_is_clean(term, CloseKind::Graceful));
        assert!(!exit_status_is_clean(
            kill,
            CloseKind::Signal(libc::SIGTERM)
        ));
    }
}
