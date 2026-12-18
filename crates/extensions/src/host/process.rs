//! Process-backed transport for opt-in RustPad extensions.
//!
//! Each extension runs in its own child process and speaks the versioned
//! newline-delimited JSON protocol from [`crate::api::protocol`]. The host owns
//! the process lifecycle: every request is bounded by a timeout, cancellation
//! can terminate the process, and process failure never unwinds into the
//! calling editor.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::api::{
    ExtensionBackend, ExtensionError, ExtensionMessage, HandshakeRequest, HandshakeResponse,
    HostMessage, InvokeOutcome, InvokeRequest, Timeout,
};

/// Maximum accepted size of one newline-delimited JSON wire message.
pub const MAX_WIRE_LINE_BYTES: usize = 16 * 1024 * 1024;

const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

/// How to launch one installed extension process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchSpec {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<PathBuf>,
}

impl LaunchSpec {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            working_dir: None,
        }
    }

    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Resolve relative program/argument paths against the extension directory
    /// and set the working directory there.
    pub fn resolve(mut self, base_dir: &Path) -> Self {
        let program_path = Path::new(&self.program);
        if !program_path.is_absolute() {
            let candidate = base_dir.join(program_path);
            if self.program.contains('/') || self.program.contains('\\') || candidate.is_file() {
                self.program = candidate.to_string_lossy().into_owned();
            }
        }

        self.args = self
            .args
            .into_iter()
            .map(|arg| {
                let path = Path::new(&arg);
                if path.is_absolute() {
                    return arg;
                }
                let candidate = base_dir.join(path);
                if candidate.exists() {
                    return candidate.to_string_lossy().into_owned();
                }
                arg
            })
            .collect();

        if self.working_dir.is_none() {
            self.working_dir = Some(base_dir.to_path_buf());
        }
        self
    }
}

struct ProcessShared {
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    alive: AtomicBool,
}

impl ProcessShared {
    fn terminate(&self) {
        self.alive.store(false, Ordering::SeqCst);
        let mut child_guard = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(mut child) = child_guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let mut stdin_guard = self
            .stdin
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stdin_guard.take();
    }

    fn try_wait_exited(&self) -> bool {
        let mut child_guard = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match child_guard.as_mut() {
            None => true,
            Some(child) => match child.try_wait() {
                Ok(Some(_)) => {
                    self.alive.store(false, Ordering::SeqCst);
                    true
                }
                Ok(None) => false,
                Err(_) => {
                    self.alive.store(false, Ordering::SeqCst);
                    true
                }
            },
        }
    }
}

impl Drop for ProcessShared {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Ok(mut child_guard) = self.child.lock() {
            if let Some(mut child) = child_guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

/// Handle used to observe or terminate a running extension process.
#[derive(Clone)]
pub struct ProcessControl {
    shared: Arc<ProcessShared>,
}

impl ProcessControl {
    /// Kill the extension process immediately. Safe to call from a cancellation
    /// watcher thread.
    pub fn kill(&self) {
        self.shared.terminate();
    }

    pub fn terminate(&self) {
        self.shared.terminate();
    }

    pub fn is_alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst)
    }
}

impl fmt::Debug for ProcessControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessControl")
            .field("alive", &self.is_alive())
            .finish()
    }
}

enum WireEvent {
    Line(String),
    Closed(String),
}

/// A real extension backend that runs the extension as a child process.
///
/// The process reads [`HostMessage`] values as newline-delimited JSON on stdin
/// and writes [`ExtensionMessage`] values on stdout. Stderr is discarded so a
/// noisy extension cannot block on a full pipe or corrupt the protocol.
pub struct ProcessBackend {
    shared: Arc<ProcessShared>,
    timeout: Timeout,
    receiver: Receiver<WireEvent>,
}

