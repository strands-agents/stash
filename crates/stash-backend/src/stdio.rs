//! A JSON-RPC 2.0 client of a program that Stash runs as a child process,
//! over the child's stdin and stdout.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::{Child, Command};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;

use crate::config::EnvValue;
use crate::error::BackendError;
use crate::jsonrpc::{self, METHOD_NOT_FOUND, RpcError};
use crate::observe;

/// The variables of the daemon's environment that each local server gets, so
/// that it can find its runtime, its home, and a proxy. A server gets no other
/// variable of the daemon, such as the credentials of another source, unless
/// its config names it in `env`.
const INHERITED: [&str; 14] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "TMPDIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

/// The environment of one start: the inherited variables that the daemon
/// has, then each value of `env`, resolved now. A value of `env` replaces an
/// inherited variable of the same name.
async fn environment(env: &BTreeMap<String, EnvValue>) -> io::Result<Vec<(OsString, OsString)>> {
    let mut variables: Vec<(OsString, OsString)> = INHERITED
        .iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (OsString::from(name), value)))
        .collect();
    for (name, value) in env {
        let value = value
            .resolve()
            .await
            .map_err(|why| io::Error::other(format!("env {name}: {why}")))?;
        variables.push((OsString::from(name), OsString::from(value)));
    }
    Ok(variables)
}

/// One start of a peer.
pub type Starting = Pin<Box<dyn Future<Output = Result<StdioClient, BackendError>> + Send>>;

/// Starts a peer each time that it is called.
pub type Start = Box<dyn Fn() -> Starting + Send + Sync>;

/// Starts `program` with `args` as the peer `name`, with only the inherited
/// variables and `env` in its environment. Each start reads each value of
/// `env` again, so a start can wait for a secret command.
pub fn start(
    name: &str,
    program: &str,
    args: &[String],
    env: &BTreeMap<String, EnvValue>,
) -> Start {
    let peer = Arc::new((
        name.to_string(),
        program.to_string(),
        args.to_vec(),
        env.clone(),
    ));
    Box::new(move || -> Starting {
        let peer = Arc::clone(&peer);
        Box::pin(async move {
            let (name, program, args, env) = &*peer;
            let variables = environment(env).await.map_err(|error| {
                BackendError::unavailable().with_code(format!("could not start {name}: {error}"))
            })?;
            let mut command = Command::new(program);
            command.args(args).env_clear().envs(variables);
            StdioClient::spawn(name, command)
        })
    })
}

const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

const MAX_QUEUE_SIZE: usize = 64;

/// The longest part of a stderr line that one log line holds.
const MAX_LOG_LINE: u64 = 8 * 1024;

const GRACEFUL_TIMEOUT: Duration = Duration::from_secs(2);

/// The notification of a server whose tool list changed.
const TOOLS_LIST_CHANGED: &str = "notifications/tools/list_changed";

/// How the `request` span of a request that fails with `error` ends. A
/// request that never left is `unsent`, so the layer records no point.
fn outcome(error: &RpcError) -> &'static str {
    match error {
        RpcError::NotSent(_) => observe::UNSENT,
        RpcError::Lost(error) | RpcError::Failed(error) => error.outcome(),
        RpcError::Rpc { code, data, .. } => jsonrpc::kind_of(*code, data.as_ref()).label(),
    }
}

/// Ends `span` with how `result` ended.
fn finish<T>(span: &tracing::Span, result: &Result<T, RpcError>) {
    observe::finish(span, result.as_ref().map_or_else(outcome, |_| "ok"));
}

pub struct StdioClient {
    name: String,
    /// To the writer.
    outgoing_msgs: mpsc::Sender<JsonRpcMsg>,
    /// To the reader.
    waiting_requests: mpsc::Sender<WaitingRequest>,
    next_id: AtomicU64,
    /// The reader wakes it at each [`TOOLS_LIST_CHANGED`]. It keeps one
    /// that came while no one waited.
    tools_changed: Arc<Notify>,
    process: Mutex<Option<Process>>,
    /// The writer and the reader. Their abort, after the stop or `Drop` took
    /// `process`, closes the peer's stdin.
    tasks: [AbortOnDropHandle<()>; 2],
}

struct JsonRpcMsg {
    line: Vec<u8>,
    written: Option<oneshot::Sender<bool>>,
}

struct WaitingRequest {
    id: u64,
    max_bytes: usize,
    reply: oneshot::Sender<RequestResult>,
}

/// What the reader gives a waiting request.
enum RequestResult {
    /// The response: its `result`, or why it is not one.
    Response(Result<Value, RpcError>),
    /// The connection ended before the response came.
    Closed(Closed),
}

#[derive(Clone, Copy)]
enum Closed {
    /// The peer closed its stdout: it exited.
    Exited,
    /// The peer sent a line longer than [`MAX_MESSAGE_BYTES`].
    TooLong,
}

struct Process {
    child: Child,
    /// `None` after the group is killed.
    group: Option<Pid>,
    stderr: AbortOnDropHandle<usize>,
}

