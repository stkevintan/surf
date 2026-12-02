//! Off-thread wrapper around [`VstClient`] so plugin IPC never blocks the UI
//! thread.
//!
//! Each live plugin host owns one worker thread that executes serialized
//! helper RPCs (`open_editor`, `save_state`, `render`, and parking/shutdown)
//! and refreshes non-blocking `alive` and `editor_open` flags between jobs.
//! Real audio continues to flow straight through `RemoteInstrument`'s shared
//! memory without touching this worker.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use anyhow::anyhow;
use surf_audio::Instrument;
use surf_plugin::client::{RenderNote, VstClient};
use surf_plugin::protocol::RenderControl;

const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Minimal plugin host surface driven by [`HostHandle`]'s worker thread.
///
/// Implemented by [`VstClient`] in production and by deterministic fakes in
/// unit tests.
pub(crate) trait PluginClient: Send + 'static {
    fn name(&self) -> &str;
    fn pid(&self) -> Option<u32> {
        None
    }
    fn instrument(&self) -> Box<dyn Instrument>;
    fn open_editor(&mut self) -> anyhow::Result<()>;
    fn editor_open(&mut self) -> bool;
    fn save_state(&mut self, path: &Path) -> anyhow::Result<usize>;
    #[allow(clippy::too_many_arguments)]
    fn render(
        &mut self,
        output: &Path,
        notes: Vec<RenderNote>,
        timed_controls: Vec<RenderControl>,
        duration: f64,
        sample_rate: u32,
        tail_secs: f64,
        controls: Vec<(u8, u8, u8)>,
    ) -> anyhow::Result<(String, f64, f32)>;
    fn is_alive(&mut self) -> bool;
}

/// Factory for loading plugin hosts on background threads.
pub(crate) trait PluginBackend: Send + Sync + 'static {
    fn load(
        &self,
        plugin: &Path,
        sample_rate: u32,
        state_path: Option<&Path>,
    ) -> anyhow::Result<Box<dyn PluginClient>>;
}

/// Production backend backed by out-of-process `surf-vst-host` helpers.
pub(crate) struct VstBackend {
    allow_test_plugin: bool,
}

impl VstBackend {
    pub(crate) fn production() -> Self {
        Self {
            allow_test_plugin: false,
        }
    }

    pub(crate) fn with_test_plugins() -> Self {
        Self {
            allow_test_plugin: true,
        }
    }
}

impl PluginBackend for VstBackend {
    fn load(
        &self,
        plugin: &Path,
        sample_rate: u32,
        state_path: Option<&Path>,
    ) -> anyhow::Result<Box<dyn PluginClient>> {
        let client = if self.allow_test_plugin {
            VstClient::load_test(plugin, sample_rate, state_path)?
        } else {
            VstClient::load(plugin, sample_rate, state_path)?
        };
        Ok(Box::new(client))
    }
}

impl PluginClient for VstClient {
    fn name(&self) -> &str {
        &self.name
    }

    fn pid(&self) -> Option<u32> {
        Some(VstClient::pid(self))
    }

    fn instrument(&self) -> Box<dyn Instrument> {
        Box::new(VstClient::instrument(self))
    }

    fn open_editor(&mut self) -> anyhow::Result<()> {
        VstClient::open_editor(self)
    }

    fn editor_open(&mut self) -> bool {
        VstClient::editor_open(self)
    }

    fn save_state(&mut self, path: &Path) -> anyhow::Result<usize> {
        VstClient::save_state(self, path)
    }

    fn render(
        &mut self,
        output: &Path,
        notes: Vec<RenderNote>,
        timed_controls: Vec<RenderControl>,
        duration: f64,
        sample_rate: u32,
        tail_secs: f64,
        controls: Vec<(u8, u8, u8)>,
    ) -> anyhow::Result<(String, f64, f32)> {
        VstClient::render_with_controls(
            self,
            output,
            notes,
            timed_controls,
            duration,
            sample_rate,
            tail_secs,
            controls,
        )
    }

    fn is_alive(&mut self) -> bool {
        VstClient::is_alive(self)
    }
}

/// Cloneable one-shot completion barrier used to serialize retiring a plugin
/// host (e.g. parking state + shutdown) before reloading the same plugin.
#[derive(Clone, Default)]
pub(crate) struct DoneSignal {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl DoneSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn signal(&self) {
        let (lock, cvar) = &*self.inner;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        cvar.notify_all();
    }