impl ProcessBackend {
    /// Spawn a process for `spec` and prepare the wire reader.
    pub fn spawn(
        spec: &LaunchSpec,
        timeout: Timeout,
    ) -> Result<(Self, ProcessControl), ExtensionError> {
        let mut command = Command::new(&spec.program);
        command.args(&spec.args);
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        if let Some(working_dir) = &spec.working_dir {
            command.current_dir(working_dir);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = command
            .spawn()
            .map_err(|error| ExtensionError::ExtensionFailure {
                message: format!("cannot start extension process `{}`: {error}", spec.program),
            })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ExtensionError::ExtensionFailure {
                message: format!("extension process `{}` has no stdin pipe", spec.program),
            })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ExtensionError::ExtensionFailure {
                message: format!("extension process `{}` has no stdout pipe", spec.program),
            })?;

        let shared = Arc::new(ProcessShared {
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(Some(stdin)),
            alive: AtomicBool::new(true),
        });
        let receiver = spawn_reader(stdout, Arc::clone(&shared));
        let control = ProcessControl {
            shared: Arc::clone(&shared),
        };
        Ok((
            Self {
                shared,
                timeout,
                receiver,
            },
            control,
        ))
    }

    fn send(&mut self, message: &HostMessage) -> Result<(), ExtensionError> {
        let mut line =
            serde_json::to_string(message).map_err(|error| ExtensionError::ExtensionFailure {
                message: format!("cannot encode extension message: {error}"),
            })?;
        line.push('\n');

        let mut guard = self
            .shared
            .stdin
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(stdin) = guard.as_mut() else {
            self.shared.alive.store(false, Ordering::SeqCst);
            return Err(ExtensionError::ExtensionFailure {
                message: "extension process is not running".into(),
            });
        };
        if let Err(error) = stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()) {
            self.shared.alive.store(false, Ordering::SeqCst);
            return Err(ExtensionError::ExtensionFailure {
                message: format!("cannot write to extension process: {error}"),
            });
        }
        Ok(())
    }

    fn await_message(
        &mut self,
        timeout: Timeout,
        command: &str,
    ) -> Result<ExtensionMessage, ExtensionError> {
        let deadline = Instant::now() + timeout.as_duration();
        loop {
            let now = Instant::now();
            if now >= deadline {
                self.shared.terminate();
                return Err(ExtensionError::Timeout {
                    command: command.to_owned(),
                    timeout_ms: timeout.millis(),
                });
            }
            let remaining = deadline.saturating_duration_since(now);
            match self
                .receiver
                .recv_timeout(remaining.min(Duration::from_millis(10)))
            {
                Ok(WireEvent::Line(line)) => {
                    match serde_json::from_str::<ExtensionMessage>(&line) {
                        Ok(message) => return Ok(message),
                        Err(error) => {
                            self.shared.terminate();
                            return Err(ExtensionError::InvalidResponse {
                                reason: format!("extension sent malformed JSON message: {error}"),
                            });
                        }
                    }
                }
                Ok(WireEvent::Closed(reason)) => {
                    return Err(ExtensionError::ExtensionFailure {
                        message: format!(
                            "extension stopped responding while handling `{command}`: {reason}"
                        ),
                    });
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(ExtensionError::ExtensionFailure {
                        message: format!(
                            "extension output reader stopped while handling `{command}`"
                        ),
                    });
                }
            }
        }
    }
}

impl ExtensionBackend for ProcessBackend {
    fn handshake(
        &mut self,
        request: HandshakeRequest,
    ) -> Result<HandshakeResponse, ExtensionError> {
        self.send(&HostMessage::Handshake { handshake: request })?;
        let message = self.await_message(self.timeout, "handshake")?;
        match message {
            ExtensionMessage::Ready { handshake } => Ok(handshake),
            ExtensionMessage::Failed { error, .. } => Err(error),
            other => Err(ExtensionError::InvalidResponse {
                reason: format!("expected handshake ready reply, got `{}`", other.kind()),
            }),
        }
    }