impl Process {
    /// Stops the peer as the MCP spec says that a client stops a server: its
    /// stdin is closed, so it can exit by itself; then `SIGTERM`; then
    /// `SIGKILL`. The kill also ends each process that the peer started, such
    /// as the server that `npx` runs.
    async fn stop(mut self) {
        if tokio::time::timeout(GRACEFUL_TIMEOUT, self.child.wait())
            .await
            .is_err()
        {
            if let Some(group) = self.group {
                let _ = kill_process_group(group, Signal::TERM);
            }
            let _ = tokio::time::timeout(GRACEFUL_TIMEOUT, self.child.wait()).await;
        }
        // Right after the wait, so that the pid cannot yet belong to another
        // process.
        if let Some(group) = self.group.take() {
            let _ = kill_process_group(group, Signal::KILL);
        }
        // The last lines of stderr, such as why the peer failed.
        let _ = tokio::time::timeout(GRACEFUL_TIMEOUT, &mut self.stderr).await;
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // The group can already be gone, and then there is nothing to kill.
        if let Some(group) = self.group.take() {
            let _ = kill_process_group(group, Signal::KILL);
        }
    }
}

impl Drop for StdioClient {
    fn drop(&mut self) {
        // The one task that outlives the client. `Process::stop` ends within
        // three times `GRACEFUL_TIMEOUT`, and if the runtime ends first, the drop of the
        // process kills it. With no runtime, the process drops here.
        let process = self
            .process
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(process) = process.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(process.stop());
        }
    }
}

impl StdioClient {
    /// Starts `command` as the peer `name`, in a process group of its own. The
    /// child's stderr goes to the daemon log. Call it in a Tokio runtime.
    pub fn spawn(name: &str, mut command: Command) -> Result<Self, BackendError> {
        let failed = |why: &dyn std::fmt::Display| {
            BackendError::unavailable().with_code(format!("could not start {name}: {why}"))
        };

        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0)
            .spawn()
            .map_err(|error| failed(&error))?;
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .ok_or_else(|| failed(&"the child has no pid"))?;

        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(failed(&"the child has no pipe"));
        };

        let logged = tokio::spawn(log_lines(name.to_string(), BufReader::new(stderr)));

        let mut client = StdioClient::over(name, stdout, stdin);
        client.process = Mutex::new(Some(Process {
            child,
            group: Some(group),
            stderr: AbortOnDropHandle::new(logged),
        }));
        Ok(client)
    }

    /// A peer over `reader` and `writer`, such as the pipes of a test.
    fn over(
        name: &str,
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        let (lines, outgoing) = mpsc::channel(MAX_QUEUE_SIZE);
        let (waiters, registered) = mpsc::channel(MAX_QUEUE_SIZE);
        let tools_changed = Arc::new(Notify::new());
        let writer = tokio::spawn(write_lines(writer, outgoing));
        let reader = tokio::spawn(read_lines(
            BufReader::new(reader),
            registered,
            lines.clone(),
            Arc::clone(&tools_changed),
        ));
        StdioClient {
            name: name.to_string(),
            outgoing_msgs: lines,
            waiting_requests: waiters,
            next_id: AtomicU64::new(1),
            tools_changed,
            process: Mutex::new(None),
            tasks: [writer, reader].map(AbortOnDropHandle::new),
        }
    }

    /// Stops the peer as `Process::stop` says, and waits for it to end.
    pub async fn stop(&self) {
        let process = self
            .process
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        for task in &self.tasks {
            task.abort();
        }
        if let Some(process) = process {
            process.stop().await;
        }
    }

    /// Whether the peer sends `notifications/tools/list_changed` within
    /// `quiet`, or sent one since the last call. When nothing comes, the peer
    /// keeps running.
    pub async fn tools_changed_within(&self, quiet: Duration) -> bool {
        tokio::time::timeout(quiet, self.tools_changed.notified())
            .await
            .is_ok()
    }

    /// The writer or the reader has ended: the peer exited, or sent a line
    /// that ended the connection. Each later request is `NotSent`.
    pub fn is_closed(&self) -> bool {
        self.outgoing_msgs.is_closed() || self.waiting_requests.is_closed()
    }

    /// Sends a request, and returns the `result` of its response. Lines that
    /// are not that response, such as a log line or a notice, are skipped.
    ///
    /// A request that did not reach the peer is `NotSent`, so it can go to a
    /// new one. A request that reached it before it exited is `Lost`, because
    /// the peer may have run it. A response longer than `max_bytes`, or no
    /// response within `timeout`, is `Failed`. An `error` response is `Rpc`.
    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let not_sent = || RpcError::NotSent(self.not_running());
        let exchange = async {
            let (reply, answer) = oneshot::channel();
            // Before the line goes, so that the reader knows the id when the
            // answer comes.
            let waiter = WaitingRequest {
                id,
                max_bytes,
                reply,
            };
            self.waiting_requests
                .send(waiter)
                .await
                .map_err(|_| not_sent())?;
            let (written, was_written) = oneshot::channel();
            let line = JsonRpcMsg {
                line: to_line(&jsonrpc::message(Some(id), method, params)),
                written: Some(written),
            };
            self.outgoing_msgs
                .send(line)
                .await
                .map_err(|_| not_sent())?;
            let closed = match answer.await {
                Ok(RequestResult::Response(response)) => return response,
                Ok(RequestResult::Closed(closed)) => closed,
                Err(_) => Closed::Exited,
            };
            // Only a line that the writer wrote can have run. A line that it
            // dropped unwritten is `false` too.
            let ran = was_written.await.unwrap_or(false);
            Err(match (ran, closed) {
                (false, _) => not_sent(),
                (true, Closed::Exited) => RpcError::Lost(
                    BackendError::unavailable().with_code(format!("{} exited", self.name)),
                ),
                (true, Closed::TooLong) => RpcError::Failed(BackendError::malformed(format!(
                    "{} sent a message larger than {MAX_MESSAGE_BYTES} bytes",
                    self.name
                ))),
            })
        };
        // The span covers the wait for the queue and for the write: a write
        // that stalls may have put bytes on the pipe, and its wait is part of
        // the time.
        let span = observe::request_span();
        let answered = tokio::time::timeout(timeout, exchange)
            .instrument(span.clone())
            .await
            .unwrap_or_else(|_| {
                Err(RpcError::Failed(BackendError::timeout().with_code(
                    format!(
                        "{} did not answer within {} s",
                        self.name,
                        timeout.as_secs()
                    ),
                )))
            });
        finish(&span, &answered);
        answered
    }

    /// Sends a notification, which has no response.
    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), RpcError> {
        let not_sent = || RpcError::NotSent(self.not_running());
        if self.is_closed() {
            return Err(not_sent());
        }
        let line = JsonRpcMsg {
            line: to_line(&jsonrpc::message(None, method, params)),
            written: None,
        };
        let span = observe::request_span();
        let sent = self
            .outgoing_msgs
            .send(line)
            .instrument(span.clone())
            .await
            .map_err(|_| not_sent());
        finish(&span, &sent);
        sent
    }

    fn not_running(&self) -> BackendError {
        BackendError::unavailable().with_code(format!("{} is not running", self.name))
    }
}

