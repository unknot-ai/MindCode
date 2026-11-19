use mindcode_core::{new_id, ActionContext, ActionRequest};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};

/// Once the process is gone, how long to wait for output that its
/// descendants still hold open.
const DRAIN: Duration = Duration::from_secs(2);
/// How long a process may take to die after SIGKILL before we stop waiting.
const KILL_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct ExecConfig {
    /// How long `command` waits in session mode before handing out a session.
    pub default_yield: Duration,
    /// How long `write_stdin` waits for output by default.
    pub default_input_wait: Duration,
    /// Upper bound for any output wait requested by the model.
    pub max_session_wait: Duration,
    /// Time between SIGTERM and SIGKILL.
    pub kill_grace: Duration,
    /// Output kept per session; older output is dropped.
    pub ring_bytes: usize,
    /// One response carries at most this much of the output's tail.
    pub response_bytes: usize,
    pub response_lines: usize,
    /// How long a finished session stays readable.
    pub finished_ttl: Duration,
    pub max_running: usize,
    pub max_running_per_owner: usize,
}

impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            default_yield: Duration::from_secs(10),
            default_input_wait: Duration::from_millis(250),
            max_session_wait: Duration::from_secs(30),
            kill_grace: Duration::from_secs(2),
            ring_bytes: 1024 * 1024,
            response_bytes: 50 * 1024,
            response_lines: 2_000,
            finished_ttl: Duration::from_secs(600),
            max_running: 16,
            max_running_per_owner: 8,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ExecError {
    /// Stable code such as `session_not_found`.
    pub code: &'static str,
    pub message: String,
}

fn error(code: &'static str, message: impl Into<String>) -> ExecError {
    ExecError {
        code,
        message: message.into(),
    }
}

pub(crate) enum Wait {
    /// Until the process has finished.
    Completion,
    /// Until there is new output; `None` uses the default for the operation.
    Output(Option<Duration>),
}

pub(crate) struct CommandRequest<'a> {
    pub command: &'a str,
    pub cwd: &'a Path,
    /// The complete environment of the process.
    pub env: Vec<(String, String)>,
    pub tty: bool,
    pub wait: Wait,
    pub process_timeout: Option<Duration>,
    pub source: Option<ProcessSource>,
}

#[derive(Clone, Debug)]
pub struct ProcessSource {
    pub context: ActionContext,
    pub action: ActionRequest,
}

#[derive(Clone, Debug)]
pub struct ProcessUpdate {
    pub source: ProcessSource,
    pub result: Value,
    pub finished: bool,
    pub detached: bool,
}

#[derive(Debug)]
pub(crate) struct Reply {
    pub result: Value,
    pub exit_code: Option<i32>,
    /// Nothing new was learned: still running and no output.
    pub silent: bool,
}

struct Exit {
    code: Option<i32>,
    signal: Option<i32>,
    at: Instant,
}

struct Shared {
    ring: VecDeque<u8>,
    /// Stream offset of the first byte in `ring`.
    ring_start: u64,
    written: u64,
    /// Where the next read without an explicit cursor starts.
    cursor: u64,
    /// Reader threads that have not seen end of output yet.
    readers: usize,
    exit: Option<Exit>,
    /// Once observed gone, a process group is never signalled again.
    group_gone: bool,
    stdin: Option<File>,
    /// Why we terminated the process, if we did.
    reason: Option<&'static str>,
}

struct Session {
    id: String,
    owner: String,
    tty: bool,
    detached: AtomicBool,
    returned: AtomicBool,
    /// Also the process group id: the process leads its own session.
    pid: i32,
    started: Instant,
    ring_bytes: usize,
    shared: Mutex<Shared>,
    changed: Notify,
}

fn finished(shared: &Shared) -> bool {
    shared
        .exit
        .as_ref()
        .is_some_and(|exit| shared.readers == 0 || exit.at.elapsed() >= DRAIN)
}

impl Session {
    fn append(&self, data: &[u8]) {
        let mut shared = self.shared.lock().unwrap();
        shared.ring.extend(data);
        shared.written += data.len() as u64;
        let excess = shared.ring.len().saturating_sub(self.ring_bytes);
        shared.ring.drain(..excess);
        shared.ring_start += excess as u64;
        drop(shared);
        self.changed.notify_waiters();
    }

    fn read_output(self: Arc<Self>, mut source: File) {
        let mut buffer = [0u8; 8192];
        loop {
            match source.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => self.append(&buffer[..count]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                // A PTY reports the end of output as an error.
                Err(_) => break,
            }
        }
        self.shared.lock().unwrap().readers -= 1;
        self.changed.notify_waiters();
    }

