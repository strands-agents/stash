//! The client side of the control channel: [`ControlClient`].

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use super::errors::ControlError;
use super::{
    CallResult, CaptureEvent, Command, CompactRequest, Compacted, ControlRequest, ControlResponse,
    CreateResult, DeleteData, DeleteResult, IngestBatch, Integration, MountMap, MountResponse,
    MountStatus, PROTOCOL_VERSION, Scope, SearchResult, ToolInfo, UsageAnalyticsRequest,
    WorkspaceRoute,
};
use crate::usage_analytics::{Analytics, Environment, Recorded};

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

pub struct ControlClient {
    socket: PathBuf,
    request_timeout: Duration,
}

impl ControlClient {
    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn create_mount(
        &self,
        name: String,
        configuration: String,
    ) -> Result<CreateResult, ControlError> {
        match self.call(Command::CreateMount {
            name,
            configuration,
        })? {
            ControlResponse::Create { result } => Ok(result),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    pub fn delete_mount(
        &self,
        name: String,
        data: DeleteData,
    ) -> Result<DeleteResult, ControlError> {
        match self.call(Command::DeleteMount { name, data })? {
            ControlResponse::Deleted { attached } => Ok(DeleteResult::Deleted(attached)),
            ControlResponse::DeleteRefused { unsent } => Ok(DeleteResult::Refused(unsent)),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    /// Attach `workspace` to the mount of `route`, or detach it when `route` is
    /// `None`.
    pub fn set_workspace(
        &self,
        scope: Scope,
        route: Option<WorkspaceRoute>,
    ) -> Result<(), ControlError> {
        match self.call(Command::SetWorkspace { scope, route })? {
            ControlResponse::Ok => Ok(()),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    /// Bind `values` to the template variables of mount `name`, and get the
    /// variables that still have no value.
    pub fn bind(
        &self,
        name: String,
        values: std::collections::BTreeMap<String, String>,
    ) -> Result<Vec<String>, ControlError> {
        match self.call(Command::Bind { name, values })? {
            ControlResponse::Bound { unbound } => Ok(unbound),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    /// Update mount `name` to the config template `config`, planned from the
    /// update base `base`.
    pub fn update(&self, name: String, config: String, base: String) -> Result<(), ControlError> {
        match self.call(Command::Update { name, config, base })? {
            ControlResponse::Updated => Ok(()),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    pub fn hydrate_workspace(
        &self,
        name: Option<String>,
        workspace: String,
    ) -> Result<(), ControlError> {
        match self.call(Command::HydrateWorkspace { name, workspace })? {
            ControlResponse::Ok => Ok(()),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    pub fn mount_maps(&self, selector: Option<String>) -> Result<Vec<MountMap>, ControlError> {
        match self.call(Command::MountMap { selector })? {
            ControlResponse::MountMaps { maps } => Ok(maps),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    pub fn status(&self, selector: String) -> Result<MountStatus, ControlError> {
        self.status_from(selector, None)
    }

    /// `status`, sent by `integration` so that usage analytics counts it.
    pub fn status_from(
        &self,
        selector: String,
        integration: Option<Integration>,
    ) -> Result<MountStatus, ControlError> {
        match self.call(Command::Status {
            selector,
            integration,
        })? {
            ControlResponse::Status { status } => Ok(*status),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    pub fn shutdown(&self) -> Result<(), ControlError> {
        match self.call(Command::Shutdown)? {
            ControlResponse::Ok => Ok(()),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    pub fn list_mounts(&self) -> Result<Vec<MountResponse>, ControlError> {
        match self.call(Command::ListMounts)? {
            ControlResponse::Mounts { mounts } => Ok(mounts),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    pub fn search(
        &self,
        name: String,
        query: String,
        paths: Vec<String>,
        top_k: usize,
        session: Option<stash_backend::SessionId>,
    ) -> Result<Vec<SearchResult>, ControlError> {
        match self.call(Command::Search {
            name,
            query,
            paths,
            top_k,
            session,
        })? {
            ControlResponse::SearchResults { results } => Ok(results),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    pub fn tools(
        &self,
        name: String,
        source: Option<String>,
    ) -> Result<Vec<ToolInfo>, ControlError> {
        self.tools_and_instructions(name, source)
            .map(|(tools, _)| tools)
    }

    /// The tools of a mount's sources, and what the server of each source
    /// says about how to use it, by the name of the source.
    pub fn tools_and_instructions(
        &self,
        name: String,
        source: Option<String>,
    ) -> Result<(Vec<ToolInfo>, BTreeMap<String, String>), ControlError> {
        match self.call(Command::Tools { name, source })? {
            ControlResponse::Tools {
                tools,
                instructions,
            } => Ok((tools, instructions)),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    /// How long the CLI waits for a `Call`. `Mounted::invoke` ends within
    /// `MAX_CALL_DURATION`, a new session's handshake included, and then the
    /// daemon writes the result; the wait is longer, so the CLI does not give
    /// up on a call that the daemon still finishes.
    pub const CALL_TIMEOUT: Duration =
        Duration::from_secs(stash_backend::MAX_CALL_DURATION.as_secs() + 30);

    pub fn call_tool(
        &self,
        name: String,
        source: String,
        tool: String,
        input: serde_json::Value,
    ) -> Result<CallResult, ControlError> {
        let command = Command::Call {
            name,
            source,
            tool,
            input,
        };
        match self.call(command)? {
            ControlResponse::Called { result } => Ok(result),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    /// Send the `event` hook of a `harness` session to mount `name`. Gives
    /// whether the mount took the turn, and the request for the agent when a
    /// note is due.
    pub fn capture(
        &self,
        name: String,
        harness: stash_sync::Harness,
        event: CaptureEvent,
        payload: serde_json::Value,
    ) -> Result<(bool, Option<String>), ControlError> {
        match self.call(Command::Capture {
            name,
            harness,
            payload,
            event,
        })? {
            ControlResponse::Queued { queued, request } => Ok((queued, request)),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    /// Queue `batch` for mount `name`, and get the request for its agent when
    /// a note is due. False when the mount takes no batch yet: it waits for
    /// `bind`.
    pub fn ingest(
        &self,
        name: String,
        batch: IngestBatch,
        integration: Option<Integration>,
    ) -> Result<(bool, Option<String>), ControlError> {
        match self.call(Command::Ingest {
            name,
            batch,
            integration,
        })? {
            ControlResponse::Queued { queued, request } => Ok((queued, request)),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    /// Save the note `topic` with `body` in the serving mount `name`, for
    /// `session`, and get the absolute path of its file, and whether the save
    /// replaced a file.
    pub fn note_save(
        &self,
        name: String,
        topic: String,
        body: String,
        session: Option<stash_backend::SessionId>,
    ) -> Result<(String, bool), ControlError> {
        match self.call(Command::NoteSave {
            name,
            topic,
            body,
            session,
        })? {
            ControlResponse::NoteSaved { path, replaced } => Ok((path, replaced)),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    /// Report `environment`, and turn usage analytics `set`, if `set` asks.
    pub fn usage_analytics(
        &self,
        environment: Environment,
        set: Option<Analytics>,
    ) -> Result<Recorded, ControlError> {
        match self.call(Command::UsageAnalytics(UsageAnalyticsRequest {
            do_not_track: environment.do_not_track,
            ci: environment.ci,
            set,
        }))? {
            ControlResponse::UsageAnalytics { recorded } => Ok(recorded),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    pub fn compact(
        &self,
        name: String,
        target_percent: Option<f64>,
        older_than_secs: Option<u64>,
    ) -> Result<Compacted, ControlError> {
        match self.call(Command::Compact(CompactRequest {
            name,
            target_percent,
            older_than_secs,
        }))? {
            ControlResponse::Compacted { compacted } => Ok(compacted),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The version of the daemon. `None` when the daemon does not send it.
    pub fn daemon_version(&self) -> Result<Option<String>, ControlError> {
        match self.call(Command::Ping)? {
            ControlResponse::Pong { daemon_version, .. } => Ok(daemon_version),
            other => Err(ControlError::UnexpectedResponse(Box::new(other))),
        }
    }

    pub fn is_live(&self) -> bool {
        matches!(self.call(Command::Ping), Ok(ControlResponse::Pong { .. }))
    }

    /// Connects to the socket, sends one command, and returns the daemon's response.
    fn call(&self, command: Command) -> Result<ControlResponse, ControlError> {
        let stream = match UnixStream::connect(&self.socket) {
            Ok(s) => s,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                tracing::debug!("no daemon at {}: {e}", self.socket.display());
                return Err(ControlError::NoDaemon(e));
            }
            Err(e) => {
                tracing::debug!(
                    "could not reach the daemon at {}: {e}",
                    self.socket.display()
                );
                return Err(ControlError::Transport(e));
            }
        };

        match self.exchange(stream, command)? {
            ControlResponse::Err { message } => Err(ControlError::Daemon(message)),
            resp => Ok(resp),
        }
    }

    fn exchange(
        &self,
        mut stream: UnixStream,
        command: Command,
    ) -> Result<ControlResponse, ControlError> {
        stream.set_read_timeout(Some(self.request_timeout))?;
        stream.set_write_timeout(Some(self.request_timeout))?;

        let req = ControlRequest {
            version: PROTOCOL_VERSION,
            command,
        };
        let mut body = serde_json::to_vec(&req)?;
        body.push(b'\n');
        stream.write_all(&body)?;
        stream.flush()?;

        match stream.shutdown(std::net::Shutdown::Write) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotConnected => {}
            Err(e) => return Err(ControlError::Transport(e)),
        }

        // Decode bytes as JSON so invalid UTF-8 is a protocol error, not I/O.
        let mut raw = Vec::new();
        stream.take(MAX_RESPONSE_BYTES + 1).read_to_end(&mut raw)?;
        if raw.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(ControlError::ResponseTooLarge);
        }
        if raw.iter().all(u8::is_ascii_whitespace) {
            return Err(ControlError::Transport(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the daemon closed without answering",
            )));
        }
        Ok(serde_json::from_slice(&raw)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn socket_path() -> PathBuf {
        static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);
        Path::new("/tmp").join(format!(
            "stash-client-{}-{}.sock",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// Exercise the public client against a peer that sends the supplied bytes.
    fn list_with_response(response: Vec<u8>) -> Result<Vec<MountResponse>, ControlError> {
        let socket = socket_path();
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).unwrap();
            let request: ControlRequest = serde_json::from_slice(&request).unwrap();
            assert!(matches!(request.command, Command::ListMounts));
            stream.write_all(&response).unwrap();
        });
        let result = ControlClient::new(socket.clone())
            .with_request_timeout(Duration::from_secs(5))
            .list_mounts();
        server.join().unwrap();
        std::fs::remove_file(socket).unwrap();
        result
    }

    #[test]
    fn an_absent_socket_reports_no_daemon_with_io_source() {
        let error = ControlClient::new(socket_path()).list_mounts().unwrap_err();
        assert!(matches!(error, ControlError::NoDaemon(_)));
        let source = error.source().unwrap().downcast_ref::<io::Error>().unwrap();
        assert_eq!(source.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn malformed_json_and_invalid_utf8_are_protocol_errors_with_json_sources() {
        for response in [
            b"not json\n".to_vec(),
            b"{\"Err\":{\"message\":\"\xff\"}}\n".to_vec(),
        ] {
            let error = list_with_response(response).unwrap_err();
            assert!(matches!(error, ControlError::Protocol(_)));
            assert!(error.source().unwrap().is::<serde_json::Error>());
        }
    }

    #[test]
    fn oversized_response_is_rejected_before_json_decoding() {
        let error = list_with_response(vec![b'x'; MAX_RESPONSE_BYTES as usize + 1]).unwrap_err();
        assert!(matches!(error, ControlError::ResponseTooLarge));
    }

    #[test]
    fn closure_without_an_answer_is_a_transport_error_with_io_source() {
        for response in [Vec::new(), b" \r\n\t".to_vec()] {
            let error = list_with_response(response).unwrap_err();
            assert!(matches!(error, ControlError::Transport(_)));
            let source = error.source().unwrap().downcast_ref::<io::Error>().unwrap();
            assert_eq!(source.kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn wrong_response_variant_preserves_the_unexpected_response() {
        let response = serde_json::to_vec(&ControlResponse::Pong {
            version: PROTOCOL_VERSION,
            daemon_version: None,
        })
        .unwrap();
        let error = list_with_response(response).unwrap_err();
        let ControlError::UnexpectedResponse(response) = error else {
            panic!("expected an unexpected response, got {error:?}");
        };
        assert!(matches!(
            *response,
            ControlResponse::Pong {
                version: PROTOCOL_VERSION,
                ..
            }
        ));
    }

    #[test]
    fn daemon_failure_is_distinct_from_exchange_failure() {
        let response = serde_json::to_vec(&ControlResponse::Err {
            message: "the daemon is stopping".into(),
        })
        .unwrap();
        let error = list_with_response(response).unwrap_err();
        assert!(matches!(
            error,
            ControlError::Daemon(ref message) if message == "the daemon is stopping"
        ));
    }

    #[test]
    fn expected_response_still_succeeds() {
        let response = serde_json::to_vec(&ControlResponse::Mounts { mounts: Vec::new() }).unwrap();
        assert!(list_with_response(response).unwrap().is_empty());
    }
}
