//! Parent side: [`EngineSupervisor`], the single owner of the transcribe.cpp
//! worker process.
//!
//! One owner thread works through a command queue and holds the only worker
//! slot, the loaded model's spec and any active stream, so "at most one
//! model worker alive" holds by construction. Callers' commands wait their
//! turn; waiting in the queue (e.g. behind a model load) is never a timeout.
//! Only [`EngineSupervisor::cancel`] and device probes bypass the queue: a
//! probe runs its own short-lived, model-less worker on the caller's thread,
//! so a hung GPU driver can't hold up dictation behind it.
//!
//! A worker that will only use the CPU is started CPU-only, so it never
//! registers a GPU backend. One rule decides: the spec it loads asks for
//! [`Backend::Cpu`] (the user's choice, or a fallback after a GPU failure),
//! or the host must not use the GPU at all.

use super::protocol::{
    encode_message, read_message, DeviceInfo, DeviceSelector, LoadedInfo, Request, Response,
};
use super::worker::LOG_LINE_PREFIX;
use super::{CPU_ONLY_FLAG, LOG_LEVEL_ENV, WORKER_FLAG};
use log::{debug, error, info, warn, Level};
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command as ProcessCommand, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};
use transcribe_cpp::{Backend, RunOptions, StreamOptions, StreamText, StreamUpdate, Transcript};

/// Spawn, backend init and device listing. Listing first opens the GPU,
/// which on macOS compiles ggml's Metal library when the system shader cache
/// does not hold it yet (~15 s after an install or update).
const HELLO_TIMEOUT: Duration = Duration::from_secs(60);
/// Model loads stay generous: a slow load is slow, not hung (#1841).
const LOAD_TIMEOUT: Duration = Duration::from_secs(180);
/// Floor for stream calls that do no decoding (begin, reset).
const CALL_FLOOR: Duration = Duration::from_secs(30);
/// How long a worker gets to exit after its stdin closes before it's killed.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// Backoff between reconnect attempts when a remote server is still booting or restarting.
const REMOTE_RECONNECT_BACKOFF: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(6),
];
/// Native stderr lines kept for crash reports (a `GGML_ASSERT` message lands
/// here right before an abort).
const STDERR_TAIL_LINES: usize = 64;
const SAMPLE_RATE: f64 = 16_000.0;

/// How long decoding work may take before its worker counts as hung, by the
/// device the model runs on. On a GPU a hang is recovered from (retried on
/// CPU), so it should be caught soon. On CPU a hang is never retried, so the
/// deadline only decides when to give up: a slow machine must not be
/// mistaken for a hung one.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Deadlines {
    /// Floor for a stream feed or finalize, so sub-second chunks and
    /// first-use shader compiles are not mistaken for hangs.
    call_floor: Duration,
    /// Floor for a batch run. A run has a fixed cost however short the
    /// clip: Whisper always encodes a full 30 s window, which on CPU takes
    /// seconds even for a 1 s clip.
    run_floor: Duration,
    /// Work on N seconds of audio may take up to this many times N.
    audio_factor: f64,
}

const GPU_DEADLINES: Deadlines = Deadlines {
    call_floor: Duration::from_secs(30),
    run_floor: Duration::from_secs(60),
    audio_factor: 10.0,
};

/// A single CPU feed or finalize can take well over 10 s, and a large model
/// on an older CPU runs slower than real time.
const CPU_DEADLINES: Deadlines = Deadlines {
    call_floor: Duration::from_secs(120),
    run_floor: Duration::from_secs(300),
    audio_factor: 20.0,
};

// A remote server may advertise CPU while using an accelerator. Killing its
// transport does not stop inference there, so CPU's 20x budget is inappropriate.
const REMOTE_DEADLINES: Deadlines = Deadlines {
    call_floor: Duration::from_secs(90),
    run_floor: Duration::from_secs(90),
    audio_factor: 6.0,
};
/// A remote server remains the authority on its own cold-load budget, but a
/// malformed peer must not make the client wait effectively forever.
const MAX_REMOTE_COLD_LOAD_WAIT: Duration = Duration::from_secs(900);
/// Leave room for the buffered replay before the audio-scaled decode deadline.
const REMOTE_COLD_LOAD_HEADROOM: Duration = Duration::from_secs(15);

impl Deadlines {
    fn for_device(on_gpu: bool) -> Self {
        if on_gpu {
            GPU_DEADLINES
        } else {
            CPU_DEADLINES
        }
    }

    /// Deadline for stream work on `samples` of 16 kHz audio.
    fn audio(&self, samples: usize) -> Duration {
        self.call_floor.max(Duration::from_secs_f64(
            samples as f64 / SAMPLE_RATE * self.audio_factor,
        ))
    }

    /// Deadline for a batch run on `samples` of 16 kHz audio.
    fn run(&self, samples: usize) -> Duration {
        self.run_floor.max(self.audio(samples))
    }
}

fn ms_to_samples(ms: i64) -> usize {
    (ms.max(0) as usize) * (SAMPLE_RATE as usize / 1000)
}

/// What to load. The supervisor keeps it so a dead worker can be replaced
/// transparently.
#[derive(Debug, Clone)]
pub struct LoadSpec {
    pub path: PathBuf,
    pub backend: Backend,
    pub device: DeviceSelector,
}

impl LoadSpec {
    /// An explicitly chosen device (`--device-index`) never falls back to
    /// CPU: its failures are reported, not hidden.
    fn pinned(&self) -> bool {
        matches!(self.device, DeviceSelector::Index(_))
    }

    fn cpu_only(&self) -> bool {
        self.backend == Backend::Cpu
    }

    fn cpu(&self) -> Self {
        Self {
            path: self.path.clone(),
            backend: Backend::Cpu,
            device: DeviceSelector::Auto,
        }
    }
}