    pub fn wait(&self) {
        let (lock, cvar) = &*self.inner;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = cvar.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn is_done(&self) -> bool {
        let (lock, _) = &*self.inner;
        *lock.lock().unwrap_or_else(|e| e.into_inner())
    }
}

enum HostJob {
    OpenEditor {
        reply: mpsc::Sender<anyhow::Result<()>>,
    },
    SaveState {
        path: PathBuf,
        reply: mpsc::Sender<anyhow::Result<usize>>,
    },
    CaptureState {
        tmp: PathBuf,
        reply: mpsc::Sender<anyhow::Result<(Vec<u8>, bool)>>,
    },
    Render {
        output: PathBuf,
        notes: Vec<RenderNote>,
        timed_controls: Vec<RenderControl>,
        duration: f64,
        sample_rate: u32,
        tail_secs: f64,
        controls: Vec<(u8, u8, u8)>,
        reply: mpsc::Sender<anyhow::Result<(String, f64, f32)>>,
    },
    ParkAndShutdown {
        parked_path: PathBuf,
        done: DoneSignal,
    },
    Shutdown {
        done: DoneSignal,
    },
}

/// Cloneable command handle for queuing work onto a host's worker thread.
#[derive(Clone)]
pub(crate) struct HostSender {
    tx: mpsc::Sender<HostJob>,
}

impl HostSender {
    pub fn request_open_editor(&self, reply: mpsc::Sender<anyhow::Result<()>>) {
        if let Err(mpsc::SendError(HostJob::OpenEditor { reply })) =
            self.tx.send(HostJob::OpenEditor { reply })
        {
            let _ = reply.send(Err(anyhow!("plugin host worker stopped")));
        }
    }

    pub fn request_save_state(&self, path: PathBuf, reply: mpsc::Sender<anyhow::Result<usize>>) {
        if let Err(mpsc::SendError(HostJob::SaveState { reply, .. })) =
            self.tx.send(HostJob::SaveState { path, reply })
        {
            let _ = reply.send(Err(anyhow!("plugin host worker stopped")));
        }
    }

    /// Queue a plugin state capture on this host's worker thread immediately
    /// (non-blocking) and return the receiver for the captured state bytes and
    /// whether the plugin's editor was open after capture.
    ///
    /// Enqueuing on the UI thread guarantees the capture is ordered ahead of
    /// any subsequent `ParkAndShutdown` / `Shutdown` if the user unloads the
    /// plugin while the save is still in flight.
    pub fn queue_capture_state(
        &self,
        tmp: PathBuf,
    ) -> mpsc::Receiver<anyhow::Result<(Vec<u8>, bool)>> {
        let (reply, rx) = mpsc::channel();
        if let Err(mpsc::SendError(HostJob::CaptureState { reply, .. })) =
            self.tx.send(HostJob::CaptureState { tmp, reply })
        {
            let _ = reply.send(Err(anyhow!("plugin host worker stopped")));
        }
        rx
    }

    /// Queue an offline stem render on this host's worker thread immediately
    /// (non-blocking) and return the receiver for the render result.
    ///
    /// Enqueuing on the UI thread guarantees the render is ordered ahead of any
    /// subsequent host retirement if the user unloads the plugin mid-export.
    #[allow(clippy::too_many_arguments)]
    pub fn queue_render(
        &self,
        output: PathBuf,
        notes: Vec<RenderNote>,
        timed_controls: Vec<RenderControl>,
        duration: f64,
        sample_rate: u32,
        tail_secs: f64,
        controls: Vec<(u8, u8, u8)>,
    ) -> mpsc::Receiver<anyhow::Result<(String, f64, f32)>> {
        let (reply, rx) = mpsc::channel();
        if let Err(mpsc::SendError(HostJob::Render { reply, .. })) = self.tx.send(HostJob::Render {
            output,
            notes,
            timed_controls,
            duration,
            sample_rate,
            tail_secs,
            controls,
            reply,
        }) {
            let _ = reply.send(Err(anyhow!("plugin host worker stopped")));
        }
        rx
    }
}

/// Handle to a running plugin host's dedicated worker thread.
///
/// All methods on [`HostHandle`], including [`Drop`], are non-blocking: every
/// teardown path queues a shutdown job onto the worker thread so the UI thread
/// never blocks waiting for slow RPCs (such as offline renders or `save_state`)
/// or helper teardown.
pub(crate) struct HostHandle {
    tx: Option<mpsc::Sender<HostJob>>,
    pid: Option<u32>,
    alive: Arc<AtomicBool>,
    editor_open: Arc<AtomicBool>,
}

impl HostHandle {
    pub fn spawn(client: Box<dyn PluginClient>) -> (Self, String, Box<dyn Instrument>) {
        let name = client.name().to_string();
        let pid = client.pid();
        let instrument = client.instrument();
        let (tx, rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let editor_open = Arc::new(AtomicBool::new(false));
        let alive_bg = Arc::clone(&alive);
        let editor_bg = Arc::clone(&editor_open);
        std::thread::spawn(move || {
            worker_loop(client, rx, alive_bg, editor_bg);
        });
        (
            Self {
                tx: Some(tx),
                pid,
                alive,
                editor_open,
            },
            name,
            instrument,
        )
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn editor_open(&self) -> bool {
        self.editor_open.load(Ordering::Acquire)
    }

    pub fn sender(&self) -> HostSender {
        HostSender {
            tx: self
                .tx
                .as_ref()
                .expect("HostHandle sender requested after shutdown")
                .clone(),
        }
    }

    /// Save the plugin's state to `parked_path` and tear down the host on its
    /// worker thread without blocking the caller.
    pub fn park_and_shutdown_async(mut self, parked_path: PathBuf) -> DoneSignal {
        let done = DoneSignal::new();
        if let Some(tx) = self.tx.take() {
            if tx
                .send(HostJob::ParkAndShutdown {
                    parked_path,
                    done: done.clone(),
                })
                .is_err()
            {
                done.signal();
            }
        } else {
            done.signal();
        }
        done
    }

    /// Tear down the host on its worker thread without blocking the caller.
    pub fn shutdown_async(mut self) -> DoneSignal {
        let done = DoneSignal::new();
        if let Some(tx) = self.tx.take() {
            if tx.send(HostJob::Shutdown { done: done.clone() }).is_err() {
                done.signal();
            }
        } else {
            done.signal();
        }
        done
    }
}

impl Drop for HostHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(HostJob::Shutdown {
                done: DoneSignal::new(),
            });
        }
    }
}