    fn reap(self: Arc<Self>, mut child: Child) {
        let status = child.wait().ok();
        let mut shared = self.shared.lock().unwrap();
        shared.exit = Some(Exit {
            code: status.and_then(|status| status.code()),
            signal: status.and_then(|status| status.signal()),
            at: Instant::now(),
        });
        self.group_alive(&mut shared);
        drop(shared);
        self.changed.notify_waiters();
    }

    fn group_alive(&self, shared: &mut Shared) -> bool {
        if !shared.group_gone {
            // SAFETY: signal zero only probes the group created for this command.
            let result = unsafe { libc::killpg(self.pid, 0) };
            shared.group_gone =
                result == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        }
        !shared.group_gone
    }

    fn signal_group(&self, signal: i32) {
        let mut shared = self.shared.lock().unwrap();
        if self.group_alive(&mut shared) {
            shared.reason.get_or_insert("closed");
            // SAFETY: this group still contains processes from our command;
            // its leader may have exited before the remaining descendants.
            unsafe { libc::killpg(self.pid, signal) };
        }
    }

    async fn wait_group(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            {
                let mut shared = self.shared.lock().unwrap();
                if !self.group_alive(&mut shared) && shared.exit.is_some() {
                    return true;
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            // Descendants are reaped by their parent, so they do not notify us.
            tokio::time::sleep(remaining.min(Duration::from_millis(20))).await;
        }
    }

    async fn close_group(&self, grace: Duration) -> Result<(), String> {
        self.signal_group(libc::SIGTERM);
        if self.wait_group(grace).await {
            return Ok(());
        }
        self.signal_group(libc::SIGKILL);
        if self.wait_group(KILL_WAIT).await {
            Ok(())
        } else {
            Err(format!("process group {} did not exit", self.pid))
        }
    }

    /// Signals the whole process group. Does nothing once the process has
    /// been reaped, because its id may already belong to something else.
    fn signal(&self, signal: i32, reason: &'static str) -> bool {
        let mut shared = self.shared.lock().unwrap();
        if shared.exit.is_some() {
            return false;
        }
        shared.reason.get_or_insert(reason);
        // SAFETY: plain syscall; the group id is ours while the leader is unreaped.
        unsafe { libc::killpg(self.pid, signal) };
        true
    }

    /// Waits until `done` holds or `limit` has passed; returns whether it holds.
    async fn wait_until(&self, limit: Option<Duration>, done: impl Fn(&Shared) -> bool) -> bool {
        let deadline = limit.map(|limit| Instant::now() + limit);
        loop {
            let notified = self.changed.notified();
            let wake = {
                let shared = self.shared.lock().unwrap();
                if done(&shared) {
                    return true;
                }
                // The end of draining arrives without a notification.
                match &shared.exit {
                    Some(exit) if shared.readers > 0 => {
                        Some(deadline.map_or(exit.at + DRAIN, |at| at.min(exit.at + DRAIN)))
                    }
                    _ => deadline,
                }
            };
            let now = Instant::now();
            if deadline.is_some_and(|at| now >= at) {
                return false;
            }
            let Some(wake) = wake else {
                notified.await;
                continue;
            };
            let pause = wake
                .saturating_duration_since(now)
                .max(Duration::from_millis(1));
            let _ = tokio::time::timeout(pause, notified).await;
        }
    }

    async fn terminate(&self, signal: i32, grace: Duration, reason: &'static str) {
        if !self.signal(signal, reason) {
            return;
        }
        let gone = |shared: &Shared| shared.exit.is_some();
        if !self.wait_until(Some(grace), gone).await && self.signal(libc::SIGKILL, reason) {
            self.wait_until(Some(KILL_WAIT), gone).await;
        }
    }

    /// Like `terminate`, for callers that cannot wait.
    fn terminate_detached(self: &Arc<Self>, grace: Duration, reason: &'static str) {
        if self.signal(libc::SIGTERM, reason) {
            let session = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(grace);
                session.signal(libc::SIGKILL, reason);
            });
        }
    }
}

/// Kills a process whose first result nobody is waiting for any more.
struct KillOnDrop<'a> {
    session: &'a Arc<Session>,
    grace: Duration,
    armed: bool,
}

impl Drop for KillOnDrop<'_> {
    fn drop(&mut self) {
        self.session.returned.store(true, Ordering::Release);
        self.session.changed.notify_waiters();
        if self.armed {
            self.session.terminate_detached(self.grace, "cancelled");
        }
    }
}

fn open_pty() -> io::Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (0, 0);
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: all pointers refer to live locals; name and termios are optional.
    let status = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty succeeded, so both descriptors are open and owned by us.
    let pair = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [master, slave] {
        // Only the copies installed as stdio may reach the child.
        // SAFETY: plain syscall on a descriptor we own.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok(pair)
}