fn to_line(message: &Value) -> Vec<u8> {
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    line
}

/// Writes each line whole, in order, until a write fails. Then it drops its
/// queue, so each line that waits in it, and each later one, is not written.
async fn write_lines(mut writer: impl AsyncWrite + Unpin, mut lines: mpsc::Receiver<JsonRpcMsg>) {
    while let Some(JsonRpcMsg { line, written }) = lines.recv().await {
        let write = async {
            writer.write_all(&line).await?;
            writer.flush().await
        };
        // A failed write is a closed pipe, so the peer cannot read a whole line.
        let wrote = write.await.is_ok();
        if let Some(written) = written {
            let _ = written.send(wrote);
        }
        if !wrote {
            return;
        }
    }
}

/// Reads each line, and gives each response to the request with its id, until
/// the peer closes its stdout or sends a line that is too long. Then it tells
/// each waiting request. A request from the peer gets "method not found", so
/// that the peer does not wait forever. A [`TOOLS_LIST_CHANGED`] wakes
/// `tools_changed`.
async fn read_lines(
    mut reader: impl AsyncBufRead + Unpin,
    mut waiters: mpsc::Receiver<WaitingRequest>,
    lines: mpsc::Sender<JsonRpcMsg>,
    tools_changed: Arc<Notify>,
) {
    let mut waiting: HashMap<u64, WaitingRequest> = HashMap::new();
    let mut line = Vec::new();
    let closed = loop {
        let room = (MAX_MESSAGE_BYTES + 1).saturating_sub(line.len());
        let mut limited = (&mut reader).take(u64::try_from(room).unwrap_or(u64::MAX));
        tokio::select! {
            // Registrations first, so that the map is current. A request can
            // still register after this poll and before the read in it, so a
            // response also takes each registration that waits.
            biased;
            Some(waiter) = waiters.recv() => {
                // The requests that ended without an answer, such as by a
                // timeout.
                waiting.retain(|_, waiter| !waiter.reply.is_closed());
                waiting.insert(waiter.id, waiter);
            }
            // Cancel-safe: the part of a line that it read stays in `line`.
            read = limited.read_until(b'\n', &mut line) => {
                match read {
                    Ok(0) | Err(_) => break Closed::Exited,
                    Ok(_) if line.len() > MAX_MESSAGE_BYTES && line.last() != Some(&b'\n') => {
                        break Closed::TooLong;
                    }
                    Ok(_) => {}
                }
                if let Ok(message) = serde_json::from_slice::<Value>(&line) {
                    let size = line.strip_suffix(b"\n").unwrap_or(&line).len();
                    let id = message.get("id").cloned();
                    let method = message.get("method").and_then(Value::as_str);
                    let is_response = message.get("result").is_some() || message.get("error").is_some();
                    match (id, method) {
                        (Some(id), Some(method)) => {
                            let refusal = json!({ "jsonrpc": "2.0", "id": id, "error": {
                                "code": METHOD_NOT_FOUND,
                                "message": format!("Stash does not serve {method}"),
                            } });
                            // Never wait here: the writer can wait for a peer that
                            // waits for this reader. A peer that floods requests
                            // loses some refusals.
                            let _ = lines.try_send(JsonRpcMsg { line: to_line(&refusal), written: None });
                        }
                        (Some(id), None) if is_response => {
                            // A request registers before its line goes, so
                            // its waiter is in the channel by now.
                            while let Ok(waiter) = waiters.try_recv() {
                                waiting.insert(waiter.id, waiter);
                            }
                            if let Some(waiter) = id.as_u64().and_then(|id| waiting.remove(&id)) {
                                let answer = response(message, size, waiter.max_bytes);
                                // The request can have stopped waiting.
                                let _ = waiter.reply.send(RequestResult::Response(answer));
                            }
                        }
                        (None, Some(TOOLS_LIST_CHANGED)) => tools_changed.notify_one(),
                        // A notice, or a line that answers nothing.
                        _ => {}
                    }
                }
                line.clear();
            }
        }
    };
    for waiter in waiting.into_values() {
        let _ = waiter.reply.send(RequestResult::Closed(closed));
    }
}