fn worker_loop(
    mut client: Box<dyn PluginClient>,
    rx: mpsc::Receiver<HostJob>,
    alive: Arc<AtomicBool>,
    editor_open: Arc<AtomicBool>,
) {
    let mut finish_signal: Option<DoneSignal> = None;

    loop {
        match rx.recv_timeout(HEALTH_POLL_INTERVAL) {
            Ok(job) => match job {
                HostJob::OpenEditor { reply } => {
                    let res = client.open_editor();
                    let failed = res.is_err();
                    if failed && !client.is_alive() {
                        alive.store(false, Ordering::Release);
                        editor_open.store(false, Ordering::Release);
                    } else {
                        editor_open.store(client.editor_open(), Ordering::Release);
                    }
                    let _ = reply.send(res);
                }
                HostJob::SaveState { path, reply } => {
                    let res = save_state_to_file(client.as_mut(), &path);
                    let failed = res.is_err();
                    if failed && !client.is_alive() {
                        alive.store(false, Ordering::Release);
                        editor_open.store(false, Ordering::Release);
                    } else {
                        editor_open.store(client.editor_open(), Ordering::Release);
                    }
                    let _ = reply.send(res);
                }
                HostJob::CaptureState { tmp, reply } => {
                    let res = save_state_to_file(client.as_mut(), &tmp)
                        .and_then(|_| Ok(std::fs::read(&tmp)?));
                    let _ = std::fs::remove_file(&tmp);
                    let failed = res.is_err();
                    let open = if failed && !client.is_alive() {
                        alive.store(false, Ordering::Release);
                        editor_open.store(false, Ordering::Release);
                        false
                    } else {
                        let open = client.editor_open();
                        editor_open.store(open, Ordering::Release);
                        open
                    };
                    let _ = reply.send(res.map(|bytes| (bytes, open)));
                }
                HostJob::Render {
                    output,
                    notes,
                    timed_controls,
                    duration,
                    sample_rate,
                    tail_secs,
                    controls,
                    reply,
                } => {
                    let res = client.render(
                        &output,
                        notes,
                        timed_controls,
                        duration,
                        sample_rate,
                        tail_secs,
                        controls,
                    );
                    let failed = res.is_err();
                    if failed && !client.is_alive() {
                        alive.store(false, Ordering::Release);
                        editor_open.store(false, Ordering::Release);
                    }
                    let _ = reply.send(res);
                }
                HostJob::ParkAndShutdown { parked_path, done } => {
                    let _ = save_state_to_file(client.as_mut(), &parked_path);
                    finish_signal = Some(done);
                    break;
                }
                HostJob::Shutdown { done } => {
                    finish_signal = Some(done);
                    break;
                }
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let open = client.editor_open();
                editor_open.store(open, Ordering::Release);
                if !client.is_alive() {
                    alive.store(false, Ordering::Release);
                    editor_open.store(false, Ordering::Release);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Drop the plugin client before signaling completion so a reload waiting
    // on this signal never overlaps with the dying helper process.
    drop(client);
    editor_open.store(false, Ordering::Release);
    if let Some(done) = finish_signal {
        done.signal();
    }
}

fn save_state_to_file(client: &mut dyn PluginClient, path: &Path) -> anyhow::Result<usize> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    client.save_state(path)
}