/// Starts `/bin/sh -c command` as the leader of a new session. Returns the
/// child, the handle that feeds its input and the handles that carry its output.
fn spawn(request: &CommandRequest<'_>) -> io::Result<(Child, File, Vec<File>)> {
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(request.command)
        .current_dir(request.cwd)
        .env_clear()
        .envs(request.env.iter().map(|(name, value)| (name, value)));
    if request.tty {
        let (master, slave) = open_pty()?;
        command
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        // Our copies of the slave must be closed or the master never sees the end.
        drop(command);
        let master = File::from(master);
        Ok((child, master.try_clone()?, vec![master]))
    } else {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: only an async-signal-safe call between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            return Err(io::Error::other("the process has no standard streams"));
        };
        Ok((
            child,
            File::from(OwnedFd::from(stdin)),
            vec![
                File::from(OwnedFd::from(stdout)),
                File::from(OwnedFd::from(stderr)),
            ],
        ))
    }
}

fn strip_ansi(bytes: &[u8]) -> Vec<u8> {
    let mut plain = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != 0x1b {
            plain.push(bytes[index]);
            index += 1;
            continue;
        }
        match bytes.get(index + 1) {
            // CSI: parameters up to a final byte.
            Some(b'[') => {
                index += 2;
                while index < bytes.len() && !(0x40..=0x7e).contains(&bytes[index]) {
                    index += 1;
                }
                index += 1;
            }
            // OSC: up to BEL or ESC \.
            Some(b']') => {
                index += 2;
                while index < bytes.len() {
                    if bytes[index] == 0x07 {
                        index += 1;
                        break;
                    }
                    if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'\\') {
                        index += 2;
                        break;
                    }
                    index += 1;
                }
            }
            // Anything else: optional intermediate bytes, then one final byte.
            _ => {
                index += 1;
                while bytes.get(index).is_some_and(|b| (0x20..=0x2f).contains(b)) {
                    index += 1;
                }
                index += 1;
            }
        }
    }
    plain
}

struct Output {
    text: String,
    /// Stream offset of the first byte of `text`.
    start: u64,
    /// Bytes between the requested cursor and `start` that are not shown.
    omitted: u64,
}

fn signal_name(signal: i32) -> String {
    match signal {
        libc::SIGHUP => "SIGHUP".into(),
        libc::SIGINT => "SIGINT".into(),
        libc::SIGQUIT => "SIGQUIT".into(),
        libc::SIGKILL => "SIGKILL".into(),
        libc::SIGTERM => "SIGTERM".into(),
        other => format!("SIG{other}"),
    }
}

fn signal_number(name: &str) -> Option<i32> {
    match name.trim_start_matches("SIG") {
        "HUP" => Some(libc::SIGHUP),
        "INT" => Some(libc::SIGINT),
        "QUIT" => Some(libc::SIGQUIT),
        "KILL" => Some(libc::SIGKILL),
        "TERM" => Some(libc::SIGTERM),
        _ => None,
    }
}

fn output(config: &ExecConfig, shared: &Shared, from: u64, tty: bool) -> Output {
    let effective = from.max(shared.ring_start);
    let skip = (effective - shared.ring_start) as usize;
    let raw: Vec<u8> = shared.ring.iter().skip(skip).copied().collect();
    let mut start = raw.len().saturating_sub(config.response_bytes);
    let mut lines = 0;
    for index in (start..raw.len().saturating_sub(1)).rev() {
        if raw[index] == b'\n' {
            lines += 1;
            if lines == config.response_lines {
                start = index + 1;
                break;
            }
        }
    }
    let shown = &raw[start..];
    let text = if tty {
        String::from_utf8_lossy(&strip_ansi(shown)).into_owned()
    } else {
        String::from_utf8_lossy(shown).into_owned()
    };
    Output {
        text,
        start: effective + start as u64,
        omitted: effective - from + start as u64,
    }
}