/// The `result` of a response of `size` bytes, or why it is not one.
fn response(message: Value, size: usize, max_bytes: usize) -> Result<Value, RpcError> {
    if size > max_bytes {
        return Err(RpcError::Failed(BackendError::malformed(format!(
            "the answer is larger than {max_bytes} bytes"
        ))));
    }
    jsonrpc::result(message)
}

/// Each line of the child's stderr, in the daemon log, until the child closes
/// it; returns how many it logged.
async fn log_lines(name: String, mut stderr: impl AsyncBufRead + Unpin) -> usize {
    let mut logged = 0;
    loop {
        let mut line = Vec::new();
        match (&mut stderr)
            .take(MAX_LOG_LINE)
            .read_until(b'\n', &mut line)
            .await
        {
            Ok(0) | Err(_) => return logged,
            Ok(_) => {
                tracing::info!("{name}: {}", String::from_utf8_lossy(&line).trim_end());
                logged += 1;
            }
        }
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod fake {
    //! An in-memory peer that answers from a script, so that a test needs no
    //! process.

    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex as StdMutex, PoisonError};

    use super::*;

    /// What the peer does with one message.
    pub enum Reply {
        /// Write these lines, in order.
        Lines(Vec<String>),
        /// Close the pipes: the peer exits.
        Exit,
        /// Write these lines, then exit.
        LinesThenExit(Vec<String>),
        /// Write nothing.
        Silence,
        /// Wait, then write these lines.
        After(Duration, Vec<String>),
        /// Write the first lines, wait, then write the others.
        LinesThenAfter(Vec<String>, Duration, Vec<String>),
    }

    /// A peer's answers, given each message and the number of the start that
    /// it belongs to (1, 2, …).
    pub type Script = Arc<dyn Fn(&Value, usize) -> Reply + Send + Sync>;

    /// What the peers of one starter saw.
    #[derive(Clone, Default)]
    pub struct Seen {
        starts: Arc<AtomicUsize>,
        methods: Arc<StdMutex<Vec<String>>>,
    }

    impl Seen {
        pub fn starts(&self) -> usize {
            self.starts.load(Ordering::SeqCst)
        }

        /// The method of each message, in the order that the peers read them.
        pub fn methods(&self) -> Vec<String> {
            self.methods
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
    }

    /// A function that starts a new peer that answers with `script` each time
    /// that it is called, as the start of a process does.
    pub fn starter(
        script: Script,
    ) -> (
        impl Fn() -> Result<StdioClient, BackendError> + Send + Sync + 'static,
        Seen,
    ) {
        let seen = Seen::default();
        let watched = seen.clone();
        let start = move || {
            let number = watched.starts.fetch_add(1, Ordering::SeqCst) + 1;
            let (client_writer, server_reader) = tokio::io::duplex(1 << 22);
            let (server_writer, client_reader) = tokio::io::duplex(1 << 22);
            let (script, methods) = (Arc::clone(&script), Arc::clone(&watched.methods));
            tokio::spawn(serve(script, number, methods, server_reader, server_writer));
            Ok(StdioClient::over(
                "fake-server",
                client_reader,
                client_writer,
            ))
        };
        (start, seen)
    }

    /// `start` as a [`Start`](super::Start).
    pub fn boxed(
        start: impl Fn() -> Result<StdioClient, BackendError> + Send + Sync + 'static,
    ) -> super::Start {
        Box::new(move || -> super::Starting { Box::pin(std::future::ready(start())) })
    }

    async fn serve(
        script: Script,
        number: usize,
        methods: Arc<StdMutex<Vec<String>>>,
        reader: impl AsyncRead + Unpin,
        mut writer: impl AsyncWrite + Unpin,
    ) {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let message: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            let method = message.get("method").and_then(Value::as_str);
            let method = method.unwrap_or_default().to_string();
            methods
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(method);
            let (out, exit) = match script(&message, number) {
                Reply::Lines(out) => (out, false),
                Reply::Exit => (Vec::new(), true),
                Reply::LinesThenExit(out) => (out, true),
                Reply::Silence => (Vec::new(), false),
                Reply::After(delay, out) => {
                    tokio::time::sleep(delay).await;
                    (out, false)
                }
                Reply::LinesThenAfter(first, delay, then) => {
                    for line in first {
                        let _ = writer.write_all(format!("{line}\n").as_bytes()).await;
                    }
                    tokio::time::sleep(delay).await;
                    (then, false)
                }
            };
            for line in out {
                let _ = writer.write_all(format!("{line}\n").as_bytes()).await;
            }
            if exit {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::fake::{Reply, starter};
    use super::*;
    use crate::BackendErrorKind;

    const WAIT: Duration = Duration::from_secs(5);

    fn answer(message: &Value, result: Value) -> String {
        json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }).to_string()
    }

    #[tokio::test]
    async fn the_stderr_drain_reads_past_a_line_that_is_not_utf8_until_the_end() {
        let stderr: &[u8] = b"started\n\xff\xfe broken\nstill read\n";

        let logged = tokio::time::timeout(WAIT, log_lines("server".into(), BufReader::new(stderr)))
            .await
            .expect("the drain ends at the end of the stream");

        assert_eq!(logged, 3, "the line after the broken one is read too");
    }

    /// Starts `sh -c` with `env`, which writes its environment and its working
    /// directory to a file, and returns the lines of that file.
    async fn what_a_server_sees(env: &BTreeMap<String, EnvValue>) -> Vec<String> {
        let file = std::env::temp_dir().join(format!("stash-env-{}", fastrand::u64(..)));
        let script = format!(
            "env > {out}.tmp; echo cwd=$(pwd) >> {out}.tmp; mv {out}.tmp {out}; sleep 300",
            out = file.display()
        );
        let _server = start("sh", "sh", &["-c".into(), script], env)()
            .await
            .unwrap();
        let text = tokio::time::timeout(WAIT, async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&file) {
                    return text;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the server writes what it sees");
        let _ = std::fs::remove_file(&file);
        text.lines().map(str::to_string).collect()
    }

    #[tokio::test]
    async fn a_local_server_gets_only_the_inherited_variables_and_its_own_env() {
        let secret = std::env::temp_dir().join(format!("stash-secret-{}", fastrand::u64(..)));
        std::fs::write(&secret, "ey-from-file\n").unwrap();
        let value = |toml: &str| toml::from_str::<BTreeMap<String, EnvValue>>(toml).unwrap();
        let env = value(&format!(
            "LOG_LEVEL = \"info\"\nCOPIED = {{ from_env = \"PATH\" }}\nTOKEN = {{ file = \"{}\" }}",
            secret.display()
        ));
        assert!(
            std::env::var("CARGO_MANIFEST_DIR").is_ok(),
            "the test needs a variable of its own process that no server may inherit"
        );

        let seen = what_a_server_sees(&env).await;
        let _ = std::fs::remove_file(&secret);

        let path = std::env::var("PATH").unwrap();
        assert!(seen.contains(&"LOG_LEVEL=info".to_string()), "{seen:?}");
        assert!(seen.contains(&format!("COPIED={path}")), "{seen:?}");
        assert!(seen.contains(&"TOKEN=ey-from-file".to_string()), "{seen:?}");
        assert!(seen.contains(&format!("PATH={path}")), "{seen:?}");
        let names: Vec<&str> = seen
            .iter()
            .filter_map(|line| line.split_once('='))
            .map(|(name, _)| name)
            .collect();
        let shell_own = ["PWD", "SHLVL", "_", "OLDPWD", "cwd"];
        let unexpected: Vec<&&str> = names
            .iter()
            .filter(|name| !INHERITED.contains(name) && !shell_own.contains(name))
            .filter(|name| !["LOG_LEVEL", "COPIED", "TOKEN"].contains(name))
            .collect();
        assert!(
            unexpected.is_empty(),
            "the server sees more: {unexpected:?}"
        );
        assert!(!names.contains(&"CARGO_MANIFEST_DIR"));
    }

    #[tokio::test]
    async fn a_file_value_is_read_again_at_each_start_of_the_server() {
        let at = std::env::temp_dir().join(format!("stash-restart-{}", fastrand::u64(..)));
        let (secret, out) = (at.with_extension("secret"), at.with_extension("out"));
        std::fs::write(&secret, "ey-first").unwrap();
        let env = toml::from_str::<BTreeMap<String, EnvValue>>(&format!(
            "TOKEN = {{ file = \"{}\" }}",
            secret.display()
        ))
        .unwrap();
        let args = [
            "-c".to_string(),
            format!("echo $TOKEN > {}; sleep 300", out.display()),
        ];
        let start = start("sh", "sh", &args, &env);
        let seen = || async {
            tokio::time::timeout(WAIT, async {
                loop {
                    if let Ok(text) = std::fs::read_to_string(&out)
                        && !text.is_empty()
                    {
                        let _ = std::fs::remove_file(&out);
                        return text.trim().to_string();
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the server writes its token")
        };

        let _first = start().await.unwrap();
        assert_eq!(seen().await, "ey-first");
        std::fs::write(&secret, "ey-second").unwrap();
        let _second = start().await.unwrap();
        assert_eq!(seen().await, "ey-second");
        let _ = std::fs::remove_file(&secret);
    }

    #[tokio::test]
    async fn a_value_of_env_replaces_the_inherited_variable_of_the_same_name() {
        let env =
            toml::from_str::<BTreeMap<String, EnvValue>>("HOME = \"/srv/server-home\"").unwrap();

        let seen = what_a_server_sees(&env).await;

        let homes: Vec<&String> = seen
            .iter()
            .filter(|line| line.starts_with("HOME="))
            .collect();
        assert_eq!(homes, ["HOME=/srv/server-home"]);
    }

    #[tokio::test]
    async fn a_local_server_runs_in_the_working_directory_of_the_daemon() {
        let seen = what_a_server_sees(&BTreeMap::new()).await;
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert!(
            seen.contains(&format!("cwd={}", here.display())),
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn a_value_that_cannot_be_resolved_fails_the_start_and_names_the_variable() {
        let env = toml::from_str::<BTreeMap<String, EnvValue>>(
            "TOKEN = { from_env = \"STASH_TEST_NEVER_SET\" }",
        )
        .unwrap();

        let Err(failed) = start("sh", "sh", &["-c".into(), "sleep 300".into()], &env)().await
        else {
            panic!("the variable is never set");
        };

        let failed = failed.to_string();
        assert!(failed.contains("env TOKEN"), "{failed}");
        assert!(failed.contains("STASH_TEST_NEVER_SET"), "{failed}");
    }

    /// The outcome of each `request` span that closed, in order.
    fn outcomes(spans: &crate::spans::SpanLog) -> Vec<Option<String>> {
        spans
            .take_named("request")
            .iter()
            .map(|span| span.field("stash.outcome").map(str::to_owned))
            .collect()
    }

    #[tokio::test]
    async fn an_answered_message_is_one_request_span_with_the_outcome_ok() {
        let (spans, _guard) = crate::spans::capture();
        let (start, _) = starter(Arc::new(|message, _| {
            Reply::Lines(vec![answer(message, json!({}))])
        }));

        start()
            .unwrap()
            .request("tools/call", None, usize::MAX, WAIT)
            .await
            .unwrap();

        assert_eq!(outcomes(&spans), [Some("ok".to_owned())]);
    }

    #[tokio::test]
    async fn a_server_that_exits_is_an_unavailable_request_and_one_that_is_silent_a_timeout() {
        let (spans, _guard) = crate::spans::capture();
        let (gone, _) = starter(Arc::new(|_, _| Reply::Exit));
        let (silent, _) = starter(Arc::new(|_, _| Reply::Silence));

        let lost = gone()
            .unwrap()
            .request("tools/call", None, usize::MAX, WAIT)
            .await;
        let timed_out = silent()
            .unwrap()
            .request("tools/call", None, usize::MAX, Duration::from_millis(50))
            .await;

        assert!(matches!(lost, Err(RpcError::Lost(_))), "{lost:?}");
        assert!(
            matches!(timed_out, Err(RpcError::Failed(_))),
            "{timed_out:?}"
        );
        assert_eq!(
            outcomes(&spans),
            [Some("unavailable".to_owned()), Some("timeout".to_owned())]
        );
    }

    #[tokio::test]
    async fn a_message_that_cannot_be_written_ends_its_span_as_unsent() {
        let (spans, _guard) = crate::spans::capture();
        let (start, _) = starter(Arc::new(|_, _| Reply::Exit));
        let peer = start().unwrap();
        peer.notify("notifications/initialized", None)
            .await
            .unwrap();
        // The server has gone, and the next request meets a closed connection.
        tokio::time::timeout(WAIT, async {
            while !peer.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the client sees the server exit");

        let error = peer
            .request("tools/call", None, usize::MAX, WAIT)
            .await
            .unwrap_err();

        assert!(matches!(error, RpcError::NotSent(_)), "{error:?}");
        assert_eq!(
            outcomes(&spans),
            [Some("ok".to_owned()), Some("unsent".to_owned())],
            "the notification left; the request that did not ends as unsent, which records no point"
        );
    }

    #[tokio::test]
    async fn a_write_that_stalls_may_have_reached_the_server_and_counts_as_a_timeout() {
        let (spans, _guard) = crate::spans::capture();
        // A pipe of 8 bytes that nobody reads: the write of a longer line waits.
        let (writer, _unread) = tokio::io::duplex(8);
        let (_silent, reader) = tokio::io::duplex(8);
        let peer = StdioClient::over("stalled", reader, writer);

        let error = peer
            .request(
                "tools/call",
                Some(json!("x".repeat(64))),
                usize::MAX,
                Duration::from_millis(200),
            )
            .await
            .unwrap_err();

        assert!(matches!(error, RpcError::Failed(_)), "{error:?}");
        let requests = spans.take_named("request");
        let [request] = requests.as_slice() else {
            panic!("one request, got {}", requests.len());
        };
        assert_eq!(request.field("stash.outcome"), Some("timeout"));
        // The real clock is used, because the layer measures with `std::time::Instant`,
        // which a paused tokio clock does not move.
        assert!(
            request.elapsed >= Duration::from_millis(150),
            "the wait of the write is in the time: {:?}",
            request.elapsed
        );
    }

    #[tokio::test]
    async fn a_request_whose_future_is_dropped_closes_its_span_with_no_outcome() {
        let (spans, _guard) = crate::spans::capture();
        let (start, _) = starter(Arc::new(|_, _| Reply::Silence));
        let peer = start().unwrap();

        let _ = tokio::time::timeout(
            Duration::from_millis(50),
            peer.request("tools/call", None, usize::MAX, WAIT),
        )
        .await;

        assert_eq!(outcomes(&spans), [None]);
    }

    /// A stdout whose first read registers `waiter`, as a request on another
    /// thread can do between two polls of the reader, and gives its answer in
    /// the same read. Each later read waits for ever.
    struct RegistersThenAnswers {
        register: Option<(mpsc::Sender<WaitingRequest>, WaitingRequest)>,
        answer: Vec<u8>,
    }

    impl AsyncRead for RegistersThenAnswers {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let Some((waiters, waiter)) = self.register.take() else {
                return std::task::Poll::Pending;
            };
            let _ = waiters.try_send(waiter);
            buf.put_slice(&self.answer);
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_read_before_the_reader_took_its_registration_still_reaches_its_request() {
        let (waiters, registered) = mpsc::channel(MAX_QUEUE_SIZE);
        let (lines, _outgoing) = mpsc::channel(MAX_QUEUE_SIZE);
        let (reply, answer) = oneshot::channel();
        let waiter = WaitingRequest {
            id: 1,
            max_bytes: usize::MAX,
            reply,
        };
        let line = json!({ "jsonrpc": "2.0", "id": 1, "result": "ok" });
        let stdout = RegistersThenAnswers {
            register: Some((waiters.clone(), waiter)),
            answer: to_line(&line),
        };
        let _reader = AbortOnDropHandle::new(tokio::spawn(read_lines(
            BufReader::new(stdout),
            registered,
            lines,
            Arc::new(Notify::new()),
        )));

        let answered = tokio::time::timeout(WAIT, answer)
            .await
            .expect("the answer reaches its request");

        let Ok(RequestResult::Response(Ok(result))) = answered else {
            panic!("expected the response");
        };
        assert_eq!(result, "ok");
    }

    #[tokio::test(start_paused = true)]
    async fn two_requests_wait_at_once_and_each_gets_its_own_answer() {
        // The peer answers only after it read both requests, and the second
        // one first, so a client that waits for one answer at a time fails.
        let (start, _) = starter(Arc::new(|message, _| match message["method"].as_str() {
            Some("fast") => Reply::Lines(vec![
                answer(message, json!("fast")),
                json!({ "jsonrpc": "2.0", "id": 1, "result": "slow" }).to_string(),
            ]),
            _ => Reply::Silence,
        }));
        let peer = start().unwrap();

        let (slow, fast) = tokio::join!(
            peer.request("slow", None, usize::MAX, Duration::from_secs(30)),
            async {
                // The slow request goes first, so it has id 1.
                tokio::time::sleep(Duration::from_millis(1)).await;
                peer.request("fast", None, usize::MAX, Duration::from_secs(30))
                    .await
            },
        );

        assert_eq!(slow.unwrap(), "slow");
        assert_eq!(fast.unwrap(), "fast");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_requests_at_once_each_get_their_own_answer_however_fast_it_comes() {
        let (start, _) = starter(Arc::new(|message, _| {
            Reply::Lines(vec![answer(message, message["params"].clone())])
        }));
        let peer = Arc::new(start().unwrap());

        let mut calls = tokio::task::JoinSet::new();
        for n in 0..200 {
            let peer = Arc::clone(&peer);
            calls.spawn(async move {
                let answered = peer.request("echo", Some(json!(n)), usize::MAX, WAIT).await;
                (n, answered.unwrap())
            });
        }

        while let Some(call) = calls.join_next().await {
            let (n, answered) = call.unwrap();
            assert_eq!(answered, json!(n));
        }
    }

    #[tokio::test]
    async fn an_answer_is_found_among_notices_log_lines_and_other_ids() {
        let (start, _) = starter(Arc::new(|message, _| match message["method"].as_str() {
            Some("call") => Reply::Lines(vec![
                json!({ "jsonrpc": "2.0", "method": "notice" }).to_string(),
                "a log line that is not JSON".to_string(),
                json!({ "jsonrpc": "2.0", "id": 999, "result": {} }).to_string(),
                json!({ "jsonrpc": "2.0", "id": message["id"], "method": "ping" }).to_string(),
                answer(message, json!("mine")),
            ]),
            _ => Reply::Silence,
        }));

        let answered = start()
            .unwrap()
            .request("call", Some(json!({ "x": 1 })), usize::MAX, WAIT)
            .await
            .unwrap();

        assert_eq!(answered, "mine");
    }

    #[tokio::test]
    async fn a_request_that_its_caller_drops_leaves_the_peer_usable() {
        let (start, seen) = starter(Arc::new(|message, _| match message["method"].as_str() {
            Some("hang") => Reply::Silence,
            _ => Reply::Lines(vec![answer(message, json!("ok"))]),
        }));
        let peer = start().unwrap();

        let dropped = tokio::time::timeout(
            Duration::from_millis(50),
            peer.request("hang", None, usize::MAX, WAIT),
        )
        .await;
        assert!(dropped.is_err(), "the caller gave up before an answer");

        let next = peer.request("next", None, usize::MAX, WAIT).await.unwrap();
        assert_eq!(next, "ok");
        assert_eq!(seen.starts(), 1);
    }

    #[tokio::test]
    async fn a_request_to_a_peer_that_exits_after_it_is_lost_and_the_next_is_not_sent() {
        let (start, _) = starter(Arc::new(|_, _| Reply::Exit));
        let peer = start().unwrap();

        let lost = peer.request("run", None, usize::MAX, WAIT).await;
        assert!(matches!(lost, Err(RpcError::Lost(_))), "{lost:?}");
        let next = peer.request("run", None, usize::MAX, WAIT).await;
        assert!(matches!(next, Err(RpcError::NotSent(_))), "{next:?}");
        assert!(peer.is_closed());
    }

    #[tokio::test]
    async fn an_answer_over_the_requests_cap_is_malformed_and_the_peer_keeps_serving() {
        let (start, _) = starter(Arc::new(|message, _| {
            let text = match message["method"].as_str() {
                Some("big") => "x".repeat(100),
                _ => String::new(),
            };
            Reply::Lines(vec![answer(message, json!(text))])
        }));
        let peer = start().unwrap();

        let big = peer.request("big", None, 50, WAIT).await;
        let Err(RpcError::Failed(error)) = big else {
            panic!("expected a transport failure, got {big:?}");
        };
        assert_eq!(error.kind, BackendErrorKind::Malformed);
        assert!(peer.request("small", None, 50, WAIT).await.is_ok());
    }

    #[tokio::test]
    async fn a_line_longer_than_any_message_closes_the_connection() {
        let (reader, mut peer_writer) = tokio::io::duplex(1 << 16);
        let (writer, _peer_reader) = tokio::io::duplex(1 << 16);
        let peer = StdioClient::over("long-peer", reader, writer);
        tokio::spawn(async move {
            let chunk = vec![b'x'; 1 << 20];
            for _ in 0..=MAX_MESSAGE_BYTES / chunk.len() {
                if peer_writer.write_all(&chunk).await.is_err() {
                    return;
                }
            }
        });

        let failed = peer
            .request("read", None, usize::MAX, Duration::from_secs(60))
            .await;

        let Err(RpcError::Failed(error)) = failed else {
            panic!("expected a transport failure, got {failed:?}");
        };
        assert_eq!(error.kind, BackendErrorKind::Malformed);
        assert!(peer.is_closed());
    }

    #[tokio::test]
    async fn a_program_that_cannot_start_fails_with_its_name() {
        let failed = StdioClient::spawn(
            "/nonexistent/stash-peer",
            Command::new("/nonexistent/stash-peer"),
        );

        let Err(error) = failed else {
            panic!("the program does not exist");
        };
        assert_eq!(error.kind, BackendErrorKind::Unavailable);
        assert!(
            error
                .to_string()
                .contains("could not start /nonexistent/stash-peer"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_spawned_peer_answers_over_its_pipes() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            r#"read line; echo 'not json'; echo '{"jsonrpc":"2.0","id":1,"result":"pong"}'"#,
        ]);
        let peer = StdioClient::spawn("sh", command).unwrap();

        let answered = peer.request("ping", None, usize::MAX, WAIT).await.unwrap();

        assert_eq!(answered, "pong");
    }

    #[tokio::test]
    async fn a_request_from_the_peer_gets_method_not_found_so_that_the_peer_does_not_wait() {
        // The peer answers the call only after the client answers its ping.
        let call = Arc::new(Mutex::new(Value::Null));
        let held = Arc::clone(&call);
        let (start, _) = starter(Arc::new(move |message, _| {
            if message["method"] == "call" {
                *held.lock().unwrap() = message["id"].clone();
                let ping = json!({ "jsonrpc": "2.0", "id": "p1", "method": "ping" });
                return Reply::Lines(vec![ping.to_string()]);
            }
            if message["id"] == "p1" && message["error"]["code"] == METHOD_NOT_FOUND {
                let id = held.lock().unwrap().clone();
                return Reply::Lines(vec![
                    json!({ "jsonrpc": "2.0", "id": id, "result": "after the ping" }).to_string(),
                ]);
            }
            Reply::Silence
        }));

        let answered = start()
            .unwrap()
            .request("call", None, usize::MAX, WAIT)
            .await
            .unwrap();

        assert_eq!(answered, "after the ping");
    }

    #[tokio::test]
    async fn an_error_answer_is_an_rpc_error_with_its_code_message_and_data() {
        let (start, _) = starter(Arc::new(|message, _| {
            Reply::Lines(vec![
                json!({ "jsonrpc": "2.0", "id": message["id"], "error": {
                    "code": -32000, "message": "no such note", "data": { "kind": "not_found" },
                } })
                .to_string(),
            ])
        }));

        let failed = start()
            .unwrap()
            .request("get", None, usize::MAX, WAIT)
            .await;

        let Err(RpcError::Rpc {
            code,
            message,
            data,
        }) = failed
        else {
            panic!("expected an error answer, got {failed:?}");
        };
        assert_eq!((code, message.as_str()), (-32000, "no such note"));
        assert_eq!(data, Some(json!({ "kind": "not_found" })));
    }

    #[tokio::test]
    async fn dropping_the_client_ends_its_reader_and_its_writer() {
        let (reader, mut peer_writer) = tokio::io::duplex(64);
        let (writer, mut peer_reader) = tokio::io::duplex(64);

        drop(StdioClient::over("peer", reader, writer));

        tokio::time::timeout(WAIT, async {
            // The reader holds the client's end of the peer's stdout.
            while peer_writer.write_all(b"{}\n").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the reader ends with the client");
        let mut rest = Vec::new();
        let read = peer_reader.read_to_end(&mut rest).await.unwrap();
        assert_eq!(read, 0, "the writer closed the peer's stdin");
    }

    #[tokio::test]
    async fn dropping_a_peer_closes_its_stdin_first_so_that_it_can_finish() {
        let file = std::env::temp_dir().join(format!("stash-finish-{}", fastrand::u64(..)));
        let mut command = Command::new("sh");
        command.args([
            "-c",
            &format!("read line; echo finished > {}", file.display()),
        ]);

        drop(StdioClient::spawn("sh", command).unwrap());

        tokio::time::timeout(WAIT, async {
            while !file.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the peer read the end of its stdin and finished");
        let _ = std::fs::remove_file(&file);
    }

    #[tokio::test]
    async fn dropping_a_peer_also_ends_each_process_that_it_started() {
        let file = std::env::temp_dir().join(format!("stash-group-{}", fastrand::u64(..)));
        let script = format!("sleep 300 & echo $! > {}; wait", file.display());
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        let peer = StdioClient::spawn("sh", command).unwrap();
        let pid = tokio::time::timeout(WAIT, async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&file)
                    && let Ok(pid) = text.trim().parse::<u32>()
                {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the peer starts its own child");
        let _ = std::fs::remove_file(&file);

        drop(peer);

        // `ps` prints nothing for a process that is gone. A zombie (`Z`) is
        // dead too: a PID 1 that does not reap orphans keeps it for ever.
        let alive = || {
            std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .is_ok_and(|ps| {
                    let state = String::from_utf8_lossy(&ps.stdout);
                    !state.trim().is_empty() && !state.trim_start().starts_with('Z')
                })
        };
        tokio::time::timeout(WAIT, async {
            while alive() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the child of the peer ends with the peer");
    }
}