#[derive(Debug)]
pub enum EngineError {
    /// [`EngineSupervisor::cancel`] stopped the work.
    Cancelled,
    /// No model, a transcribe.cpp error, or a worker failure that could not
    /// be recovered.
    Failed(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::Cancelled => f.write_str("transcription was cancelled"),
            EngineError::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for EngineError {}

/// See [`EngineSupervisor::cancel_mark`].
#[derive(Debug, Clone, Copy)]
pub struct CancelMark(u64);

/// The result of one stream feed, handed to the stream's callback.
pub struct StreamProgress {
    pub update: StreamUpdate,
    /// Present only when the committed or tentative text changed.
    pub text: Option<StreamText>,
    /// Time from sending the frame to the worker until its answer.
    pub elapsed: Duration,
}

pub struct Finalized {
    pub update: StreamUpdate,
    pub text: StreamText,
    /// The model's detected language, when asked for.
    pub language: Option<String>,
    pub elapsed: Duration,
}

type Reply<T> = mpsc::Sender<T>;
type OnProgress = Box<dyn FnMut(StreamProgress) + Send>;

enum Command {
    Load(LoadSpec, Reply<Result<LoadedInfo, EngineError>>),
    Unload(Reply<()>),
    Transcribe {
        pcm: Vec<f32>,
        run: RunOptions,
        epoch: u64,
        reply: Reply<Result<Transcript, EngineError>>,
    },
    StreamBegin {
        active: ActiveStream,
        run: RunOptions,
        stream: StreamOptions,
        reply: Reply<Result<(), EngineError>>,
    },
    Feed {
        id: u64,
        pcm: Vec<f32>,
    },
    Finalize {
        id: u64,
        want_language: bool,
        epoch: u64,
        reply: Reply<Result<Option<Finalized>, EngineError>>,
    },
    StreamReset {
        id: u64,
    },
}

/// State readable without going through the queue.
#[derive(Default)]
struct Shared {
    /// Whether this host may use a GPU at all. When not, every worker is
    /// CPU-only, device probes included.
    gpu_allowed: bool,
    /// A worker with GPU backends crashed or hung (in backend init, device
    /// listing, model load or inference). Models load in CPU-only workers,
    /// and devices are not listed again, until [`EngineSupervisor::retry_gpu`].
    gpu_unavailable: AtomicBool,
    /// The loaded model (logically: it stays loaded while its worker is
    /// replaced after a crash or cancel).
    loaded: Mutex<Option<LoadedInfo>>,
    /// The compute devices as last listed by a worker; `None` until one has.
    devices: Mutex<Option<Vec<DeviceInfo>>>,
    /// Held for the length of a device probe, so concurrent callers wait for
    /// the one probe instead of starting their own.
    probing: Mutex<()>,
    /// Bumped by every [`EngineSupervisor::cancel`]. Work queued before the
    /// bump counts as cancelled.
    cancel_epoch: AtomicU64,
    /// The call the owner is waiting on, if any. A cancel takes it and kills
    /// its worker.
    in_flight: Mutex<Option<InFlight>>,
    /// Bumped by every [`EngineSupervisor::unload`] as it is called, so the
    /// model reads as unloaded at once, even while the unload waits its turn.
    unloads_requested: AtomicU64,
    next_id: AtomicU64,
}

impl Shared {
    /// Start a model-less worker just to list devices. If a local worker may
    /// use the GPU and crashes or hangs doing so, the GPU is marked
    /// unavailable. Remote workers never mark the local GPU unavailable.
    fn probe_devices(&self) {
        let cpu_only = !self.gpu_allowed;
        match self.hello(cpu_only, true) {
            Ok(worker) => drop(worker),
            Err(err) => self.record_probe_failure(&err, cpu_only),
        }
    }

    fn record_probe_failure(&self, err: &StartFailure, cpu_only: bool) {
        error!(
            "Could not start a transcription worker to list compute devices: {}",
            err.failure
        );
        if err.failure.worker_lost() && !cpu_only && !err.remote {
            self.mark_gpu_unavailable(format!(
                "a worker with GPU backends {} while listing compute devices",
                err.failure
            ));
        }
    }

    /// Start a worker and say hello, publishing its device list if it lists
    /// one.
    fn hello(&self, cpu_only: bool, list_devices: bool) -> Result<Worker, StartFailure> {
        let mut worker = Worker::spawn(cpu_only)?;
        let remote = worker.remote;
        match worker
            .call(&Request::Hello { list_devices }, None, HELLO_TIMEOUT)
            .map_err(|failure| StartFailure { failure, remote })?
        {
            Response::Hello { devices } => {
                if let Some(devices) = devices {
                    self.set_devices(devices);
                }
                Ok(worker)
            }
            other => Err(StartFailure {
                failure: unexpected(&other),
                remote,
            }),
        }
    }

    fn set_devices(&self, new: Vec<DeviceInfo>) {
        let mut current = lock(&self.devices);
        if let Some(old) = &*current {
            let identity = |d: &DeviceInfo| (d.key.clone(), d.index);
            if !old.iter().map(identity).eq(new.iter().map(identity)) {
                info!(
                    "transcribe-cpp compute devices changed: [{}]",
                    new.iter()
                        .map(|d| format!("{} ({})", d.name, d.kind))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
        *current = Some(new);
    }

    fn gpu_unavailable(&self) -> bool {
        self.gpu_unavailable.load(Ordering::Acquire)
    }

    /// `reason` is logged when this changes the state.
    fn mark_gpu_unavailable(&self, reason: impl fmt::Display) {
        if !self.gpu_unavailable.swap(true, Ordering::AcqRel) {
            warn!("Transcription GPU marked unavailable: {}", reason);
        }
    }

    fn epoch(&self) -> u64 {
        self.cancel_epoch.load(Ordering::SeqCst)
    }

    fn cancelled_since(&self, epoch: u64) -> bool {
        self.epoch() != epoch
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }
}

struct InFlight {
    what: &'static str,
    control: Arc<Control>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Owns the one transcribe.cpp worker slot. Cheap to clone.
#[derive(Clone)]
pub struct EngineSupervisor {
    commands: mpsc::Sender<Command>,
    shared: Arc<Shared>,
}

impl EngineSupervisor {
    /// Start the owner thread. No worker runs until something needs one.
    /// Without `gpu_allowed`, every worker is CPU-only, so no GPU driver is
    /// ever loaded.
    pub fn new(gpu_allowed: bool) -> Self {
        #[cfg(all(unix, not(test)))]
        record_launched_exe();
        let (commands, queue) = mpsc::channel();
        let shared = Arc::new(Shared {
            gpu_allowed,
            ..Shared::default()
        });
        let owner = Owner {
            shared: Arc::clone(&shared),
            worker: None,
            spec: None,
            stream: None,
            unloads_done: 0,
            gpu_backend_error: false,
        };
        thread::Builder::new()
            .name("transcribe-engine".into())
            .spawn(move || owner.run(queue))
            .expect("failed to start the transcription engine thread");
        Self { commands, shared }
    }

    fn ask<T>(&self, command: impl FnOnce(Reply<T>) -> Command) -> Option<T> {
        let (reply, answer) = mpsc::channel();
        self.commands.send(command(reply)).ok()?;
        answer.recv().ok()
    }

    /// Load a model, replacing the current one. The old worker has fully
    /// exited before the new one starts, so two models are never held at
    /// once.
    pub fn load(&self, spec: LoadSpec) -> Result<LoadedInfo, EngineError> {
        self.ask(|reply| Command::Load(spec, reply))
            .unwrap_or_else(|| Err(engine_stopped()))
    }

    /// Unload the model, without waiting. It reads as unloaded at once and
    /// the unload is queued ahead of anything requested later, so a new
    /// dictation queues a fresh load behind it and is never affected by it.
    /// [`Unloading::wait`] returns once the worker has exited.
    pub fn unload(&self) -> Unloading {
        let (reply, exited) = mpsc::channel();
        {
            let mut loaded = lock(&self.shared.loaded);
            self.shared.unloads_requested.fetch_add(1, Ordering::SeqCst);
            *loaded = None;
            if self.commands.send(Command::Unload(reply)).is_err() {
                return Unloading(None);
            }
        }
        Unloading(Some(exited))
    }

    /// An explicit transcribe.cpp accelerator or GPU device change: forget
    /// the GPU failure, if any, so the next load may use (and list) the GPU
    /// again. A new failure sets the flag again.
    pub fn retry_gpu(&self, reason: &str) {
        if self.shared.gpu_unavailable.swap(false, Ordering::AcqRel) {
            info!("Transcription GPU no longer marked unavailable: {}", reason);
        }
    }

    /// The loaded model. A snapshot; never waits on the queue.
    pub fn loaded(&self) -> Option<LoadedInfo> {
        lock(&self.shared.loaded).clone()
    }

    /// Transcribe 16 kHz mono PCM with the loaded model. A worker crash or
    /// hang is retried once in a fresh worker (on CPU if it was on the GPU).
    pub fn transcribe(&self, pcm: Vec<f32>, run: RunOptions) -> Result<Transcript, EngineError> {
        self.transcribe_since(self.cancel_mark(), pcm, run)
    }

    /// A point to cancel from: every run given it is cancelled by any
    /// [`cancel`](Self::cancel) after it was taken, so the runs that make up
    /// one transcription (its chunks) stop together, even between runs.
    pub fn cancel_mark(&self) -> CancelMark {
        CancelMark(self.shared.epoch())
    }

    /// [`transcribe`](Self::transcribe), cancelled by any cancel since `mark`.
    pub fn transcribe_since(
        &self,
        mark: CancelMark,
        pcm: Vec<f32>,
        run: RunOptions,
    ) -> Result<Transcript, EngineError> {
        let epoch = mark.0;
        self.ask(|reply| Command::Transcribe {
            pcm,
            run,
            epoch,
            reply,
        })
        .unwrap_or_else(|| Err(engine_stopped()))
    }

    /// Begin a live stream on the loaded model. `on_progress` runs on the
    /// owner thread after every feed, so it must not block or call back into
    /// the supervisor.
    pub fn start_stream(
        &self,
        run: RunOptions,
        stream: StreamOptions,
        on_progress: impl FnMut(StreamProgress) + Send + 'static,
    ) -> Result<StreamHandle, EngineError> {
        let id = self.shared.next_id();
        // The stream is one piece of cancellable work: a cancel from here on
        // stops its feeds and its finalize.
        let epoch = self.shared.epoch();
        let closed = Arc::new(AtomicBool::new(false));
        self.ask(|reply| Command::StreamBegin {
            active: ActiveStream {
                id,
                epoch,
                closed: Arc::clone(&closed),
                on_progress: Box::new(on_progress),
                pending_ms: 0,
                remote: false,
                failure: None,
            },
            run,
            stream,
            reply,
        })
        .unwrap_or_else(|| Err(engine_stopped()))?;
        Ok(StreamHandle {
            id,
            epoch,
            closed,
            commands: self.commands.clone(),
            finished: false,
        })
    }

    /// Stop the transcription or stream in progress, and any queued behind
    /// it. Bypasses the queue. The worker doing the work is killed, so the
    /// next use starts a fresh one and reloads the model. Model loads are
    /// never cancelled.
    pub fn cancel(&self) {
        self.shared.cancel_epoch.fetch_add(1, Ordering::SeqCst);
        // Taking the call tells the owner its worker was killed.
        if let Some(call) = lock(&self.shared.in_flight).take() {
            info!(
                "Cancelling the {} by stopping its worker (pid {})",
                call.what, call.control.pid
            );
            call.control.kill();
        }
    }

    /// The compute devices, as listed by the latest worker. If no worker has
    /// listed them yet, starts a short-lived worker on this thread to list
    /// them. It runs beside any model worker, which it leaves alone. Not
    /// while the GPU is marked unavailable: that probe would crash or hang
    /// the same way.
    pub fn devices(&self) -> Option<Vec<DeviceInfo>> {
        let _probing = lock(&self.shared.probing);
        if lock(&self.shared.devices).is_none() && !self.shared.gpu_unavailable() {
            self.shared.probe_devices();
        }
        lock(&self.shared.devices).clone()
    }
}

/// An unload in progress; see [`EngineSupervisor::unload`].
pub struct Unloading(Option<mpsc::Receiver<()>>);

impl Unloading {
    /// Wait until the worker has exited (e.g. before deleting the model file).
    pub fn wait(self) {
        if let Some(exited) = self.0 {
            let _ = exited.recv();
        }
    }
}

/// A live stream in the worker. Feeds are queued without waiting, in order
/// with finalize. Dropping the handle without finalizing resets the stream.
pub struct StreamHandle {
    id: u64,
    /// Cancel epoch when the stream started.
    epoch: u64,
    /// Set when the handle is dropped; shared with the owner.
    closed: Arc<AtomicBool>,
    commands: mpsc::Sender<Command>,
    finished: bool,
}

impl StreamHandle {
    pub fn feed(&self, pcm: Vec<f32>) {
        let _ = self.commands.send(Command::Feed { id: self.id, pcm });
    }

    /// Flush the stream and return its final text. `Ok(None)` if the stream
    /// was lost or failed; fall back to batch transcription then.
    /// `Err(Cancelled)` if [`EngineSupervisor::cancel`] stopped it.
    pub fn finalize(mut self, want_language: bool) -> Result<Option<Finalized>, EngineError> {
        self.finished = true;
        let (reply, answer) = mpsc::channel();
        let command = Command::Finalize {
            id: self.id,
            want_language,
            epoch: self.epoch,
            reply,
        };
        if self.commands.send(command).is_err() {
            return Ok(None);
        }
        answer.recv().unwrap_or(Ok(None))
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        if !self.finished {
            // Queued feeds for this stream are skipped from here on.
            self.closed.store(true, Ordering::Release);
            let _ = self.commands.send(Command::StreamReset { id: self.id });
        }
    }
}

fn engine_stopped() -> EngineError {
    EngineError::Failed("the transcription engine has stopped".to_string())
}

fn stream_failure(remote: bool, message: String) -> Result<Option<Finalized>, EngineError> {
    if remote {
        // A new transport still talks to the same possibly stuck server.
        // Keep the preview and recording for explicit recovery, not another run.
        Err(EngineError::Failed(message))
    } else {
        Ok(None)
    }
}

fn not_loaded() -> EngineError {
    EngineError::Failed("no transcription model is loaded".to_string())
}

/// How a call to the worker failed.
#[derive(Debug)]
enum Failure {
    /// The worker process could not be started.
    Spawn(io::Error),
    /// transcribe.cpp returned an error; the worker is fine.
    Remote(String),
    /// The worker exited or crashed. Carries exit status and its last
    /// native output.
    Crashed(String),
    /// The worker did not answer within the deadline and was killed.
    Hung(Duration),
    /// transcribe.cpp returned a backend error (e.g. a lost GPU device). The
    /// worker answered, but its backend may fail every later run.
    Backend(String),
    Cancelled,
}

impl Failure {
    /// Whether the worker is gone, or can't be trusted with another run.
    fn worker_lost(&self) -> bool {
        matches!(
            self,
            Failure::Crashed(_) | Failure::Hung(_) | Failure::Backend(_)
        )
    }

    fn cold_load_timeout(&self) -> bool {
        matches!(
            self,
            Failure::Backend(message)
                if message
                    .to_ascii_lowercase()
                    .contains("models did not load in time")
        )
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Spawn(e) => write!(f, "failed to start transcription worker: {e}"),
            Failure::Remote(message) => f.write_str(message),
            Failure::Crashed(detail) => write!(f, "transcription worker crashed ({detail})"),
            Failure::Hung(t) => write!(f, "transcription worker did not respond within {t:?}"),
            Failure::Backend(message) => write!(f, "transcription backend failed ({message})"),
            Failure::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl From<Failure> for EngineError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Cancelled => EngineError::Cancelled,
            other => EngineError::Failed(other.to_string()),
        }
    }
}

#[derive(Debug)]
struct StartFailure {
    failure: Failure,
    remote: bool,
}

fn start_with_remote_retry<T>(
    delays: &[Duration],
    mut should_stop: impl FnMut() -> bool,
    mut attempt: impl FnMut() -> Result<T, StartFailure>,
) -> Result<T, StartFailure> {
    let mut retries = delays.iter().copied();
    loop {
        match attempt() {
            Ok(ok) => return Ok(ok),
            Err(err) if err.remote && matches!(err.failure, Failure::Crashed(_)) => {
                let Some(delay) = retries.next() else {
                    return Err(err);
                };
                if should_stop() {
                    return Err(StartFailure {
                        failure: Failure::Cancelled,
                        remote: true,
                    });
                }
                warn!(
                    "Remote transcription server not reachable ({}); retrying in {:?}",
                    err.failure, delay
                );
                let deadline = Instant::now() + delay;
                while Instant::now() < deadline {
                    if should_stop() {
                        return Err(StartFailure {
                            failure: Failure::Cancelled,
                            remote: true,
                        });
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    thread::sleep(remaining.min(Duration::from_millis(100)));
                }
                if should_stop() {
                    return Err(StartFailure {
                        failure: Failure::Cancelled,
                        remote: true,
                    });
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn unexpected(response: &Response) -> Failure {
    Failure::Remote(format!(
        "unexpected transcription worker response: {response:?}"
    ))
}

// --- Owner thread ---------------------------------------------------------

struct ActiveStream {
    id: u64,
    /// Cancel epoch when the stream started; a later cancel stops it.
    epoch: u64,
    /// Set when the caller drops its handle.
    closed: Arc<AtomicBool>,
    on_progress: OnProgress,
    /// Audio received but not yet committed, which finalize must still
    /// decode; sizes the feed and finalize deadlines.
    pending_ms: i64,
    remote: bool,
    failure: Option<String>,
}

struct Owner {
    shared: Arc<Shared>,
    /// The single worker slot.
    worker: Option<Worker>,
    /// The model the app asked for. Outlives its worker: after a crash,
    /// hang or cancel the next use starts a fresh worker for it.
    spec: Option<LoadSpec>,
    stream: Option<ActiveStream>,
    /// Unload commands processed, against [`Shared::unloads_requested`].
    unloads_done: u64,
    /// A backend error on the GPU since its last successful run. The first
    /// one only restarts the worker on the GPU: a lost device is often a
    /// one-off driver reset that a fresh process doesn't see. A second one
    /// marks the GPU unavailable, like a crash.
    gpu_backend_error: bool,
}

impl Owner {
    fn run(mut self, queue: mpsc::Receiver<Command>) {
        while let Ok(command) = queue.recv() {
            match command {
                Command::Load(spec, reply) => {
                    let _ = reply.send(self.load(spec));
                }
                Command::Unload(reply) => {
                    self.unload();
                    self.unloads_done += 1;
                    let _ = reply.send(());
                }
                Command::Transcribe {
                    pcm,
                    run,
                    epoch,
                    reply,
                } => {
                    let _ = reply.send(self.transcribe(&pcm, &run, epoch));
                }
                Command::StreamBegin {
                    active,
                    run,
                    stream,
                    reply,
                } => {
                    let _ = reply.send(self.stream_begin(active, &run, &stream));
                }
                Command::Feed { id, pcm } => self.feed(id, &pcm),
                Command::Finalize {
                    id,
                    want_language,
                    epoch,
                    reply,
                } => {
                    let _ = reply.send(self.finalize(id, want_language, epoch));
                }
                Command::StreamReset { id } => {
                    if self.stream.as_ref().is_some_and(|s| s.id == id) {
                        self.end_stream();
                    }
                }
            }
        }
        // Every handle is gone.
        self.unload();
    }

    fn load(&mut self, spec: LoadSpec) -> Result<LoadedInfo, EngineError> {
        self.unload();
        self.spec = Some(spec);
        let result = self.start();
        if result.is_err() {
            self.spec = None;
        }
        result
    }

    fn unload(&mut self) {
        // The worker's exit ends any stream; no need to reset it first.
        self.stream = None;
        if let Some(worker) = self.worker.take() {
            let started = Instant::now();
            let pid = worker.control.pid;
            drop(worker);
            debug!(
                "Transcription worker (pid {}) stopped in {}ms",
                pid,
                started.elapsed().as_millis()
            );
        }
        self.spec = None;
        *lock(&self.shared.loaded) = None;
    }

    /// The spec a fresh worker should load: CPU while the GPU is marked
    /// unavailable, unless the device was chosen explicitly.
    fn effective_spec(&self, spec: &LoadSpec) -> LoadSpec {
        if spec.pinned() || spec.cpu_only() || !self.shared.gpu_unavailable() {
            return spec.clone();
        }
        info!("Loading the transcription model on CPU: the GPU failed earlier");
        spec.cpu()
    }

    /// Whether a worker for `spec` registers only the CPU backends.
    fn cpu_only_worker(&self, spec: &LoadSpec) -> bool {
        spec.cpu_only() || !self.shared.gpu_allowed
    }

    /// Start a worker for `spec` and load it there. A worker that may use the
    /// GPU lists the devices in its hello, which keeps the list current (a
    /// GPU that comes back is just noticed). A CPU-only worker would only
    /// see the CPU, so it doesn't list.
    fn start_worker(&self, spec: &LoadSpec) -> Result<(Worker, LoadedInfo), StartFailure> {
        let cpu_only = self.cpu_only_worker(spec);
        let mut worker = self.shared.hello(cpu_only, !cpu_only)?;
        let remote = worker.remote;
        let info = worker
            .load(spec)
            .map_err(|failure| StartFailure { failure, remote })?;
        Ok((worker, info))
    }

    /// Start a worker and load the current spec in it. If a local worker with
    /// GPU backends is lost on the way (backend init, device listing or the
    /// load), mark the GPU unavailable and retry once in a CPU-only worker.
    /// Remote workers retry transient connect failures with bounded backoff and
    /// never mark the local GPU unavailable.
    fn start(&mut self) -> Result<LoadedInfo, EngineError> {
        let spec = self.spec.clone().ok_or_else(not_loaded)?;
        let started = Instant::now();
        let wanted = self.effective_spec(&spec);
        let epoch = self.shared.epoch();
        let (worker, info) = match start_with_remote_retry(
            &REMOTE_RECONNECT_BACKOFF,
            || {
                self.shared.cancelled_since(epoch)
                    || self.shared.unloads_requested.load(Ordering::SeqCst) != self.unloads_done
            },
            || self.start_worker(&wanted),
        ) {
            Ok(started) => started,
            Err(err)
                if err.failure.worker_lost()
                    && !err.remote
                    && !self.cpu_only_worker(&wanted)
                    && !wanted.pinned() =>
            {
                self.shared.mark_gpu_unavailable(format!(
                    "a worker for '{}' with GPU backends {}",
                    wanted.path.display(),
                    err.failure
                ));
                warn!("Retrying in a CPU-only worker");
                self.start_worker(&wanted.cpu())
                    .map_err(|e| EngineError::from(e.failure))?
            }
            Err(err) => return Err(err.failure.into()),
        };
        debug!(
            "Worker (pid {}) spawned and loaded the model in {}ms",
            worker.control.pid,
            started.elapsed().as_millis()
        );
        self.publish_loaded(&info);
        self.worker = Some(worker);
        Ok(info)
    }

    /// Report the model loaded, unless an unload was requested since and is
    /// still waiting in the queue.
    fn publish_loaded(&self, info: &LoadedInfo) {
        let mut loaded = lock(&self.shared.loaded);
        if self.shared.unloads_requested.load(Ordering::SeqCst) == self.unloads_done {
            *loaded = Some(info.clone());
        }
    }

    /// Make sure the slot holds a worker with the model loaded, starting a
    /// fresh one if the last one died or was cancelled.
    fn ensure_worker(&mut self) -> Result<(), EngineError> {
        if self.worker.is_some() {
            return Ok(());
        }
        if self.spec.is_none() {
            return Err(not_loaded());
        }
        info!("Starting a fresh transcription worker for the loaded model");
        if let Err(e) = self.start() {
            // The model can't be brought back; report it unloaded so the
            // next use loads it from scratch (and reports why it can't).
            self.spec = None;
            *lock(&self.shared.loaded) = None;
            return Err(e);
        }
        Ok(())
    }

    /// Drop a worker that crashed, hung or hit a backend error (its handle
    /// already logged the details and native output). If it was a local worker
    /// on a GPU, mark the GPU unavailable so the next worker uses CPU, except
    /// after a first backend error (see [`Owner::gpu_backend_error`]). Returns
    /// whether it was a local worker on a GPU.
    fn worker_lost(&mut self, during: &str, failure: &Failure) -> bool {
        // Dropping the handle reaps the process.
        let (was_remote, info) = self
            .worker
            .take()
            .map(|worker| (worker.remote, worker.info.clone()))
            .unwrap_or((false, None));
        let pinned = self.spec.as_ref().is_some_and(LoadSpec::pinned);
        match info {
            Some(info) if info.on_gpu && !was_remote => {
                if matches!(failure, Failure::Backend(_)) && !self.gpu_backend_error {
                    self.gpu_backend_error = true;
                    warn!(
                        "{failure} during {during} on GPU '{}' ({}); restarting the worker",
                        info.device, info.backend
                    );
                } else if !pinned {
                    self.shared.mark_gpu_unavailable(format!(
                        "{failure} during {during} on GPU '{}' ({})",
                        info.device, info.backend
                    ));
                }
                true
            }
            _ => false,
        }
    }

    /// Deadlines for the device the current worker's model runs on.
    fn deadlines(&self) -> Deadlines {
        if self.worker.as_ref().is_some_and(|worker| worker.remote) {
            REMOTE_DEADLINES
        } else {
            Deadlines::for_device(self.worker_on_gpu())
        }
    }

    fn cold_load_wait(&self) -> Duration {
        let Some(seconds) = self
            .worker
            .as_ref()
            .filter(|worker| worker.remote)
            .and_then(|worker| worker.info.as_ref())
            .and_then(|info| info.cold_load_wait_s)
        else {
            return Duration::ZERO;
        };
        if !seconds.is_finite() || seconds < 0.0 {
            warn!("Remote server reported an invalid cold-load budget: {seconds}");
            return Duration::ZERO;
        }
        if seconds == 0.0 {
            return Duration::ZERO;
        }
        let max_seconds = MAX_REMOTE_COLD_LOAD_WAIT.as_secs_f64();
        if seconds > max_seconds {
            warn!("Remote server cold-load budget {seconds}s exceeds {max_seconds}s; clamping it");
        }
        Duration::from_secs_f64(seconds.min(max_seconds)) + REMOTE_COLD_LOAD_HEADROOM
    }

    fn run_deadline(&self, samples: usize) -> Duration {
        self.deadlines()
            .run(samples)
            .saturating_add(self.cold_load_wait())
    }

    fn finalize_deadline(&self, samples: usize) -> Duration {
        self.deadlines()
            .audio(samples)
            .saturating_add(self.cold_load_wait())
    }

    fn worker_on_gpu(&self) -> bool {
        self.worker
            .as_ref()
            .and_then(|worker| worker.info.as_ref())
            .is_some_and(|info| info.on_gpu)
    }

    /// A call that [`EngineSupervisor::cancel`] can stop. Returns
    /// `Cancelled` if a cancel came after `epoch`, whatever the worker said.
    fn call_work(
        &mut self,
        request: &Request,
        pcm: Option<&[f32]>,
        deadline: Duration,
        epoch: u64,
    ) -> Result<Response, Failure> {
        let worker = self.worker.as_mut().expect("caller ensured a worker");
        let frame = encode_request(request, pcm)?;
        let sent = {
            // Check, send and publish under the lock cancel() takes after
            // bumping the epoch: either this sees the cancel and sends
            // nothing, or the cancel sees the call and kills its worker.
            let mut in_flight = lock(&self.shared.in_flight);
            if self.shared.cancelled_since(epoch) {
                return Err(Failure::Cancelled);
            }
            let sent = worker.control.send(frame);
            *in_flight = Some(InFlight {
                what: request_name(request),
                control: Arc::clone(&worker.control),
            });
            sent
        };
        let result = if sent {
            worker.wait(request, deadline)
        } else {
            Err(worker.died())
        };
        // Gone if cancel() took the call, which means it killed the worker
        // (possibly just after it answered).
        let killed = lock(&self.shared.in_flight).take().is_none();
        if killed || self.shared.cancelled_since(epoch) {
            if killed || result.as_ref().is_err_and(Failure::worker_lost) {
                // The next use starts a fresh worker.
                self.worker = None;
            }
            return Err(Failure::Cancelled);
        }
        result
    }

    /// A run succeeded; a later backend error on the GPU is a new one.
    fn run_succeeded(&mut self) {
        if self.worker_on_gpu() {
            self.gpu_backend_error = false;
        }
    }

    /// Retry once after a crash, hang or backend error, on CPU if it happened
    /// on the GPU. A first backend error on the GPU retries on a fresh GPU
    /// worker first, without using up that retry. Not after a hang or backend
    /// error on CPU, and never for an explicitly chosen device.
    fn transcribe(
        &mut self,
        pcm: &[f32],
        run: &RunOptions,
        epoch: u64,
    ) -> Result<Transcript, EngineError> {
        // A stream left open would make the worker refuse the run.
        self.end_stream();
        let request = Request::Run {
            options: run.clone(),
        };
        let mut retried = false;
        let mut cold_load_retried = false;
        loop {
            if self.shared.cancelled_since(epoch) {
                return Err(EngineError::Cancelled);
            }
            // A respawn here runs under the load deadline; the run's own
            // deadline starts only once the model is loaded.
            self.ensure_worker()?;
            let deadline = self.run_deadline(pcm.len());
            match self.call_work(&request, Some(pcm), deadline, epoch) {
                Ok(Response::Transcript(transcript)) => {
                    self.run_succeeded();
                    return Ok(transcript);
                }
                Ok(other) => return Err(unexpected(&other).into()),
                Err(failure) if failure.worker_lost() => {
                    let retry_cold_load = failure.cold_load_timeout()
                        && self.worker.as_ref().is_some_and(|worker| worker.remote);
                    let was_cold_load_retry = cold_load_retried;
                    let on_gpu = self.worker_lost("transcription", &failure);
                    if retry_cold_load {
                        if was_cold_load_retry {
                            return Err(failure.into());
                        }
                        cold_load_retried = true;
                        warn!("Remote model is still waking; retrying the full recording once");
                        continue;
                    }
                    let pinned = self.spec.as_ref().is_some_and(LoadSpec::pinned);
                    let failed_on_cpu =
                        !on_gpu && matches!(failure, Failure::Hung(_) | Failure::Backend(_));
                    // Still allowed after a first backend error on the GPU.
                    let fresh_gpu = on_gpu && !self.shared.gpu_unavailable();
                    if pinned || failed_on_cpu || (retried && !fresh_gpu) {
                        return Err(failure.into());
                    }
                    if fresh_gpu {
                        warn!("Retrying the transcription in a fresh GPU worker");
                    } else {
                        warn!("Retrying the transcription in a fresh worker");
                        retried = true;
                    }
                }
                Err(failure) => return Err(failure.into()),
            }
        }
    }

    fn stream_begin(
        &mut self,
        mut active: ActiveStream,
        run: &RunOptions,
        stream: &StreamOptions,
    ) -> Result<(), EngineError> {
        self.end_stream();
        if self.shared.cancelled_since(active.epoch) {
            return Err(EngineError::Cancelled);
        }
        let request = Request::StreamBegin {
            run: run.clone(),
            stream: stream.clone(),
        };
        // An idle remote worker only learns that its server restarted on the
        // next call; retry once in a fresh worker so this dictation still streams.
        let mut retried = false;
        loop {
            self.ensure_worker()?;
            let worker = self.worker.as_mut().expect("worker was just ensured");
            match worker.call(&request, None, CALL_FLOOR) {
                Ok(Response::Ok) => {
                    active.remote = worker.remote;
                    self.stream = Some(active);
                    return Ok(());
                }
                Ok(other) => return Err(unexpected(&other).into()),
                Err(failure) => {
                    if !failure.worker_lost() {
                        return Err(failure.into());
                    }
                    self.worker_lost("stream start", &failure);
                    if retried || self.shared.cancelled_since(active.epoch) {
                        return Err(failure.into());
                    }
                    warn!("Retrying the stream start in a fresh worker");
                    retried = true;
                }
            }
        }
    }

    /// Feeds never respawn the worker (the stream state would be lost); a
    /// lost stream just drops the rest of its frames and finalizes to
    /// `None`, and the caller falls back to batch. Feeds are cancellable like
    /// any other dictation work.
    fn feed(&mut self, id: u64, pcm: &[f32]) {
        let Some(stream) = self.stream.as_ref().filter(|s| s.id == id) else {
            return;
        };
        // Skipped once the caller dropped its handle or cancelled.
        if stream.closed.load(Ordering::Acquire)
            || self.shared.cancelled_since(stream.epoch)
            || self.worker.is_none()
        {
            return;
        }
        let epoch = stream.epoch;
        let deadline = self
            .deadlines()
            .audio(pcm.len() + ms_to_samples(stream.pending_ms));
        let started = Instant::now();
        match self.call_work(&Request::Feed, Some(pcm), deadline, epoch) {
            Ok(Response::Fed { update, text }) => {
                let Some(stream) = self.stream.as_mut() else {
                    return;
                };
                stream.pending_ms = pending_ms(&update);
                let progress = StreamProgress {
                    update,
                    text,
                    elapsed: started.elapsed(),
                };
                if catch_unwind(AssertUnwindSafe(|| (stream.on_progress)(progress))).is_err() {
                    error!("Live transcription callback panicked");
                }
            }
            Ok(other) => {
                let message = unexpected(&other).to_string();
                warn!("Stream feed failed: {}", message);
                if let Some(stream) = self.stream.as_mut().filter(|s| s.remote) {
                    stream.failure = Some(message);
                    stream.closed.store(true, Ordering::Release);
                }
            }
            Err(Failure::Remote(message)) => {
                warn!("Stream feed failed: {}", message);
                if let Some(stream) = self.stream.as_mut().filter(|s| s.remote) {
                    stream.failure = Some(message);
                    stream.closed.store(true, Ordering::Release);
                }
            }
            // Later feeds are skipped, and finalize reports the cancel.
            Err(Failure::Cancelled) => {}
            Err(failure) => {
                if let Some(stream) = self.stream.as_mut().filter(|s| s.remote) {
                    stream.failure = Some(failure.to_string());
                } else {
                    self.stream = None;
                }
                self.worker_lost("stream feed", &failure);
            }
        }
    }

    fn finalize(
        &mut self,
        id: u64,
        want_language: bool,
        epoch: u64,
    ) -> Result<Option<Finalized>, EngineError> {
        // Checked first: a stream lost to a cancel must report the cancel,
        // not "no result", which would start a batch run.
        if self.shared.cancelled_since(epoch) {
            if self.stream.as_ref().is_some_and(|s| s.id == id) {
                self.end_stream();
            }
            return Err(EngineError::Cancelled);
        }
        let Some(stream) = self.stream.take_if(|s| s.id == id) else {
            // Lost earlier (or replaced): fall back to batch.
            return Ok(None);
        };
        if let Some(message) = stream.failure {
            self.worker = None;
            return Err(EngineError::Failed(message));
        }
        if self.worker.is_none() {
            return stream_failure(stream.remote, "transcription worker disconnected".into());
        }
        let deadline = self.finalize_deadline(ms_to_samples(stream.pending_ms));
        let started = Instant::now();
        match self.call_work(&Request::Finalize { want_language }, None, deadline, epoch) {
            Ok(Response::Finalized {
                update,
                text,
                language,
            }) => {
                self.run_succeeded();
                Ok(Some(Finalized {
                    update,
                    text,
                    language,
                    elapsed: started.elapsed(),
                }))
            }
            Ok(other) => {
                error!("Stream finalize failed: {}", unexpected(&other));
                if stream.remote {
                    self.worker = None;
                }
                stream_failure(stream.remote, unexpected(&other).to_string())
            }
            Err(Failure::Cancelled) => {
                // The finalize may never have reached the worker.
                self.reset_worker_stream();
                Err(EngineError::Cancelled)
            }
            Err(Failure::Remote(message)) => {
                error!("Stream finalize failed: {}", message);
                if stream.remote {
                    self.worker = None;
                }
                stream_failure(stream.remote, message)
            }
            Err(failure) if stream.remote && failure.cold_load_timeout() => {
                self.worker_lost("stream finalize while warming", &failure);
                warn!(
                    "Remote model was still waking at stream finalize; retrying the saved recording in batch once"
                );
                Ok(None)
            }
            Err(failure) => {
                self.worker_lost("stream finalize", &failure);
                stream_failure(stream.remote, failure.to_string())
            }
        }
    }

    fn end_stream(&mut self) {
        if self.stream.take().is_some() {
            self.reset_worker_stream();
        }
    }

    fn reset_worker_stream(&mut self) {
        let Some(worker) = self.worker.as_mut() else {
            return;
        };
        match worker.call(&Request::StreamReset, None, CALL_FLOOR) {
            Ok(_) => {}
            // Expected when the stream already ended in the worker.
            Err(Failure::Remote(message)) => debug!("Stream reset: {}", message),
            Err(failure) => {
                self.worker_lost("stream reset", &failure);
            }
        }
    }
}

fn pending_ms(update: &StreamUpdate) -> i64 {
    update
        .buffered_ms
        .max(update.input_received_ms - update.audio_committed_ms)
        .max(0)
}

// --- Worker process handle ------------------------------------------------

/// The parts of a worker that other threads touch: its stdin queue and the
/// process (to kill it). Every write goes through the one writer thread, so
/// a cancel can never interleave with a large frame.
struct Control {
    pid: u32,
    child: Mutex<Child>,
    stdin: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
}

impl Control {
    fn send(&self, frame: Vec<u8>) -> bool {
        lock(&self.stdin)
            .as_ref()
            .is_some_and(|stdin| stdin.send(frame).is_ok())
    }

    /// Closing stdin tells the worker to exit (it ends on EOF).
    fn close_stdin(&self) {
        lock(&self.stdin).take();
    }

    fn kill(&self) {
        let _ = lock(&self.child).kill();
    }
}

/// One worker process, owned by the supervisor's thread. Strict
/// request/response. Dropping it closes the worker's stdin, gives it
/// [`SHUTDOWN_GRACE`] to exit, kills it otherwise, and reaps it: once
/// dropped, the worker is gone.
struct Worker {
    remote: bool,
    control: Arc<Control>,
    responses: mpsc::Receiver<Response>,
    stderr_done: mpsc::Receiver<()>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    /// Set once a model is loaded.
    info: Option<LoadedInfo>,
}

impl Worker {
    fn local_command(cpu_only: bool) -> io::Result<ProcessCommand> {
        // Under `cargo test` the current exe is the test harness; tests point
        // this at the built app instead.
        #[cfg(test)]
        let exe = PathBuf::from(
            std::env::var_os("HANDY_TRANSCRIBE_WORKER_EXE")
                .expect("set HANDY_TRANSCRIBE_WORKER_EXE"),
        );
        #[cfg(not(test))]
        let exe = worker_exe()?;
        let mut command = ProcessCommand::new(exe);
        #[cfg(target_os = "linux")]
        if let Some(arg0) = std::env::args_os().next() {
            // Keep `ps` showing Handy's own path rather than /proc/self/exe.
            use std::os::unix::process::CommandExt;
            command.arg0(arg0);
        }
        command.arg(WORKER_FLAG);
        if cpu_only {
            command.arg(CPU_ONLY_FLAG);
        }
        Ok(command)
    }

    /// Start a worker process. A `cpu_only` worker never registers a GPU
    /// backend.
    fn spawn(cpu_only: bool) -> Result<Self, StartFailure> {
        #[cfg(test)]
        if let Some(worker) = unit_tests::take_scripted_worker() {
            return Ok(worker);
        }
        // Fork: with remote recognition the worker is a command that carries the protocol to
        // the server (`remote.rs`). There is deliberately no local fallback while it is on.
        #[cfg(not(test))]
        let remote = crate::remote::worker_spec();
        #[cfg(test)]
        let remote: Option<crate::remote::Spec> = None;
        let is_remote = remote.is_some();
        let spawn_err = |e| StartFailure {
            failure: Failure::Spawn(e),
            remote: is_remote,
        };
        let mut command = match &remote {
            Some(r) => {
                info!(
                    "transcription worker: remote via {} {:?}",
                    r.program.display(),
                    r.args
                );
                let mut c = ProcessCommand::new(&r.program);
                c.args(&r.args);
                c.envs(r.env.iter().map(|(k, v)| (k, v)));
                c
            }
            None => Self::local_command(cpu_only).map_err(spawn_err)?,
        };
        command
            .env(LOG_LEVEL_ENV, log::max_level().as_str())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(spawn_err)?;
        let pid = child.id();
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");

        let (stdin_tx, frames) = mpsc::channel();
        let (response_tx, responses) = mpsc::channel();
        let (stderr_done_tx, stderr_done) = mpsc::channel();
        #[cfg(test)]
        LIVE_WORKERS.fetch_add(1, Ordering::SeqCst);
        // Built before the threads so a failure below still reaps the child.
        let worker = Worker {
            remote: is_remote,
            control: Arc::new(Control {
                pid,
                child: Mutex::new(child),
                stdin: Mutex::new(Some(stdin_tx)),
            }),
            responses,
            stderr_done,
            stderr_tail: Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES))),
            info: None,
        };

        thread::Builder::new()
            .name("transcribe-worker-in".into())
            .spawn(move || write_frames(stdin, frames))
            .map_err(spawn_err)?;
        thread::Builder::new()
            .name("transcribe-worker-out".into())
            .spawn(move || read_responses(stdout, response_tx))
            .map_err(spawn_err)?;
        // Always drain stderr: a full pipe would block the worker.
        let tail = Arc::clone(&worker.stderr_tail);
        thread::Builder::new()
            .name("transcribe-worker-err".into())
            .spawn(move || {
                // Split on raw bytes: native code may write non-UTF-8 (e.g. a
                // path in the Windows ANSI code page), and `lines()` would end
                // the loop there, losing every later line, abort message included.
                for line in BufReader::new(stderr).split(b'\n') {
                    let Ok(line) = line else { break };
                    let line = String::from_utf8_lossy(&line);
                    let line = line.strip_suffix('\r').unwrap_or(&line).to_string();
                    forward_worker_log(&line);
                    let mut tail = lock(&tail);
                    if tail.len() == STDERR_TAIL_LINES {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
                let _ = stderr_done_tx.send(());
            })
            .map_err(spawn_err)?;

        debug!(
            "Started {}transcription worker (pid {})",
            if cpu_only { "CPU-only " } else { "" },
            pid
        );
        Ok(worker)
    }

    fn load(&mut self, spec: &LoadSpec) -> Result<LoadedInfo, Failure> {
        let request = Request::Load {
            path: spec.path.clone(),
            backend: spec.backend,
            device: spec.device.clone(),
        };
        match self.call(&request, None, LOAD_TIMEOUT)? {
            Response::Loaded(info) => {
                self.info = Some(info.clone());
                Ok(info)
            }
            other => Err(unexpected(&other)),
        }
    }

    /// Send one request and wait up to `deadline` for its response. Hitting
    /// the deadline kills the worker; after any `Crashed`/`Hung` the handle
    /// is dead and should be dropped.
    fn call(
        &mut self,
        request: &Request,
        pcm: Option<&[f32]>,
        deadline: Duration,
    ) -> Result<Response, Failure> {
        if !self.control.send(encode_request(request, pcm)?) {
            return Err(self.died());
        }
        self.wait(request, deadline)
    }

    /// Wait for the response to `request`, already sent.
    fn wait(&mut self, request: &Request, deadline: Duration) -> Result<Response, Failure> {
        match self.responses.recv_timeout(deadline) {
            Ok(Response::Error(message)) => Err(Failure::Remote(message)),
            Ok(Response::BackendError(message)) => Err(Failure::Backend(message)),
            Ok(response) => Ok(response),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.control.kill();
                let tail = self.native_tail();
                error!(
                    "Transcription worker (pid {}) did not answer {} within {:?}; killed it{}",
                    self.control.pid,
                    request_name(request),
                    deadline,
                    if tail.is_empty() {
                        String::new()
                    } else {
                        format!(". Native output before the hang:\n{}", tail.join("\n"))
                    }
                );
                Err(Failure::Hung(deadline))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(self.died()),
        }
    }

    /// The worker's stdout closed: collect its exit status and last output.
    fn died(&mut self) -> Failure {
        // Let the stderr thread catch the final lines (the abort message).
        let _ = self.stderr_done.recv_timeout(Duration::from_secs(1));
        let status = {
            let mut child = lock(&self.control.child);
            match wait_exit(&mut child, Duration::from_secs(1)) {
                Some(status) => status.to_string(),
                None => {
                    let _ = child.kill();
                    "unresponsive after closing its output; killed".to_string()
                }
            }
        };
        let tail = self.native_tail();
        if tail.is_empty() {
            error!(
                "Transcription worker (pid {}) died: {}",
                self.control.pid, status
            );
        } else {
            error!(
                "Transcription worker (pid {}) died: {}. Native output before exit:\n{}",
                self.control.pid,
                status,
                tail.join("\n")
            );
        }
        Failure::Crashed(match tail.last() {
            Some(last) => format!("{status}: {last}"),
            None => status,
        })
    }

    /// Recent raw native output (worker log lines are excluded; they were
    /// already re-logged).
    fn native_tail(&self) -> Vec<String> {
        lock(&self.stderr_tail)
            .iter()
            .filter(|line| !line.starts_with(LOG_LINE_PREFIX))
            .cloned()
            .collect()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.control.close_stdin();
        let mut child = lock(&self.control.child);
        if wait_exit(&mut child, SHUTDOWN_GRACE).is_none() {
            warn!(
                "Transcription worker (pid {}) did not exit within {:?}; killing it",
                self.control.pid, SHUTDOWN_GRACE
            );
            let _ = child.kill();
            let _ = child.wait();
        }
        #[cfg(test)]
        LIVE_WORKERS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Wait up to `timeout` for `child` to exit. `None` if it is still running
/// (or its status can't be read).
fn wait_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            _ => return None,
        }
    }
}

/// Worker processes started and not yet reaped. Every worker is reaped when
/// its handle drops, so this is exactly the worker processes still alive.
#[cfg(test)]
static LIVE_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The file Handy was started from, with its identity (device and inode),
/// recorded at startup; see [`worker_exe`]. `None` if either couldn't be
/// read, which skips the check.
#[cfg(all(unix, not(test)))]
static LAUNCHED_EXE: std::sync::OnceLock<Option<(PathBuf, (u64, u64))>> =
    std::sync::OnceLock::new();

#[cfg(all(unix, not(test)))]
fn file_id(path: &std::path::Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Must run before an upgrade can replace the file, so at startup.
#[cfg(all(unix, not(test)))]
fn record_launched_exe() {
    LAUNCHED_EXE.get_or_init(|| {
        std::env::current_exe()
            .and_then(|path| {
                let id = file_id(&path)?;
                Ok((path, id))
            })
            .inspect_err(|e| warn!("Could not identify Handy's executable: {}", e))
            .ok()
    });
}

/// The executable a worker runs: always this very binary, so the two agree
/// on the protocol and on transcribe.cpp's backend libraries. Upgrading or
/// moving Handy while it runs replaces or removes the file it started from,
/// and a worker started from there would be the new version (macOS), or this
/// binary loading the new version's backend libraries (Linux). Only a
/// restart fixes that, so refuse to start one and say so. Windows locks a
/// running executable against replacement. On Linux the worker runs from
/// `/proc/self/exe`, which is this binary even once its file is replaced.
#[cfg(not(test))]
fn worker_exe() -> io::Result<PathBuf> {
    #[cfg(unix)]
    if let Some((path, launched)) = LAUNCHED_EXE.get().and_then(Option::as_ref) {
        if file_id(path).ok().as_ref() != Some(launched) {
            return Err(io::Error::other(
                "Handy was updated or moved while it was running; restart Handy",
            ));
        }
    }
    #[cfg(target_os = "linux")]
    return Ok(PathBuf::from("/proc/self/exe"));
    #[cfg(not(target_os = "linux"))]
    std::env::current_exe()
}

fn encode_request(request: &Request, pcm: Option<&[f32]>) -> Result<Vec<u8>, Failure> {
    encode_message(request, pcm)
        .map_err(|e| Failure::Remote(format!("failed to encode request: {e}")))
}

fn write_frames(mut stdin: ChildStdin, frames: mpsc::Receiver<Vec<u8>>) {
    // Ends when the handle closes stdin (dropping it here sends EOF) or the
    // worker is gone.
    for frame in frames {
        if stdin
            .write_all(&frame)
            .and_then(|()| stdin.flush())
            .is_err()
        {
            break;
        }
    }
}

fn read_responses(stdout: ChildStdout, responses: mpsc::Sender<Response>) {
    let mut stdout = BufReader::new(stdout);
    loop {
        match read_message::<Response>(&mut stdout) {
            Ok(Some((response, _))) => {
                if responses.send(response).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                error!("Transcription worker protocol error: {}", e);
                break;
            }
        }
    }
}

fn request_name(request: &Request) -> &'static str {
    match request {
        Request::Hello { .. } => "hello",
        Request::Load { .. } => "model load",
        Request::Run { .. } => "transcription",
        Request::StreamBegin { .. } => "stream begin",
        Request::Feed => "stream feed",
        Request::Finalize { .. } => "stream finalize",
        Request::StreamReset => "stream reset",
    }
}

/// Re-log a worker stderr line in the parent. Structured lines keep their
/// level; anything else is raw native output.
fn forward_worker_log(line: &str) {
    const TARGET: &str = "transcribe_worker";
    if let Some(rest) = line.strip_prefix(LOG_LINE_PREFIX) {
        let mut parts = rest.splitn(3, '\t');
        if let (Some(level), Some(target), Some(message)) =
            (parts.next(), parts.next(), parts.next())
        {
            let level = level.parse::<Level>().unwrap_or(Level::Info);
            log::log!(target: TARGET, level, "[{}] {}", target, message);
            return;
        }
    }
    log::info!(target: TARGET, "{}", line);
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static SCRIPTED_WORKERS: RefCell<VecDeque<Worker>> = RefCell::new(VecDeque::new());
    }

    pub(super) fn take_scripted_worker() -> Option<Worker> {
        SCRIPTED_WORKERS.with(|workers| workers.borrow_mut().pop_front())
    }

    #[test]
    fn remote_stream_failure_does_not_retry_the_same_server_in_batch() {
        assert!(matches!(
            stream_failure(true, "server stalled".into()),
            Err(EngineError::Failed(message)) if message == "server stalled"
        ));
        assert!(matches!(
            stream_failure(false, "local worker lost".into()),
            Ok(None)
        ));
        assert_eq!(REMOTE_DEADLINES.audio(0), Duration::from_secs(90));
        assert_eq!(REMOTE_DEADLINES.run(16_000 * 30), Duration::from_secs(180));
    }

    #[test]
    fn only_known_cold_load_backend_errors_are_recoverable() {
        assert!(
            Failure::Backend("ASR server: the models did not load in time".into())
                .cold_load_timeout()
        );
        assert!(
            Failure::Backend("another server: ASR MODELS DID NOT LOAD IN TIME".into())
                .cold_load_timeout()
        );
        assert!(!Failure::Backend("GPU stalled".into()).cold_load_timeout());
        assert!(!Failure::Remote("the models did not load in time".into()).cold_load_timeout());
    }

    #[test]
    fn remote_cold_load_budget_is_added_to_terminal_work_deadlines() {
        let shared = Arc::new(Shared::default());
        let mut owner = Owner {
            shared,
            worker: Some(dummy_worker(true, false)),
            spec: None,
            stream: None,
            unloads_done: 0,
            gpu_backend_error: false,
        };
        owner
            .worker
            .as_mut()
            .unwrap()
            .info
            .as_mut()
            .unwrap()
            .cold_load_wait_s = Some(300.0);

        assert_eq!(owner.cold_load_wait(), Duration::from_secs(315));
        assert_eq!(
            owner.finalize_deadline(16_000 * 5),
            REMOTE_DEADLINES.audio(16_000 * 5) + Duration::from_secs(315)
        );
        assert_eq!(
            owner.run_deadline(16_000 * 5),
            REMOTE_DEADLINES.run(16_000 * 5) + Duration::from_secs(315)
        );

        for (seconds, expected) in [
            (None, Duration::ZERO),
            (Some(0.0), Duration::ZERO),
            (Some(-1.0), Duration::ZERO),
            (Some(f64::NAN), Duration::ZERO),
            (Some(f64::INFINITY), Duration::ZERO),
            (Some(0.25), Duration::from_millis(15_250)),
            (
                Some(10_000.0),
                MAX_REMOTE_COLD_LOAD_WAIT + REMOTE_COLD_LOAD_HEADROOM,
            ),
            (
                Some(f64::MAX),
                MAX_REMOTE_COLD_LOAD_WAIT + REMOTE_COLD_LOAD_HEADROOM,
            ),
        ] {
            owner
                .worker
                .as_mut()
                .unwrap()
                .info
                .as_mut()
                .unwrap()
                .cold_load_wait_s = seconds;
            assert_eq!(owner.cold_load_wait(), expected, "budget {seconds:?}");
        }

        owner.worker = Some(dummy_worker(false, false));
        owner
            .worker
            .as_mut()
            .unwrap()
            .info
            .as_mut()
            .unwrap()
            .cold_load_wait_s = Some(300.0);
        assert_eq!(owner.cold_load_wait(), Duration::ZERO);
    }

    type SeenRequests = Arc<Mutex<Vec<(&'static str, Vec<f32>)>>>;

    fn scripted_remote_owner(
        replies: Vec<Response>,
    ) -> (Owner, SeenRequests, Vec<thread::JoinHandle<()>>) {
        let seen: SeenRequests = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let mut threads = Vec::new();
        for _ in 0..3 {
            let mut worker = dummy_worker(true, false);
            let info = worker.info.clone().unwrap();
            let (requests_tx, requests) = mpsc::channel::<Vec<u8>>();
            let (response_tx, responses) = mpsc::channel();
            *lock(&worker.control.stdin) = Some(requests_tx);
            worker.responses = responses;
            let seen = Arc::clone(&seen);
            let replies = Arc::clone(&replies);
            threads.push(thread::spawn(move || {
                while let Ok(frame) = requests.recv() {
                    let (request, pcm): (Request, _) =
                        read_message(&mut frame.as_slice()).unwrap().unwrap();
                    lock(&seen).push((request_name(&request), pcm));
                    let response = match request {
                        Request::Hello { .. } => Response::Hello { devices: None },
                        Request::Load { .. } => Response::Loaded(info.clone()),
                        Request::StreamBegin { .. } | Request::StreamReset => Response::Ok,
                        Request::Run { .. } | Request::Finalize { .. } => lock(&replies)
                            .pop_front()
                            .expect("scripted terminal response"),
                        Request::Feed => panic!("unexpected feed"),
                    };
                    if response_tx.send(response).is_err() {
                        break;
                    }
                }
            }));
            SCRIPTED_WORKERS.with(|workers| workers.borrow_mut().push_back(worker));
        }
        let mut owner = Owner {
            shared: Arc::new(Shared::default()),
            worker: None,
            spec: None,
            stream: None,
            unloads_done: 0,
            gpu_backend_error: false,
        };
        owner
            .load(LoadSpec {
                path: "remote-test-model".into(),
                backend: Backend::Auto,
                device: DeviceSelector::Auto,
            })
            .unwrap();
        (owner, seen, threads)
    }

    fn finish_scripted_owner(owner: Owner, threads: Vec<thread::JoinHandle<()>>) {
        drop(owner);
        SCRIPTED_WORKERS.with(|workers| workers.borrow_mut().clear());
        for thread in threads {
            thread.join().unwrap();
        }
    }

    fn start_scripted_stream(owner: &mut Owner) {
        owner
            .stream_begin(
                ActiveStream {
                    id: 1,
                    epoch: 0,
                    closed: Arc::new(AtomicBool::new(false)),
                    on_progress: Box::new(|_| {}),
                    pending_ms: 0,
                    remote: false,
                    failure: None,
                },
                &RunOptions::default(),
                &StreamOptions::default(),
            )
            .unwrap();
    }

    fn cold_timeout_response() -> Response {
        Response::BackendError("ASR server: the models did not load in time".into())
    }

    #[test]
    fn cold_stream_then_batch_retry_preserves_audio_and_bounds_requests() {
        let transcript: Transcript = serde_json::from_value(serde_json::json!({
            "text": "recovered",
            "raw_text": "recovered",
            "language": null,
            "timestamp_kind": "None",
            "segments": []
        }))
        .unwrap();
        let (mut owner, seen, threads) = scripted_remote_owner(vec![
            cold_timeout_response(),
            cold_timeout_response(),
            Response::Transcript(transcript),
        ]);
        start_scripted_stream(&mut owner);
        assert!(owner.finalize(1, false, 0).unwrap().is_none());
        let pcm = vec![0.0, 0.25, -0.5, 1.0];
        assert_eq!(
            owner
                .transcribe(&pcm, &RunOptions::default(), 0)
                .unwrap()
                .text,
            "recovered"
        );
        finish_scripted_owner(owner, threads);
        let seen = lock(&seen);
        assert_eq!(
            seen.iter()
                .filter(|(name, _)| *name == "stream finalize")
                .count(),
            1
        );
        let batches: Vec<_> = seen
            .iter()
            .filter(|(name, _)| *name == "transcription")
            .collect();
        assert_eq!(batches.len(), 2);
        assert!(batches.iter().all(|(_, samples)| samples == &pcm));
    }

    #[test]
    fn cold_batch_timeout_retries_once_but_other_stream_errors_do_not_retry() {
        let (mut owner, seen, threads) =
            scripted_remote_owner(vec![cold_timeout_response(), cold_timeout_response()]);
        assert!(owner.transcribe(&[0.5], &RunOptions::default(), 0).is_err());
        finish_scripted_owner(owner, threads);
        assert_eq!(
            lock(&seen)
                .iter()
                .filter(|(name, _)| *name == "transcription")
                .count(),
            2
        );

        let (mut owner, seen, threads) =
            scripted_remote_owner(vec![Response::BackendError("GPU stalled".into())]);
        start_scripted_stream(&mut owner);
        assert!(matches!(
            owner.finalize(1, false, 0),
            Err(EngineError::Failed(message)) if message.contains("GPU stalled")
        ));
        finish_scripted_owner(owner, threads);
        assert!(!lock(&seen).iter().any(|(name, _)| *name == "transcription"));
    }

    /// Run with server/tests/slow_wake_fixture.py and HANDY_TEST_SLOW_WAKE_PORT.
    #[test]
    #[ignore = "requires the slow-wake fixture and takes more than 90 seconds"]
    fn remote_stream_survives_slow_wake_after_hot_load() {
        let port: u16 = std::env::var("HANDY_TEST_SLOW_WAKE_PORT")
            .expect("set HANDY_TEST_SLOW_WAKE_PORT to the fixture's port")
            .parse()
            .unwrap();
        let mut socket = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(180)))
            .unwrap();
        let mut worker = dummy_worker(true, false);
        worker.info = None;
        let (request_tx, requests) = mpsc::channel::<Vec<u8>>();
        let (response_tx, responses) = mpsc::channel();
        *lock(&worker.control.stdin) = Some(request_tx);
        worker.responses = responses;
        let relay = thread::spawn(move || {
            while let Ok(frame) = requests.recv() {
                socket.write_all(&frame).unwrap();
                let (response, _): (Response, _) = read_message(&mut socket).unwrap().unwrap();
                if response_tx.send(response).is_err() {
                    break;
                }
            }
        });
        SCRIPTED_WORKERS.with(|workers| workers.borrow_mut().push_back(worker));
        let mut owner = Owner {
            shared: Arc::new(Shared::default()),
            worker: None,
            spec: None,
            stream: None,
            unloads_done: 0,
            gpu_backend_error: false,
        };
        let info = owner
            .load(LoadSpec {
                path: "remote-test-model".into(),
                backend: Backend::Auto,
                device: DeviceSelector::Auto,
            })
            .unwrap();
        assert_eq!(info.cold_load_wait_s, Some(300.0));
        start_scripted_stream(&mut owner);
        owner.feed(1, &vec![0.25; 3200]);
        let start = Instant::now();
        let result = owner.finalize(1, true, 0).unwrap().unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed > Duration::from_secs(90), "waited {elapsed:?}");
        assert_eq!(result.text.full, "3200 samples");
        assert_eq!(result.language.as_deref(), Some("en"));
        finish_scripted_owner(owner, vec![relay]);
        println!("hot connection cold-finalized successfully after {elapsed:?}");
    }

    #[test]
    fn remote_feed_failure_reaches_finalize_but_cancellation_takes_precedence() {
        let shared = Arc::new(Shared::default());
        let mut owner = Owner {
            shared: Arc::clone(&shared),
            worker: None,
            spec: None,
            stream: None,
            unloads_done: 0,
            gpu_backend_error: false,
        };
        for cancelled in [false, true] {
            owner.stream = Some(ActiveStream {
                id: 1,
                epoch: 0,
                closed: Arc::new(AtomicBool::new(false)),
                on_progress: Box::new(|_| {}),
                pending_ms: 0,
                remote: true,
                failure: Some("GPU stalled".into()),
            });
            if cancelled {
                shared.cancel_epoch.fetch_add(1, Ordering::SeqCst);
            }
            let result = owner.finalize(1, false, 0);
            if cancelled {
                assert!(matches!(result, Err(EngineError::Cancelled)));
            } else {
                assert!(
                    matches!(result, Err(EngineError::Failed(message)) if message == "GPU stalled")
                );
            }
        }
    }

    #[test]
    fn deadlines_scale_with_the_audio_above_a_floor() {
        let gpu = Deadlines::for_device(true);
        assert_eq!(gpu, GPU_DEADLINES);
        assert_eq!(gpu.audio(0), gpu.call_floor);
        assert_eq!(gpu.audio(16_000 / 2), gpu.call_floor);
        assert_eq!(gpu.audio(16_000 * 5), Duration::from_secs(50));
        assert_eq!(gpu.run(16_000), gpu.run_floor);
        assert_eq!(gpu.run(16_000 * 10), Duration::from_secs(100));

        let cpu = Deadlines::for_device(false);
        assert_eq!(cpu, CPU_DEADLINES);
        assert_eq!(cpu.audio(16_000), cpu.call_floor);
        assert_eq!(cpu.audio(16_000 * 10), Duration::from_secs(200));
        assert_eq!(cpu.run(16_000 * 5), cpu.run_floor);
        assert_eq!(cpu.run(16_000 * 60), Duration::from_secs(1200));
        // CPU is never stricter than GPU.
        for secs in [0, 1, 5, 30, 120, 600] {
            assert!(cpu.audio(secs * 16_000) >= gpu.audio(secs * 16_000));
            assert!(cpu.run(secs * 16_000) >= gpu.run(secs * 16_000));
        }

        assert_eq!(ms_to_samples(1500), 24_000);
        assert_eq!(ms_to_samples(-5), 0);
    }

    #[test]
    fn remote_probe_failure_never_marks_local_gpu_unavailable() {
        let shared = Shared {
            gpu_allowed: true,
            ..Shared::default()
        };
        shared.record_probe_failure(
            &StartFailure {
                failure: Failure::Crashed("connection refused".into()),
                remote: true,
            },
            false,
        );
        assert!(!shared.gpu_unavailable());

        shared.record_probe_failure(
            &StartFailure {
                failure: Failure::Crashed("segfault".into()),
                remote: false,
            },
            false,
        );
        assert!(shared.gpu_unavailable());
    }

    #[test]
    fn remote_start_retries_transient_crash_and_recovers() {
        let delays = [Duration::from_millis(5), Duration::from_millis(5)];
        let mut attempts = 0;
        let res = start_with_remote_retry(
            &delays,
            || false,
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(StartFailure {
                        failure: Failure::Crashed("connection refused".into()),
                        remote: true,
                    })
                } else {
                    Ok("connected")
                }
            },
        );
        assert_eq!(attempts, 3);
        assert_eq!(res.ok(), Some("connected"));
    }

    #[test]
    fn remote_start_stops_retrying_on_cancel_or_non_transient_error() {
        let delays = [Duration::from_millis(50), Duration::from_millis(50)];
        let mut attempts = 0;
        let cancelled = start_with_remote_retry::<()>(
            &delays,
            || true,
            || {
                attempts += 1;
                Err(StartFailure {
                    failure: Failure::Crashed("connection refused".into()),
                    remote: true,
                })
            },
        );
        assert_eq!(attempts, 1);
        assert!(matches!(
            cancelled,
            Err(StartFailure {
                failure: Failure::Cancelled,
                remote: true
            })
        ));

        let mut local_attempts = 0;
        let local = start_with_remote_retry::<()>(
            &delays,
            || false,
            || {
                local_attempts += 1;
                Err(StartFailure {
                    failure: Failure::Crashed("gpu crash".into()),
                    remote: false,
                })
            },
        );
        assert_eq!(local_attempts, 1);
        assert!(matches!(
            local,
            Err(StartFailure {
                failure: Failure::Crashed(_),
                remote: false
            })
        ));

        let mut remote_err_attempts = 0;
        let remote_err = start_with_remote_retry::<()>(
            &delays,
            || false,
            || {
                remote_err_attempts += 1;
                Err(StartFailure {
                    failure: Failure::Remote("bad request".into()),
                    remote: true,
                })
            },
        );
        assert_eq!(remote_err_attempts, 1);
        assert!(matches!(
            remote_err,
            Err(StartFailure {
                failure: Failure::Remote(_),
                remote: true
            })
        ));
    }

    fn dummy_worker(remote: bool, on_gpu: bool) -> Worker {
        let mut command = ProcessCommand::new(std::env::current_exe().expect("test executable"));
        command
            .arg("--help")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = command.spawn().expect("spawn short-lived dummy process");
        LIVE_WORKERS.fetch_add(1, Ordering::SeqCst);
        let pid = child.id();
        let (_resp_tx, responses) = mpsc::channel();
        let (_err_tx, stderr_done) = mpsc::channel();
        let info: LoadedInfo = serde_json::from_value(serde_json::json!({
            "arch": "qwen3_asr",
            "variant": "test",
            "backend": if remote { "remote-openvino" } else { "vulkan" },
            "device": if remote { "remote-gpu" } else { "local-gpu" },
            "on_gpu": on_gpu,
            "capabilities": {
                "native_sample_rate": 16000,
                "languages": ["en"],
                "translate_target_languages": [],
                "max_timestamp_kind": "None",
                "supports_language_detect": true,
                "supports_translate": false,
                "supports_streaming": true,
                "supports_spec_decode": false,
                "max_audio_ms": 0
            },
            "supports_initial_prompt": false,
            "supports_long_form": true,
            "supports_vocabulary": true
        }))
        .expect("valid LoadedInfo fixture");
        Worker {
            remote,
            control: Arc::new(Control {
                pid,
                child: Mutex::new(child),
                stdin: Mutex::new(None),
            }),
            responses,
            stderr_done,
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
            info: Some(info),
        }
    }

    #[test]
    fn remote_worker_loss_never_marks_local_gpu_unavailable() {
        let shared = Arc::new(Shared {
            gpu_allowed: true,
            ..Shared::default()
        });
        let mut owner = Owner {
            shared: Arc::clone(&shared),
            worker: Some(dummy_worker(true, true)),
            spec: None,
            stream: None,
            unloads_done: 0,
            gpu_backend_error: false,
        };

        assert!(!owner.worker_lost("stream feed", &Failure::Crashed("connection reset".into())));
        assert!(owner.worker.is_none());
        assert!(!shared.gpu_unavailable());
        assert!(!owner.gpu_backend_error);

        owner.worker = Some(dummy_worker(true, true));
        assert!(!owner.worker_lost("transcription", &Failure::Backend("remote error".into())));
        assert!(!shared.gpu_unavailable());
        assert!(!owner.gpu_backend_error);

        owner.worker = Some(dummy_worker(true, true));
        assert!(!owner.worker_lost("transcription", &Failure::Backend("remote error".into())));
        assert!(!shared.gpu_unavailable());
        assert!(!owner.gpu_backend_error);

        owner.worker = Some(dummy_worker(false, true));
        assert!(owner.worker_lost("transcription", &Failure::Crashed("gpu crash".into())));
        assert!(owner.worker.is_none());
        assert!(shared.gpu_unavailable());
    }
}

/// End-to-end checks against a real worker and model. Crash and hang tests
/// need a debug worker exe (fault injection is compiled out of release), and
/// the stream tests a model that can stream.
/// Run with:
/// `HANDY_TRANSCRIBE_WORKER_EXE=target/debug/handy HANDY_TEST_MODEL=<gguf>
///  HANDY_TEST_WAV=<16 kHz mono wav> cargo test --lib engine_supervisor --
///  --ignored --nocapture --test-threads=1`
#[cfg(test)]
mod tests {
    use super::*;

    fn env_path(name: &str) -> PathBuf {
        PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("set {name}")))
    }

    fn test_pcm() -> Vec<f32> {
        crate::audio_toolkit::read_wav_samples(env_path("HANDY_TEST_WAV")).expect("read wav")
    }

    fn spec() -> LoadSpec {
        LoadSpec {
            path: env_path("HANDY_TEST_MODEL"),
            backend: Backend::Auto,
            device: DeviceSelector::Auto,
        }
    }

    /// Faults are read by each worker at spawn, so set them before loading.
    fn set_fault(fault: Option<&str>, gpu_only: bool) {
        let marker = std::env::temp_dir().join("handy-worker-fault-once");
        let _ = std::fs::remove_file(&marker);
        std::env::remove_var("HANDY_WORKER_FAULT_ONCE");
        std::env::remove_var("HANDY_WORKER_FAULT_GPU_ONLY");
        match fault {
            Some(fault) => {
                std::env::set_var("HANDY_WORKER_FAULT", fault);
                if gpu_only {
                    std::env::set_var("HANDY_WORKER_FAULT_GPU_ONLY", "1");
                } else {
                    std::env::set_var("HANDY_WORKER_FAULT_ONCE", marker);
                }
            }
            None => std::env::remove_var("HANDY_WORKER_FAULT"),
        }
    }

    /// The workers alive right now.
    fn worker_count() -> usize {
        LIVE_WORKERS.load(Ordering::SeqCst)
    }

    /// Feed 30 ms frames a little faster than a microphone would.
    fn feed_paced(stream: &StreamHandle, pcm: &[f32]) {
        for frame in pcm.chunks(480) {
            stream.feed(frame.to_vec());
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn stream_all(
        engine: &EngineSupervisor,
        pcm: &[f32],
    ) -> Result<Option<Finalized>, EngineError> {
        let stream =
            engine.start_stream(RunOptions::default(), StreamOptions::default(), |_| {})?;
        feed_paced(&stream, pcm);
        stream.finalize(false)
    }

    /// Block until the owner is waiting on `what` (a [`request_name`]) in
    /// the worker, so a cancel lands on that work rather than before or
    /// after it, however fast the model is.
    fn wait_in_flight(engine: &EngineSupervisor, what: &str) {
        let started = Instant::now();
        while !lock(&engine.shared.in_flight)
            .as_ref()
            .is_some_and(|call| call.what == what)
        {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "{what} never started"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// The test clip repeated to at least `secs` seconds.
    fn long_pcm(secs: usize) -> Vec<f32> {
        let clip = test_pcm();
        clip.repeat((secs * 16_000).div_ceil(clip.len()))
    }

    /// Never two workers: a reload or unload has fully stopped the old
    /// worker before anything else happens.
    #[test]
    #[ignore]
    fn one_worker_at_a_time() {
        set_fault(None, false);
        let engine = EngineSupervisor::new(true);
        for _ in 0..3 {
            engine.load(spec()).unwrap();
            assert_eq!(worker_count(), 1);
        }
        engine.unload().wait();
        assert_eq!(worker_count(), 0);
        assert!(engine.loaded().is_none());
        // A device probe with nothing loaded leaves no worker behind.
        assert!(engine.devices().is_some());
        assert_eq!(worker_count(), 0);
    }

    /// A cancel between two runs from one mark (two chunks of one
    /// transcription) stops the second; a fresh mark runs again.
    #[test]
    #[ignore]
    fn cancel_between_runs_stops_the_rest_of_the_mark() {
        set_fault(None, false);
        let engine = EngineSupervisor::new(true);
        engine.load(spec()).unwrap();
        let mark = engine.cancel_mark();
        engine
            .transcribe_since(mark, test_pcm(), RunOptions::default())
            .unwrap();
        engine.cancel();
        assert!(matches!(
            engine.transcribe_since(mark, test_pcm(), RunOptions::default()),
            Err(EngineError::Cancelled)
        ));
        engine
            .transcribe(test_pcm(), RunOptions::default())
            .unwrap();
    }

    /// A worker crash mid-stream loses the stream; the batch fallback then
    /// runs in a fresh worker.
    #[test]
    #[ignore]
    fn crash_mid_stream_falls_back_to_batch() {
        let pcm = test_pcm();
        set_fault(Some("abort@feed"), false);
        let engine = EngineSupervisor::new(true);
        engine.load(spec()).unwrap();
        assert!(stream_all(&engine, &pcm).unwrap().is_none());
        let t = Instant::now();
        let transcript = engine.transcribe(pcm, RunOptions::default()).unwrap();
        println!(
            "batch fallback after crash {:?} on '{}': {}",
            t.elapsed(),
            engine.loaded().unwrap().backend,
            transcript.text
        );
        assert!(engine.loaded().is_some());
        set_fault(None, false);
    }

    /// A hung finalize is killed at its deadline (sized by the buffered
    /// audio, at least the device's call floor) and the batch fallback runs in a fresh
    /// worker.
    #[test]
    #[ignore]
    fn hung_finalize_is_killed_and_recovers() {
        let pcm = test_pcm();
        set_fault(Some("hang@finalize"), false);
        let engine = EngineSupervisor::new(true);
        engine.load(spec()).unwrap();
        let t = Instant::now();
        assert!(stream_all(&engine, &pcm).unwrap().is_none());
        println!("stream + hung finalize gave up after {:?}", t.elapsed());
        let t = Instant::now();
        let transcript = engine.transcribe(pcm, RunOptions::default()).unwrap();
        println!(
            "batch fallback after hang {:?}: {}",
            t.elapsed(),
            transcript.text
        );
        set_fault(None, false);
    }

    /// Cancelling a stream finalize reports `Cancelled`, never "no result"
    /// (which would start a batch run), and the next use works.
    #[test]
    #[ignore]
    fn cancel_during_finalize_is_cancelled() {
        let pcm = test_pcm();
        set_fault(Some("hang@finalize"), false);
        let engine = EngineSupervisor::new(true);
        engine.load(spec()).unwrap();
        let stream = engine
            .start_stream(RunOptions::default(), StreamOptions::default(), |_| {})
            .unwrap();
        feed_paced(&stream, &pcm);
        let finalize = thread::spawn(move || stream.finalize(false));
        wait_in_flight(&engine, "stream finalize");
        let t = Instant::now();
        engine.cancel();
        let result = finalize.join().unwrap();
        println!("finalize cancelled {:?} after cancel()", t.elapsed());
        assert!(matches!(result, Err(EngineError::Cancelled)));
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(!engine.shared.gpu_unavailable());
        engine.transcribe(pcm, RunOptions::default()).unwrap();
        set_fault(None, false);
    }

    /// Cancelling during a hung feed stops it at once (not at the feed
    /// deadline), skips the queued frames, and the finalize reports
    /// `Cancelled` even though the stream's worker is gone.
    #[test]
    #[ignore]
    fn cancel_during_hung_feed_is_cancelled() {
        let pcm = test_pcm();
        set_fault(Some("hang@feed"), false);
        let engine = EngineSupervisor::new(true);
        engine.load(spec()).unwrap();
        let stream = engine
            .start_stream(RunOptions::default(), StreamOptions::default(), |_| {})
            .unwrap();
        feed_paced(&stream, &pcm);
        wait_in_flight(&engine, "stream feed");
        let t = Instant::now();
        engine.cancel();
        let result = stream.finalize(false);
        println!("hung feed cancelled {:?} after cancel()", t.elapsed());
        assert!(matches!(result, Err(EngineError::Cancelled)));
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(!engine.shared.gpu_unavailable());
        engine.transcribe(pcm, RunOptions::default()).unwrap();
        set_fault(None, false);
    }

    /// An unload reads as unloaded at once, even while it waits behind a
    /// run, so a new dictation queues a fresh load instead of assuming the
    /// model is there.
    #[test]
    #[ignore]
    fn unload_reads_unloaded_at_once() {
        set_fault(None, false);
        let engine = EngineSupervisor::new(true);
        engine.load(spec()).unwrap();
        let run = {
            let engine = engine.clone();
            thread::spawn(move || engine.transcribe(long_pcm(60), RunOptions::default()))
        };
        wait_in_flight(&engine, "transcription");
        let unload = {
            let engine = engine.clone();
            thread::spawn(move || engine.unload().wait())
        };
        let t = Instant::now();
        while engine.loaded().is_some() {
            assert!(t.elapsed() < Duration::from_secs(1), "still reads loaded");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(lock(&engine.shared.in_flight).is_some(), "run still going");
        run.join().unwrap().unwrap();
        unload.join().unwrap();
        assert!(engine.loaded().is_none());
        assert_eq!(worker_count(), 0);
    }

    /// An unload that is still waiting its turn can't affect a load
    /// requested after it (a new recording right after an "Immediately"
    /// unload): the newer model ends up loaded and usable.
    #[test]
    #[ignore]
    fn queued_unload_never_affects_a_later_load() {
        set_fault(None, false);
        let engine = EngineSupervisor::new(true);
        engine.load(spec()).unwrap();
        let run = {
            let engine = engine.clone();
            thread::spawn(move || engine.transcribe(long_pcm(60), RunOptions::default()))
        };
        wait_in_flight(&engine, "transcription");
        drop(engine.unload());
        assert!(
            engine.loaded().is_none(),
            "a new recording must see no model"
        );
        engine.load(spec()).unwrap();
        run.join().unwrap().unwrap();
        assert!(engine.loaded().is_some());
        assert_eq!(worker_count(), 1);
        engine
            .transcribe(test_pcm(), RunOptions::default())
            .unwrap();
    }

    /// A crash that only happens on the GPU: the dictation succeeds on CPU,
    /// the GPU is marked unavailable, and later loads use CPU.
    #[test]
    #[ignore]
    fn gpu_only_crash_recovers_on_cpu() {
        let pcm = test_pcm();
        set_fault(Some("abort@run"), true);
        let engine = EngineSupervisor::new(true);
        let info = engine.load(spec()).unwrap();
        assert!(info.on_gpu, "needs a GPU to test GPU-only faults");
        let transcript = engine
            .transcribe(pcm.clone(), RunOptions::default())
            .unwrap();
        println!("recovered on CPU: {}", transcript.text);
        assert!(engine.shared.gpu_unavailable());
        assert!(!engine.loaded().unwrap().on_gpu);
        let info = engine.load(spec()).unwrap();
        assert!(
            !info.on_gpu,
            "loads stay on CPU while the GPU is marked unavailable"
        );
        engine.transcribe(pcm, RunOptions::default()).unwrap();
        set_fault(None, false);
    }

    /// A one-off backend error on the GPU (a lost device the driver then
    /// resets): the run is retried in a fresh worker on the same GPU, and the
    /// GPU stays available.
    #[test]
    #[ignore]
    fn one_off_gpu_backend_error_retries_on_gpu() {
        let pcm = test_pcm();
        set_fault(Some("backend@run"), false);
        let engine = EngineSupervisor::new(true);
        let info = engine.load(spec()).unwrap();
        assert!(info.on_gpu, "needs a GPU to test GPU backend errors");
        let transcript = engine.transcribe(pcm, RunOptions::default()).unwrap();
        println!("recovered on a fresh GPU worker: {}", transcript.text);
        assert!(!engine.shared.gpu_unavailable());
        assert!(engine.loaded().unwrap().on_gpu);
        set_fault(None, false);
    }

    /// A backend error on every GPU run (a broken device or driver): the
    /// fresh GPU worker fails too, so the dictation succeeds on CPU and the
    /// GPU is marked unavailable.
    #[test]
    #[ignore]
    fn persistent_gpu_backend_error_recovers_on_cpu() {
        let pcm = test_pcm();
        set_fault(Some("backend@run"), true);
        let engine = EngineSupervisor::new(true);
        let info = engine.load(spec()).unwrap();
        assert!(info.on_gpu, "needs a GPU to test GPU backend errors");
        let transcript = engine.transcribe(pcm, RunOptions::default()).unwrap();
        println!("recovered on CPU: {}", transcript.text);
        assert!(engine.shared.gpu_unavailable());
        assert!(!engine.loaded().unwrap().on_gpu);
        set_fault(None, false);
    }

    /// A GPU driver that crashes while its backend registers, before the
    /// hello: only a CPU-only worker survives it, so that is where the model
    /// loads. The GPU is marked unavailable, later loads stay CPU-only and devices
    /// aren't probed, until "try the GPU again" (a settings change).
    #[test]
    #[ignore]
    fn gpu_backend_init_crash_uses_cpu_only_worker() {
        let pcm = test_pcm();
        set_fault(Some("abort@init"), true);
        let engine = EngineSupervisor::new(true);
        let info = engine.load(spec()).unwrap();
        assert!(!info.on_gpu, "loaded on '{}'", info.backend);
        assert!(engine.shared.gpu_unavailable());
        assert!(engine.devices().is_none());
        engine.transcribe(pcm, RunOptions::default()).unwrap();
        // The fault still fires in any worker with GPU backends.
        assert!(!engine.load(spec()).unwrap().on_gpu);
        set_fault(None, false);
        engine.retry_gpu("test");
        assert!(engine.load(spec()).unwrap().on_gpu);
        assert!(engine.devices().is_some());
    }

    /// With the CPU accelerator, the model worker is CPU-only (a GPU-only
    /// init fault never fires), and a device probe runs beside it rather
    /// than stopping it.
    #[test]
    #[ignore]
    fn cpu_setting_uses_cpu_only_worker_and_probe_leaves_it_running() {
        let pcm = test_pcm();
        set_fault(Some("abort@init"), true);
        let engine = EngineSupervisor::new(true);
        let info = engine
            .load(LoadSpec {
                backend: Backend::Cpu,
                ..spec()
            })
            .unwrap();
        assert!(!info.on_gpu);
        assert!(!engine.shared.gpu_unavailable());
        set_fault(None, false);
        assert!(engine.devices().is_some());
        assert_eq!(worker_count(), 1);
        assert!(engine.loaded().is_some());
        engine.transcribe(pcm, RunOptions::default()).unwrap();
    }

    /// A host that must not use the GPU: even an `Auto` load and the device
    /// probe run CPU-only, so a GPU-only init fault never fires.
    #[test]
    #[ignore]
    fn gpu_disallowed_host_never_registers_a_gpu_backend() {
        set_fault(Some("abort@init"), true);
        let engine = EngineSupervisor::new(false);
        let devices = engine.devices().expect("devices not listed");
        assert!(devices.iter().all(|d| !d.is_gpu()), "{devices:?}");
        assert!(!engine.load(spec()).unwrap().on_gpu);
        assert!(!engine.shared.gpu_unavailable());
        set_fault(None, false);
    }

    /// The mask itself: a CPU-only worker registers no GPU device, including
    /// compiled-in ones such as Metal.
    #[test]
    #[ignore]
    fn cpu_only_worker_lists_no_gpu() {
        set_fault(None, false);
        let mut worker = Worker::spawn(true).unwrap();
        let Ok(Response::Hello {
            devices: Some(devices),
        }) = worker.call(&Request::Hello { list_devices: true }, None, HELLO_TIMEOUT)
        else {
            panic!("no device list");
        };
        println!("CPU-only worker devices: {devices:?}");
        assert!(!devices.is_empty());
        assert!(devices.iter().all(|d| !d.is_gpu()));
    }

    /// An explicit device never falls back to CPU.
    #[test]
    #[ignore]
    fn pinned_device_fails_loudly() {
        let pcm = test_pcm();
        set_fault(Some("abort@run"), true);
        let engine = EngineSupervisor::new(true);
        let devices = engine.devices().expect("devices not listed");
        let gpu = devices.iter().find(|d| d.is_gpu()).expect("needs a GPU");
        let info = engine
            .load(LoadSpec {
                device: DeviceSelector::Index(gpu.index.unwrap()),
                ..spec()
            })
            .unwrap();
        assert!(info.on_gpu);
        assert!(engine.transcribe(pcm, RunOptions::default()).is_err());
        assert!(!engine.shared.gpu_unavailable());
        set_fault(None, false);
    }

    /// Cancel mid-run: the run stops promptly, without a retry, the model
    /// still reads as loaded, and the next run works in a fresh worker.
    #[test]
    #[ignore]
    fn cancel_stops_a_run() {
        let pcm = long_pcm(60);
        set_fault(None, false);
        let engine = EngineSupervisor::new(true);
        engine.load(spec()).unwrap();
        let run = {
            let engine = engine.clone();
            let pcm = pcm.clone();
            thread::spawn(move || engine.transcribe(pcm, RunOptions::default()))
        };
        wait_in_flight(&engine, "transcription");
        let t = Instant::now();
        engine.cancel();
        let result = run.join().unwrap();
        println!("cancelled {:?} after cancel()", t.elapsed());
        assert!(matches!(result, Err(EngineError::Cancelled)));
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(engine.loaded().is_some());
        assert!(!engine.shared.gpu_unavailable());
        let t = Instant::now();
        engine
            .transcribe(test_pcm(), RunOptions::default())
            .unwrap();
        println!("next run took {:?}", t.elapsed());
    }

    /// Cancel a hung run: killed at once, no retry, no GPU
    /// flag, and the next run starts a fresh worker.
    #[test]
    #[ignore]
    fn cancel_kills_a_hung_run() {
        let pcm = test_pcm();
        set_fault(Some("hang@run"), false);
        let engine = EngineSupervisor::new(true);
        engine.load(spec()).unwrap();
        let run = {
            let engine = engine.clone();
            let pcm = pcm.clone();
            thread::spawn(move || engine.transcribe(pcm, RunOptions::default()))
        };
        wait_in_flight(&engine, "transcription");
        // Cancel only once the worker is actually hung, not on its way there.
        let marker = std::env::temp_dir().join("handy-worker-fault-once");
        while !marker.exists() {
            thread::sleep(Duration::from_millis(1));
        }
        let t = Instant::now();
        engine.cancel();
        let result = run.join().unwrap();
        println!("hung run cancelled {:?} after cancel()", t.elapsed());
        assert!(matches!(result, Err(EngineError::Cancelled)));
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(!engine.shared.gpu_unavailable());
        engine.transcribe(pcm, RunOptions::default()).unwrap();
        set_fault(None, false);
    }

    /// A worker hung in native code still exits when its parent goes away
    /// (stdin closes), without being killed.
    #[test]
    #[ignore]
    fn hung_worker_exits_when_stdin_closes() {
        set_fault(Some("hang@run"), false);
        let mut worker = Worker::spawn(false).unwrap();
        worker
            .call(
                &Request::Hello {
                    list_devices: false,
                },
                None,
                HELLO_TIMEOUT,
            )
            .unwrap();
        let spec = spec();
        let load = Request::Load {
            path: spec.path,
            backend: spec.backend,
            device: spec.device,
        };
        worker.call(&load, None, LOAD_TIMEOUT).unwrap();
        let run = Request::Run {
            options: RunOptions::default(),
        };
        assert!(worker
            .control
            .send(encode_message(&run, Some(&test_pcm())).unwrap()));
        thread::sleep(Duration::from_secs(1));
        worker.control.close_stdin();
        let t = Instant::now();
        let status = loop {
            if let Some(status) = lock(&worker.control.child).try_wait().unwrap() {
                break status;
            }
            assert!(t.elapsed() < SHUTDOWN_GRACE, "worker outlived its stdin");
            thread::sleep(Duration::from_millis(10));
        };
        println!(
            "hung worker exited {:?} after stdin closed: {status}",
            t.elapsed()
        );
        assert!(status.success());
        set_fault(None, false);
    }
}