/// Reads output from `cursor`, or from where the previous read without a
/// cursor ended. `listed` says whether the session can still be addressed.
fn reply(
    config: &ExecConfig,
    session: &Session,
    cursor: Option<u64>,
    listed: bool,
) -> Result<Reply, ExecError> {
    let mut shared = session.shared.lock().unwrap();
    let from = cursor.unwrap_or(shared.cursor);
    if from > shared.written {
        return Err(error(
            "invalid_argument",
            format!("cursor must be between 0 and {}", shared.written),
        ));
    }
    let output = output(config, &shared, from, session.tty);
    if cursor.is_none() {
        shared.cursor = shared.written;
    }
    let (state, exit_code, signal, ended) = match &shared.exit {
        None => ("running", None, None, Instant::now()),
        Some(exit) => match exit.signal {
            Some(signal) => ("signaled", exit.code, Some(signal_name(signal)), exit.at),
            None => ("exited", exit.code, None, exit.at),
        },
    };
    let mut result = json!({
        "session_id": listed.then_some(&session.id),
        "state": state,
        "exit_code": exit_code,
        "signal": signal,
        "output": output.text,
        "cursor_end": shared.written,
        // Differs between otherwise identical calls.
        "meta": {
            "pid": session.pid,
            "tty": session.tty,
            "cursor_start": output.start,
            "wall_time_seconds": ended.duration_since(session.started).as_secs_f64(),
        },
    });
    if output.omitted > 0 {
        result["omitted_bytes"] = json!(output.omitted);
    }
    if let Some(reason) = shared.reason {
        result["termination_reason"] = json!(reason);
    }
    Ok(Reply {
        silent: state == "running" && output.text.is_empty(),
        exit_code: exit_code.filter(|_| state == "exited"),
        result,
    })
}