    fn invoke(&mut self, request: InvokeRequest) -> Result<InvokeOutcome, ExtensionError> {
        let id = request.id;
        let command = request.command.name.clone();
        let timeout = Timeout::from_millis(request.timeout_ms).unwrap_or(self.timeout);
        self.send(&HostMessage::Invoke { request })?;
        let message = self.await_message(timeout, &command)?;
        match message {
            ExtensionMessage::Result {
                id: reply_id,
                outcome,
            } if reply_id == id => Ok(outcome),
            ExtensionMessage::Failed {
                id: reply_id,
                error,
            } if reply_id == id => Err(error),
            ExtensionMessage::Result { id: reply_id, .. } => Err(ExtensionError::InvalidResponse {
                reason: format!("response id {reply_id:?} did not match request id {id:?}"),
            }),
            ExtensionMessage::Failed { id: reply_id, .. } => Err(ExtensionError::InvalidResponse {
                reason: format!("failure id {reply_id:?} did not match request id {id:?}"),
            }),
            ExtensionMessage::Ready { .. } => Err(ExtensionError::InvalidResponse {
                reason: "unexpected handshake reply during invocation".into(),
            }),
        }
    }

    fn shutdown(&mut self) {
        let _ = self.send(&HostMessage::Shutdown);
        let deadline = Instant::now() + self.timeout.as_duration().min(SHUTDOWN_GRACE);
        while Instant::now() < deadline {
            if self.shared.try_wait_exited() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.shared.terminate();
    }
}

impl Drop for ProcessBackend {
    fn drop(&mut self) {
        self.shared.terminate();
    }
}

fn spawn_reader(
    stdout: impl Read + Send + 'static,
    shared: Arc<ProcessShared>,
) -> Receiver<WireEvent> {
    // Keep at most one unread response. Pipe backpressure bounds memory
    // even when an extension writes while the editor has no request pending.
    let (sender, receiver) = mpsc::sync_channel(1);
    let thread_sender = sender.clone();
    let spawn_result = thread::Builder::new()
        .name("rustpad-extension-io".into())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_wire_line(&mut reader, MAX_WIRE_LINE_BYTES) {
                    Ok(Some(bytes)) => match String::from_utf8(bytes) {
                        Ok(line) => {
                            if thread_sender.send(WireEvent::Line(line)).is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            shared.alive.store(false, Ordering::SeqCst);
                            shared.terminate();
                            let _ = thread_sender.send(WireEvent::Closed(format!(
                                "extension sent invalid UTF-8: {error}"
                            )));
                            break;
                        }
                    },
                    Ok(None) => {
                        shared.alive.store(false, Ordering::SeqCst);
                        let _ = thread_sender.send(WireEvent::Closed(
                            "extension closed its output stream".into(),
                        ));
                        break;
                    }
                    Err(error) => {
                        shared.alive.store(false, Ordering::SeqCst);
                        shared.terminate();
                        let _ = thread_sender.send(WireEvent::Closed(error.to_string()));
                        break;
                    }
                }
            }
        });
    if let Err(error) = spawn_result {
        let _ = sender.send(WireEvent::Closed(format!(
            "cannot start extension reader thread: {error}"
        )));
    }
    receiver
}

fn read_wire_line<R: BufRead>(reader: &mut R, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut output = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if output.is_empty() {
                return Ok(None);
            }
            return Ok(Some(output));
        }
        if let Some(newline) = available.iter().position(|byte| *byte == b'\n') {
            if output.len().saturating_add(newline) > max {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("wire message exceeds {max} bytes"),
                ));
            }
            output.extend_from_slice(&available[..newline]);
            reader.consume(newline + 1);
            if output.last() == Some(&b'\r') {
                output.pop();
            }
            return Ok(Some(output));
        }
        if output.len().saturating_add(available.len()) > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("wire message exceeds {max} bytes"),
            ));
        }
        let consumed = available.len();
        output.extend_from_slice(available);
        reader.consume(consumed);
    }
}