async fn monitor(
    session: Arc<Session>,
    config: ExecConfig,
    source: ProcessSource,
    updates: mpsc::Sender<ProcessUpdate>,
) {
    let mut previous = None;
    loop {
        let notified = session.changed.notified();
        let (written, done) = {
            let shared = session.shared.lock().unwrap();
            (
                shared.written,
                finished(&shared) && session.returned.load(Ordering::Acquire),
            )
        };
        let detached = session.detached.load(Ordering::Relaxed);
        let version = (written, done, detached);
        if previous != Some(version) {
            let result = reply(&config, &session, Some(0), detached || !done)
                .expect("zero output cursor is valid")
                .result;
            if updates
                .send(ProcessUpdate {
                    source: source.clone(),
                    result,
                    finished: done,
                    detached,
                })
                .await
                .is_err()
            {
                return;
            }
            previous = Some(version);
        }
        if done {
            return;
        }
        // Draining inherited pipes has a deadline even when no more bytes arrive.
        let _ = tokio::time::timeout(DRAIN, notified).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Owns every process started through the exec tools.
pub struct ExecManager {
    config: ExecConfig,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    closed: AtomicBool,
    updates: Option<mpsc::Sender<ProcessUpdate>>,
    pub(super) session_environment: Option<SessionEnvironment>,
}

/// The independent main session hosted by this process manager.
#[derive(Debug)]
pub struct SessionEnvironment {
    pub session_id: String,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl ExecManager {
    pub fn new(config: ExecConfig) -> Self {
        Self {
            config,
            sessions: Mutex::default(),
            closed: AtomicBool::new(false),
            updates: None,
            session_environment: None,
        }
    }

    pub fn config(&self) -> &ExecConfig {
        &self.config
    }

    pub fn with_updates(mut self, updates: mpsc::Sender<ProcessUpdate>) -> Self {
        self.updates = Some(updates);
        self
    }

    /// Paths must be absolute so a command's working directory cannot change them.
    pub fn with_session_environment(mut self, environment: SessionEnvironment) -> Self {
        self.session_environment = Some(environment);
        self
    }

    pub fn has_running(&self, owner: &str) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .any(|session| session.owner == owner && !finished(&session.shared.lock().unwrap()))
    }

    /// Terminates every process of one owner, e.g. when its conversation closes.
    pub fn close_owner(&self, owner: &str) {
        self.sessions.lock().unwrap().retain(|_, session| {
            if session.owner == owner {
                session.terminate_detached(self.config.kill_grace, "closed");
            }
            session.owner != owner
        });
    }

    /// Terminates every process.
    pub fn close(&self) {
        let mut sessions = self.sessions.lock().unwrap();
        self.closed.store(true, Ordering::Release);
        for (_, session) in sessions.drain() {
            session.terminate_detached(self.config.kill_grace, "closed");
        }
    }

    /// Refuses new commands and waits for every managed process to be reaped.
    /// All process groups receive SIGTERM together, then SIGKILL if needed.
    pub async fn close_and_wait(&self) -> Result<(), String> {
        let sessions: Vec<_> = {
            let sessions = self.sessions.lock().unwrap();
            self.closed.store(true, Ordering::Release);
            sessions.values().cloned().collect()
        };
        let mut closing = tokio::task::JoinSet::new();
        for session in sessions {
            let grace = self.config.kill_grace;
            closing.spawn(async move { session.close_group(grace).await });
        }
        let mut failure = None;
        while let Some(result) = closing.join_next().await {
            if let Err(error) = result.map_err(|error| error.to_string()).and_then(|r| r) {
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        self.sessions.lock().unwrap().clear();
        Ok(())
    }

    fn owned(&self, owner: &str, session_id: &str) -> Result<Arc<Session>, ExecError> {
        self.sessions
            .lock()
            .unwrap()
            .get(session_id)
            .filter(|session| session.owner == owner)
            .cloned()
            .ok_or_else(|| {
                error(
                    "session_not_found",
                    format!("session {session_id} does not exist"),
                )
            })
    }

    fn admit(
        &self,
        sessions: &mut HashMap<String, Arc<Session>>,
        owner: &str,
    ) -> Result<(), ExecError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(error("session_closed", "the process manager is closed"));
        }
        sessions.retain(|_, session| {
            let mut shared = session.shared.lock().unwrap();
            let expired = shared
                .exit
                .as_ref()
                .is_some_and(|exit| exit.at.elapsed() >= self.config.finished_ttl);
            !expired || session.group_alive(&mut shared)
        });
        let running: Vec<&Arc<Session>> = sessions
            .values()
            .filter(|session| session.shared.lock().unwrap().exit.is_none())
            .collect();
        let own = running.iter().filter(|s| s.owner == owner).count();
        if running.len() >= self.config.max_running || own >= self.config.max_running_per_owner {
            return Err(error(
                "resource_limit",
                "too many processes are running; finish or kill one first",
            ));
        }
        Ok(())
    }

    pub(crate) async fn command(
        &self,
        owner: &str,
        request: CommandRequest<'_>,
    ) -> Result<Reply, ExecError> {
        // Admission, spawning and registration share the shutdown lock.
        let session = {
            let mut sessions = self.sessions.lock().unwrap();
            self.admit(&mut sessions, owner)?;
            let (child, stdin, outputs) =
                spawn(&request).map_err(|e| error("spawn_failed", e.to_string()))?;
            let session = Arc::new(Session {
                id: new_id("exec"),
                owner: owner.to_string(),
                tty: request.tty,
                detached: AtomicBool::new(false),
                returned: AtomicBool::new(false),
                pid: child.id() as i32,
                started: Instant::now(),
                ring_bytes: self.config.ring_bytes,
                shared: Mutex::new(Shared {
                    ring: VecDeque::new(),
                    ring_start: 0,
                    written: 0,
                    cursor: 0,
                    readers: outputs.len(),
                    exit: None,
                    group_gone: false,
                    stdin: Some(stdin),
                    reason: None,
                }),
                changed: Notify::new(),
            });
            for output in outputs {
                let session = session.clone();
                std::thread::spawn(move || session.read_output(output));
            }
            std::thread::spawn({
                let session = session.clone();
                move || session.reap(child)
            });
            sessions.insert(session.id.clone(), session.clone());
            session
        };
        if let (Some(source), Some(updates)) = (request.source, self.updates.clone()) {
            tokio::spawn(monitor(
                session.clone(),
                self.config.clone(),
                source,
                updates,
            ));
        }

        let grace = self.config.kill_grace;
        if let Some(timeout) = request.process_timeout {
            let session = session.clone();
            tokio::spawn(async move {
                if !session
                    .wait_until(Some(timeout), |s| s.exit.is_some())
                    .await
                {
                    session
                        .terminate(libc::SIGTERM, grace, "process_timeout")
                        .await;
                }
            });
        }

        let limit = match request.wait {
            Wait::Completion => None,
            Wait::Output(limit) => Some(
                limit
                    .unwrap_or(self.config.default_yield)
                    .min(self.config.max_session_wait),
            ),
        };
        // Until the caller holds the session id, nobody else can stop the process.
        let mut guard = KillOnDrop {
            session: &session,
            grace,
            armed: true,
        };
        let done = session.wait_until(limit, finished).await;
        if !done {
            session.detached.store(true, Ordering::Relaxed);
            session.changed.notify_waiters();
        }
        guard.armed = false;
        if done {
            // Keep descendants addressable by owner shutdown even when their
            // shell has returned its entire result and closed the output pipes.
            let mut sessions = self.sessions.lock().unwrap();
            if !session.group_alive(&mut session.shared.lock().unwrap()) {
                sessions.remove(&session.id);
            }
        }
        reply(&self.config, &session, None, !done)
    }

    pub(crate) async fn write_stdin(
        &self,
        owner: &str,
        session_id: &str,
        data: &str,
        cursor: Option<u64>,
        limit: Option<Duration>,
    ) -> Result<Reply, ExecError> {
        let session = self.owned(owner, session_id)?;
        let (stdin, before) = {
            let shared = session.shared.lock().unwrap();
            if cursor.is_some_and(|cursor| cursor > shared.written) {
                return Err(error(
                    "invalid_argument",
                    format!("cursor must be between 0 and {}", shared.written),
                ));
            }
            if data.is_empty() {
                (None, cursor.unwrap_or(shared.cursor))
            } else {
                if shared.exit.is_some() {
                    return Err(error("session_exited", "the process has already exited"));
                }
                let Some(stdin) = &shared.stdin else {
                    return Err(error("stdin_closed", "stdin has already been closed"));
                };
                let stdin = stdin
                    .try_clone()
                    .map_err(|e| error("stdin_failed", e.to_string()))?;
                (Some(stdin), shared.written)
            }
        };
        if let Some(mut stdin) = stdin {
            let data = data.as_bytes().to_vec();
            // The process may not be reading; do not stall the runtime on a full pipe.
            tokio::task::spawn_blocking(move || stdin.write_all(&data))
                .await
                .map_err(|e| error("stdin_failed", e.to_string()))?
                .map_err(|e| error("stdin_failed", e.to_string()))?;
        }
        let limit = limit
            .unwrap_or(self.config.default_input_wait)
            .min(self.config.max_session_wait);
        session
            .wait_until(Some(limit), |s| s.written > before || finished(s))
            .await;
        reply(&self.config, &session, cursor, true)
    }

    pub(crate) fn close_stdin(&self, owner: &str, session_id: &str) -> Result<Reply, ExecError> {
        let session = self.owned(owner, session_id)?;
        // Dropping a pipe delivers EOF; a terminal needs the EOF character.
        if let Some(mut stdin) = session.shared.lock().unwrap().stdin.take() {
            if session.tty {
                let _ = stdin.write_all(&[0x04]);
            }
        }
        reply(&self.config, &session, None, true)
    }

    pub(crate) async fn kill(
        &self,
        owner: &str,
        session_id: &str,
        signal: Option<&str>,
        grace: Option<Duration>,
    ) -> Result<Reply, ExecError> {
        let session = self.owned(owner, session_id)?;
        let signal = signal_number(signal.unwrap_or("SIGTERM")).ok_or_else(|| {
            error(
                "invalid_argument",
                "signal must be one of SIGTERM, SIGINT, SIGHUP, SIGQUIT, SIGKILL",
            )
        })?;
        let grace = grace
            .unwrap_or(self.config.kill_grace)
            .min(self.config.max_session_wait);
        session.terminate(signal, grace, "killed").await;
        reply(&self.config, &session, None, true)
    }
}

impl Drop for ExecManager {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn fast() -> ExecConfig {
        ExecConfig {
            kill_grace: Duration::from_millis(200),
            ..ExecConfig::default()
        }
    }

    fn request<'a>(command: &'a str, cwd: &'a Path, wait: Wait) -> CommandRequest<'a> {
        CommandRequest {
            command,
            cwd,
            env: vec![("PATH".into(), std::env::var("PATH").unwrap_or_default())],
            tty: false,
            wait,
            process_timeout: None,
            source: None,
        }
    }

    fn session_id(reply: &Reply) -> String {
        reply.result["session_id"].as_str().unwrap().to_string()
    }

    async fn start(manager: &ExecManager, command: &str, cwd: &Path) -> String {
        let wait = Wait::Output(Some(Duration::from_millis(50)));
        let reply = manager.command("me", request(command, cwd, wait)).await;
        let reply = reply.unwrap();
        assert_eq!(reply.result["state"], "running");
        session_id(&reply)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn completion_returns_output_and_exit_code() {
        let dir = TempDir::new();
        let manager = ExecManager::new(fast());
        let command = "echo out; echo err >&2; pwd; exit 3";
        let reply = manager
            .command("me", request(command, dir.path(), Wait::Completion))
            .await
            .unwrap();
        let result = &reply.result;
        assert_eq!(result["state"], "exited");
        assert_eq!(result["exit_code"], 3);
        assert!(result["session_id"].is_null());
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("out\n") && output.contains("err\n"));
        assert!(output.contains(dir.path().to_str().unwrap()));
        assert_eq!(result["cursor_end"], output.len());
        assert_eq!(reply.exit_code, Some(3));
        assert!(!reply.silent);
        assert!(manager.sessions.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn environment_is_exactly_what_was_requested() {
        let dir = TempDir::new();
        let manager = ExecManager::new(fast());
        let mut request = request(
            "echo ${CARGO_MANIFEST_DIR:-unset} $GREETING",
            dir.path(),
            Wait::Completion,
        );
        request.env.push(("GREETING".into(), "hello".into()));
        let reply = manager.command("me", request).await.unwrap();
        assert_eq!(reply.result["output"], "unset hello\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_take_input_and_report_incremental_output() {
        let dir = TempDir::new();
        let manager = ExecManager::new(fast());
        let id = start(&manager, "cat", dir.path()).await;

        let session = manager.owned("me", &id).unwrap();
        let idle = reply(&manager.config, &session, None, true).unwrap();
        assert!(idle.silent);
        assert_eq!(idle.result["output"], "");

        let echoed = manager
            .write_stdin("me", &id, "hello\n", None, Some(Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(echoed.result["output"], "hello\n");
        assert_eq!(echoed.result["state"], "running");

        // An explicit cursor replays; the default cursor has advanced.
        let replay = reply(&manager.config, &session, Some(0), true).unwrap();
        assert_eq!(replay.result["output"], "hello\n");
        let beyond = reply(&manager.config, &session, Some(99), true).unwrap_err();
        assert_eq!(beyond.code, "invalid_argument");

        manager.close_stdin("me", &id).unwrap();
        let closed = manager.write_stdin("me", &id, "x", None, None).await;
        assert!(matches!(
            closed.unwrap_err().code,
            "stdin_closed" | "session_exited"
        ));
        assert!(
            session
                .wait_until(Some(Duration::from_secs(5)), finished)
                .await
        );
        let done = reply(&manager.config, &session, None, true).unwrap();
        assert_eq!(done.result["state"], "exited");
        assert_eq!(done.exit_code, Some(0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn output_reads_return_buffered_bytes_immediately_and_wait_for_new_bytes() {
        let dir = TempDir::new();
        let manager = ExecManager::new(fast());
        let id = start(
            &manager,
            "printf 'first\\n'; while [ ! -f emit ]; do sleep 0.01; done; printf 'second\\n'; cat",
            dir.path(),
        )
        .await;
        let session = manager.owned("me", &id).unwrap();
        assert!(
            session
                .wait_until(Some(Duration::from_secs(5)), |s| s.written == 6)
                .await
        );
        manager
            .write_stdin("me", &id, "", None, Some(Duration::ZERO))
            .await
            .unwrap();
        std::fs::write(dir.path().join("emit"), "").unwrap();
        assert!(
            session
                .wait_until(Some(Duration::from_secs(5)), |s| s.written == 13)
                .await
        );
        let read = tokio::time::timeout(
            Duration::from_secs(1),
            manager.write_stdin("me", &id, "", None, Some(Duration::from_secs(5))),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(read.result["output"], "second\n");
        let replay = manager
            .write_stdin("me", &id, "", Some(0), Some(Duration::ZERO))
            .await
            .unwrap();
        assert_eq!(replay.result["output"], "first\nsecond\n");
        let invalid = manager
            .write_stdin("me", &id, "", Some(99), Some(Duration::ZERO))
            .await
            .unwrap_err();
        assert_eq!(invalid.code, "invalid_argument");

        let waiting = manager.write_stdin("me", &id, "", None, Some(Duration::from_secs(5)));
        tokio::pin!(waiting);
        tokio::select! {
            result = &mut waiting => panic!("read did not wait for new output: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        manager
            .write_stdin("me", &id, "third\n", Some(0), Some(Duration::from_secs(5)))
            .await
            .unwrap();
        let read = waiting.await.unwrap();
        assert_eq!(read.result["output"], "third\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_belong_to_their_owner() {
        let dir = TempDir::new();
        let manager = ExecManager::new(fast());
        let id = start(&manager, "sleep 30", dir.path()).await;
        let foreign = manager
            .write_stdin("someone-else", &id, "", None, None)
            .await;
        assert_eq!(foreign.unwrap_err().code, "session_not_found");
        assert_eq!(
            manager
                .kill("me", &id, Some("SIGBOGUS"), None)
                .await
                .unwrap_err()
                .code,
            "invalid_argument"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn kill_takes_down_the_whole_process_group() {
        let dir = TempDir::new();
        let manager = ExecManager::new(fast());
        // The shell ignores SIGTERM, so the group has to be killed.
        let id = start(&manager, "trap '' TERM; sleep 30 & wait", dir.path()).await;
        let started = Instant::now();
        let reply = manager.kill("me", &id, None, None).await.unwrap();
        assert_eq!(reply.result["state"], "signaled");
        assert_eq!(reply.result["signal"], "SIGKILL");
        assert_eq!(reply.result["termination_reason"], "killed");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(reply.exit_code, None);

        let again = manager.kill("me", &id, None, None).await.unwrap();
        assert_eq!(again.result["state"], "signaled");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn process_timeout_terminates_the_command() {
        let dir = TempDir::new();
        let manager = ExecManager::new(fast());
        let mut request = request("sleep 30", dir.path(), Wait::Completion);
        request.process_timeout = Some(Duration::from_millis(100));
        let reply = manager.command("me", request).await.unwrap();
        assert_eq!(reply.result["state"], "signaled");
        assert_eq!(reply.result["signal"], "SIGTERM");
        assert_eq!(reply.result["termination_reason"], "process_timeout");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn abandoned_command_is_killed() {
        let dir = TempDir::new();
        let manager = ExecManager::new(fast());
        let waiting = manager.command("me", request("sleep 30", dir.path(), Wait::Completion));
        assert!(tokio::time::timeout(Duration::from_millis(100), waiting)
            .await
            .is_err());

        let session = manager
            .sessions
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .clone();
        assert!(
            session
                .wait_until(Some(Duration::from_secs(5)), |s| s.exit.is_some())
                .await
        );
        assert_eq!(session.shared.lock().unwrap().reason, Some("cancelled"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn long_output_is_cut_to_its_tail() {
        let dir = TempDir::new();
        let manager = ExecManager::new(ExecConfig {
            ring_bytes: 4_000,
            response_bytes: 1_000,
            response_lines: 5,
            ..fast()
        });
        let reply = manager
            .command("me", request("seq 1 2000", dir.path(), Wait::Completion))
            .await
            .unwrap();
        let result = &reply.result;
        assert_eq!(result["output"], "1996\n1997\n1998\n1999\n2000\n");
        let total = result["cursor_end"].as_u64().unwrap();
        assert_eq!(result["omitted_bytes"], total - 25);
        assert_eq!(result["meta"]["cursor_start"], total - 25);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tty_sessions_get_a_terminal() {
        let dir = TempDir::new();
        let manager = ExecManager::new(fast());
        let mut request = request(
            "test -t 0 && test -t 1 && printf '\\033[31mred\\033[0m\\n'",
            dir.path(),
            Wait::Completion,
        );
        request.tty = true;
        let reply = manager.command("me", request).await.unwrap();
        assert_eq!(reply.result["exit_code"], 0);
        // Colour codes are removed; the terminal turns \n into \r\n.
        assert_eq!(reply.result["output"], "red\r\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn limits_and_owner_cleanup() {
        let dir = TempDir::new();
        let manager = ExecManager::new(ExecConfig {
            max_running_per_owner: 1,
            ..fast()
        });
        let id = start(&manager, "sleep 30", dir.path()).await;
        let wait = Wait::Output(Some(Duration::from_millis(10)));
        let second = manager
            .command("me", request("sleep 30", dir.path(), wait))
            .await;
        assert_eq!(second.err().unwrap().code, "resource_limit");

        let session = manager.owned("me", &id).unwrap();
        manager.close_owner("me");
        assert!(manager.owned("me", &id).is_err());
        assert!(
            session
                .wait_until(Some(Duration::from_secs(5)), |s| s.exit.is_some())
                .await
        );
    }

    #[test]
    fn ansi_sequences_are_removed() {
        let colored = b"\x1b[1;31mred\x1b[0m \x1b]0;title\x07plain\x1b(B";
        assert_eq!(strip_ansi(colored), b"red plain");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_kills_descendants_after_the_group_leader_exits() {
        let dir = TempDir::new();
        let manager = ExecManager::new(fast());
        let id = start(
            &manager,
            "/bin/sh -c 'trap \"\" TERM; echo $$ > child.pid; while :; do sleep 1; done' & wait",
            dir.path(),
        )
        .await;
        let session = manager.owned("me", &id).unwrap();
        let child = dir.path().join("child.pid");
        for _ in 0..100 {
            if child.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pid = std::fs::read_to_string(child)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        manager.close_and_wait().await.unwrap();
        assert!(session.shared.lock().unwrap().exit.is_some());
        // SAFETY: signal zero only probes whether the child is still present.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        let rejected = manager
            .command("me", request("true", dir.path(), Wait::Completion))
            .await;
        assert_eq!(rejected.unwrap_err().code, "session_closed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_tracks_descendants_of_a_command_that_already_returned() {
        let dir = TempDir::new();
        let manager = ExecManager::new(fast());
        let result = manager.command("me", request(
            "/bin/sh -c 'trap \"\" TERM; echo $$ > child.pid; while :; do sleep 1; done' >/dev/null 2>&1 &",
            dir.path(),
            Wait::Completion,
        )).await.unwrap();
        assert_eq!(result.exit_code, Some(0));
        let child = dir.path().join("child.pid");
        for _ in 0..100 {
            if child.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pid = std::fs::read_to_string(child)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        manager.close_and_wait().await.unwrap();
        // SAFETY: signal zero only probes whether the child is still present.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }
}
