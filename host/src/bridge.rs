use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};

use std::net::Shutdown;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::capabilities::{self, Capabilities};
use crate::discovery::{self, DiscoveredSession};
use crate::error::{Error, Result};
use crate::frames::{self, write_json_frame};
use crate::grant::Grant;
use crate::paths::Paths;
use crate::prelude::{self, Prelude};
use crate::role::TokenKind;
use crate::uhp::{self, MintedToken};

pub const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Idle timeout for stdio. `SO_RCVTIMEO` only works on sockets; sshd feeds the
/// forced command a pipe, so `poll(2)` is used instead.
pub(crate) struct IdleTimeout<R> {
    inner: R,
    fd: RawFd,
    timeout: Duration,
}

impl<R> IdleTimeout<R> {
    pub(crate) fn new(inner: R, fd: RawFd, timeout: Duration) -> Self {
        Self { inner, fd, timeout }
    }
}

impl<R: Read> Read for IdleTimeout<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout_ms = i32::try_from(self.timeout.as_millis()).unwrap_or(i32::MAX);
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "idle timeout"));
            }
            return self.inner.read(buf);
        }
    }
}

struct BridgeTokens {
    session: Option<MintedToken>,
    action: MintedToken,
}

#[derive(Debug)]
struct PreparedRequest {
    id: String,
    method: String,
    injected: Vec<u8>,
    streaming: bool,
    bidirectional: bool,
    #[allow(dead_code)]
    token_kind: TokenKind,
}

fn reject_tty(stdin_is_tty: bool, stdout_is_tty: bool) -> Result<()> {
    if stdin_is_tty || stdout_is_tty {
        return Err(Error::new(
            "tty_refused",
            "luvia-host bridge speaks a machine protocol and cannot run on a terminal; the Luvia app connects with a non-interactive channel. If you are debugging, use: ssh -T <host>",
        ));
    }
    Ok(())
}

pub fn run(paths: &Paths) -> Result<()> {
    // Device-key forced command. The role is the proved grant only.
    // `luvia-host account` is a different command; frames cannot select it.
    let stdin = io::stdin();
    let stdout = io::stdout();
    reject_tty(stdin.is_terminal(), stdout.is_terminal())?;
    let stdin_fd = stdin.as_raw_fd();
    let mut input = BufReader::new(IdleTimeout::new(stdin, stdin_fd, IDLE_TIMEOUT));
    let mut output = stdout;
    let grant = crate::auth::handshake(paths, &mut input, &mut output)?;
    debug_assert!(!crate::account::is_local_account(&grant));
    serve(&grant, paths, &mut input, &mut output)
}

pub fn serve(
    grant: &Grant,
    paths: &Paths,
    input: &mut (impl BufRead + Send),
    output: &mut (impl Write + Send),
) -> Result<()> {
    let text = match frames::read_text_frame(input, "prelude") {
        Ok(text) => text,
        Err(error) => {
            write_prelude_error(output, &error)?;
            return Err(error);
        }
    };
    let prelude = match prelude::parse_prelude(&text) {
        Ok(prelude) => prelude,
        Err(error) => {
            write_prelude_error(output, &error)?;
            return Err(error);
        }
    };
    match prelude {
        Prelude::Discover => {
            let sessions = discovery::discover_running(paths)?;
            let metadata: Vec<Value> = sessions
                .iter()
                .map(|session| Value::Object(session.metadata()))
                .collect();
            write_json_frame(output, &prelude::discover_response(metadata, grant.role))?;
            Ok(())
        }
        Prelude::Open { session } => open_session(grant, paths, &session, input, output),
    }
}

fn open_session(
    grant: &Grant,
    paths: &Paths,
    session: &str,
    input: &mut (impl BufRead + Send),
    output: &mut (impl Write + Send),
) -> Result<()> {
    let sessions = discovery::discover_running(paths)?;
    let selected = match discovery::select_session(&sessions, session) {
        Ok(selected) => selected.clone(),
        Err(error) => {
            write_prelude_error(output, &error)?;
            return Err(error);
        }
    };
    if selected.backend == crate::discovery::Backend::Herdr {
        if crate::herdr::resolve_bin().is_none() {
            let error = Error::new("backend_unavailable", "herdr is not available");
            write_prelude_error(output, &error)?;
            return Err(error);
        }
        write_json_frame(
            output,
            &prelude::ready_frame_with_backend(&selected.name, "herdr", grant.role),
        )?;
        let _lease = match crate::channels::acquire(paths, &grant.id, 80) {
            Ok(lease) => lease,
            Err(error) => {
                write_prelude_error(output, &error)?;
                return Err(error);
            }
        };
        return crate::herdr::serve(grant, paths, &selected, input, output);
    }
    write_json_frame(output, &prelude::ready_frame(&selected.name, grant.role))?;
    let caps = match uhp::fetch_capabilities(&selected.address, selected.evidence) {
        Ok(caps) => caps,
        Err(error) => {
            write_prelude_error(output, &error)?;
            return Err(error);
        }
    };
    let _lease = match crate::channels::acquire(paths, &grant.id, caps.connection_capacity) {
        Ok(lease) => lease,
        Err(error) => {
            write_prelude_error(output, &error)?;
            return Err(error);
        }
    };

    let session_token = if caps.needs_session_token() {
        match uhp::mint_token(
            &selected.address,
            selected.evidence,
            crate::role::Role::session_scopes(),
        ) {
            Ok(token) => Some(token),
            Err(error) => {
                write_prelude_error(output, &error)?;
                return Err(error);
            }
        }
    } else {
        None
    };
    let action_token = match uhp::mint_token(
        &selected.address,
        selected.evidence,
        grant.role.action_scopes(),
    ) {
        Ok(token) => token,
        Err(error) => {
            if let Some(session_token) = &session_token {
                let _ = uhp::revoke_token(&selected.address, selected.evidence, &session_token.id);
            }
            write_prelude_error(output, &error)?;
            return Err(error);
        }
    };
    let tokens = BridgeTokens {
        session: session_token,
        action: action_token,
    };
    let outcome = proxy_channel(grant, paths, &selected, &caps, &tokens, input, output);
    if let Some(session_token) = &tokens.session {
        let _ = uhp::revoke_token(&selected.address, selected.evidence, &session_token.id);
    }
    let _ = uhp::revoke_token(&selected.address, selected.evidence, &tokens.action.id);
    outcome
}

fn proxy_channel(
    grant: &Grant,
    paths: &Paths,
    session: &DiscoveredSession,
    caps: &Capabilities,
    tokens: &BridgeTokens,
    input: &mut (impl BufRead + Send),
    output: &mut (impl Write + Send),
) -> Result<()> {
    loop {
        let request = match frames::read_frame(input) {
            Ok(frame) => frame[..frame.len() - 1].to_vec(),
            Err(frames::FrameError::Eof) => return Ok(()),
            Err(frames::FrameError::Timeout) => {
                let error = Error::new("idle_timeout", "bridge channel idle timeout");
                write_request_error(output, "0", &error)?;
                return Err(error);
            }
            Err(error) => {
                let error = error.into_error("request");
                write_request_error(output, "0", &error)?;
                return Err(error);
            }
        };
        if let Ok(method) = uhp::request_method(&request) {
            match intercept_luvia_method(grant, paths, &method, &request, input, output)? {
                LuviaIntercept::Fallthrough => {}
                LuviaIntercept::Handled => continue,
                LuviaIntercept::Stop(result) => return result,
            }
        }
        match prepare_request(grant, caps, tokens, &request) {
            Ok(prepared) => {
                if prepared.streaming {
                    return proxy_stream(grant, paths, session, caps, &prepared, input, output);
                }
                proxy_unary(paths, session, &prepared, output)?;
            }
            Err(error) => {
                let id = request_id(&request);
                let method = uhp::request_method(&request).unwrap_or_else(|_| "unknown".into());
                let _ = crate::audit::denied(paths, &grant.id, grant.role, &method, error.code);
                write_request_error(output, &id, &error)?;
            }
        }
    }
}

enum LuviaIntercept {
    Fallthrough,
    Handled,
    Stop(Result<()>),
}

fn intercept_luvia_method(
    grant: &Grant,
    paths: &Paths,
    method: &str,
    request: &[u8],
    input: &mut (impl BufRead + Send),
    output: &mut (impl Write + Send),
) -> Result<LuviaIntercept> {
    if !method.starts_with("luvia.") {
        return Ok(LuviaIntercept::Fallthrough);
    }
    let id = request_id(request);
    if uhp::request_has_auth(request).unwrap_or(true) {
        let error = Error::new("auth_rejected", "client-supplied auth is not allowed");
        let _ = crate::audit::denied(paths, &grant.id, grant.role, method, error.code);
        write_request_error(output, &id, &error)?;
        return Ok(LuviaIntercept::Handled);
    }
    match method {
        "luvia.acp.agents" => {
            crate::acp::handle_agents(&id, paths, output)?;
            Ok(LuviaIntercept::Handled)
        }
        "luvia.acp.session.list" => {
            let params = crate::unique_json::parse_unique_value(request)
                .ok()
                .and_then(|value| value.get("params").cloned())
                .unwrap_or(Value::Null);
            crate::acp::handle_session_list(paths, &id, &params, output)?;
            Ok(LuviaIntercept::Handled)
        }
        "luvia.acp.session.open" => {
            let params = crate::unique_json::parse_unique_value(request)
                .ok()
                .and_then(|value| value.get("params").cloned())
                .unwrap_or(Value::Null);
            Ok(LuviaIntercept::Stop(crate::acp::serve_session(
                grant, paths, &id, &params, input, output,
            )))
        }
        "luvia.push.register" | "luvia.push.unregister" => {
            crate::push::try_handle(grant, paths, method, request, output)?;
            Ok(LuviaIntercept::Handled)
        }
        _ => {
            let error = Error::new("forbidden", format!("method {method} is not permitted"));
            let _ = crate::audit::denied(paths, &grant.id, grant.role, method, error.code);
            write_request_error(output, &id, &error)?;
            Ok(LuviaIntercept::Handled)
        }
    }
}

fn prepare_request(
    grant: &Grant,
    caps: &Capabilities,
    tokens: &BridgeTokens,
    payload: &[u8],
) -> Result<PreparedRequest> {
    if uhp::request_has_auth(payload)? {
        return Err(Error::new(
            "auth_rejected",
            "client-supplied auth is not allowed",
        ));
    }
    let method = uhp::request_method(payload)?;
    crate::auth::reject_observer_input(grant.role, Some(&method), false)?;
    let token_kind = caps.authorize(grant.role, &method)?;
    let secret = match token_kind {
        TokenKind::Session => tokens
            .session
            .as_ref()
            .map(|token| token.secret.as_str())
            .unwrap_or(tokens.action.secret.as_str()),
        TokenKind::Action => tokens.action.secret.as_str(),
    };
    let injected = uhp::inject_auth(payload, secret)?;
    Ok(PreparedRequest {
        id: request_id(payload),
        method: method.clone(),
        injected,
        streaming: capabilities::is_streaming(&method),
        bidirectional: capabilities::is_bidirectional(&method),
        token_kind,
    })
}

fn proxy_unary(
    paths: &Paths,
    session: &DiscoveredSession,
    prepared: &PreparedRequest,
    output: &mut impl Write,
) -> Result<()> {
    let stream =
        match uhp::open_request_stream(&session.address, session.evidence, &prepared.injected) {
            Ok(stream) => stream,
            Err(error) => {
                write_request_error(output, &prepared.id, &error)?;
                return Err(error);
            }
        };
    let _ = stream.set_read_timeout(Some(IDLE_TIMEOUT));
    let mut local_read = BufReader::new(stream.try_clone()?);
    match frames::read_frame(&mut local_read) {
        Ok(frame) => {
            let frame = if prepared.method == "uhp.capabilities" {
                let frame = crate::acp::augment_capabilities(&frame, paths)?;
                crate::push::augment_capabilities(&frame, paths)?
            } else {
                frame
            };
            output.write_all(&frame)?;
            output.flush()?;
        }
        Err(frames::FrameError::Eof) => {}
        Err(frames::FrameError::Timeout) => {
            return Err(Error::new("idle_timeout", "Luvus response idle timeout"));
        }
        Err(error) => return Err(error.into_error("response")),
    }
    let _ = stream.shutdown(Shutdown::Both);
    Ok(())
}

fn proxy_stream(
    grant: &Grant,
    paths: &Paths,
    session: &DiscoveredSession,
    caps: &Capabilities,
    prepared: &PreparedRequest,
    input: &mut (impl BufRead + Send),
    output: &mut (impl Write + Send),
) -> Result<()> {
    let stream =
        match uhp::open_request_stream(&session.address, session.evidence, &prepared.injected) {
            Ok(stream) => stream,
            Err(error) => {
                write_request_error(output, &prepared.id, &error)?;
                return Err(error);
            }
        };
    let _ = stream.set_read_timeout(Some(IDLE_TIMEOUT));
    let mut local_read = BufReader::new(stream.try_clone()?);
    let mut local_write = stream.try_clone()?;
    let shutdown = stream;
    let bidirectional = prepared.bidirectional;
    let output = Mutex::new(output);

    thread::scope(|scope| {
        let remote_to_local = scope.spawn(|| {
            let result = copy_device_follow_ups(
                grant,
                paths,
                caps,
                bidirectional,
                input,
                &mut local_write,
                &output,
            );
            let _ = local_write.shutdown(Shutdown::Write);
            result
        });
        let local_to_remote = copy_locked_frames(&mut local_read, &output);
        let _ = shutdown.shutdown(Shutdown::Both);
        match remote_to_local.join() {
            Ok(Ok(())) => local_to_remote,
            Ok(Err(error)) => {
                let _ = local_to_remote;
                Err(error)
            }
            Err(_) => {
                let _ = local_to_remote;
                Err(Error::new("io", "bridge worker thread failed"))
            }
        }
    })
}

fn copy_locked_frames(
    reader: &mut impl BufRead,
    output: &Mutex<&mut (impl Write + Send)>,
) -> Result<()> {
    loop {
        match frames::read_frame(reader) {
            Ok(frame) => {
                let mut output = output
                    .lock()
                    .map_err(|_| Error::new("io", "bridge output lock failed"))?;
                output.write_all(&frame)?;
                output.flush()?;
            }
            Err(frames::FrameError::Eof) => return Ok(()),
            Err(frames::FrameError::Timeout) => {
                return Err(Error::new("idle_timeout", "bridge channel idle timeout"));
            }
            Err(error) => return Err(error.into_error("stream")),
        }
    }
}

fn copy_device_follow_ups(
    grant: &Grant,
    paths: &Paths,
    caps: &Capabilities,
    bidirectional: bool,
    input: &mut impl BufRead,
    local_write: &mut UnixStream,
    output: &Mutex<&mut (impl Write + Send)>,
) -> Result<()> {
    loop {
        match frames::read_frame(input) {
            Ok(frame) => {
                let payload = &frame[..frame.len() - 1];
                let control = is_control_action(payload);
                let method_owned = uhp::request_method(payload).ok();
                if let Err(error) =
                    crate::auth::reject_observer_input(grant.role, method_owned.as_deref(), control)
                {
                    let id = request_id(payload);
                    let shown = method_owned.unwrap_or_else(|| "input".into());
                    let _ = crate::audit::denied(paths, &grant.id, grant.role, &shown, error.code);
                    let mut output = output
                        .lock()
                        .map_err(|_| Error::new("io", "bridge output lock failed"))?;
                    write_request_error(&mut **output, &id, &error)?;
                    continue;
                }
                if bidirectional && control {
                    local_write.write_all(&frame)?;
                    local_write.flush()?;
                    continue;
                }
                let id = request_id(payload);
                let method = uhp::request_method(payload).unwrap_or_else(|_| "unknown".into());
                let error = stream_follow_up_error(grant, caps, payload, &method);
                let _ = crate::audit::denied(paths, &grant.id, grant.role, &method, error.code);
                let mut output = output
                    .lock()
                    .map_err(|_| Error::new("io", "bridge output lock failed"))?;
                write_request_error(&mut **output, &id, &error)?;
            }
            Err(frames::FrameError::Eof) => return Ok(()),
            Err(frames::FrameError::Timeout) => {
                return Err(Error::new("idle_timeout", "bridge channel idle timeout"));
            }
            Err(error) => return Err(error.into_error("stream")),
        }
    }
}

fn stream_follow_up_error(
    grant: &Grant,
    caps: &Capabilities,
    payload: &[u8],
    method: &str,
) -> Error {
    if uhp::request_has_auth(payload).unwrap_or(true) {
        return Error::new("auth_rejected", "client-supplied auth is not allowed");
    }
    if caps.lookup(method).is_none() && uhp::request_method(payload).is_err() {
        return Error::new("invalid_request", "UHP request must include a method");
    }
    let _ = caps.authorize(grant.role, method);
    Error::new(
        "forbidden",
        format!("method {method} is not permitted on an active stream"),
    )
}

fn is_control_action(payload: &[u8]) -> bool {
    let Ok(value) = crate::unique_json::parse_unique_value(payload) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    object.contains_key("action") && !object.contains_key("method") && !object.contains_key("auth")
}

fn request_id(payload: &[u8]) -> String {
    serde_json::from_slice::<Value>(payload)
        .ok()
        .and_then(|value| value.get("id").and_then(Value::as_str).map(str::to_string))
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-')
                })
        })
        .unwrap_or_else(|| "0".to_string())
}

fn write_prelude_error(output: &mut impl Write, error: &Error) -> Result<()> {
    write_json_frame(output, &prelude::prelude_error(error.code, &error.message))
}

fn write_request_error(output: &mut impl Write, id: &str, error: &Error) -> Result<()> {
    write_json_frame(
        output,
        &json!({
            "id": id,
            "error": {
                "code": error.code,
                "message": error.message,
            }
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grant::Grant;
    use crate::role::Role;
    use std::io::Cursor;
    use std::os::unix::io::FromRawFd;

    fn grant() -> Grant {
        Grant {
            id: "ab".repeat(16),
            name: "phone".into(),
            role: Role::Observer,
            fingerprint: "SHA256:test".into(),
            key_type: "ssh-ed25519".into(),
            key: "AAAA".into(),
            comment: String::new(),
            created_at: 0,
            push: None,
        }
    }

    fn paths() -> Paths {
        Paths::from_parts(
            std::path::PathBuf::from("/tmp/luvia-host-test-config"),
            std::path::PathBuf::from("/tmp/luvia-host-test-keys"),
            std::path::PathBuf::from("/tmp/luvia-host-test-luvus"),
        )
    }

    fn tokens() -> BridgeTokens {
        BridgeTokens {
            session: Some(MintedToken {
                id: "session-id".into(),
                secret: "luv_tok_session".into(),
            }),
            action: MintedToken {
                id: "action-id".into(),
                secret: "luv_tok_action".into(),
            },
        }
    }

    fn action_only_tokens() -> BridgeTokens {
        BridgeTokens {
            session: None,
            action: MintedToken {
                id: "action-id".into(),
                secret: "luv_tok_action".into(),
            },
        }
    }

    fn frame(id: &str, method: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({"id": id, "method": method, "params": {}})).unwrap()
    }

    #[test]
    fn prelude_rejection_writes_error_frame() {
        let grant = grant();
        let paths = paths();
        let mut input = Cursor::new(br#"{"version":1,"operation":"connect"}"#.to_vec());
        input.get_mut().push(b'\n');
        let mut output = Vec::new();
        let err = serve(&grant, &paths, &mut input, &mut output).unwrap_err();
        assert_eq!(err.code, "invalid_prelude");
        assert!(output.ends_with(b"\n"));
        let frame = std::str::from_utf8(&output[..output.len() - 1]).unwrap();
        let value: Value = serde_json::from_str(frame).unwrap();
        assert_eq!(value["version"], 1);
        assert_eq!(value["error"]["code"], "invalid_prelude");
    }

    #[test]
    fn missing_lf_prelude_is_rejected() {
        let grant = grant();
        let paths = paths();
        let mut input = Cursor::new(br#"{"version":1,"operation":"discover"}"#.to_vec());
        let mut output = Vec::new();
        let err = serve(&grant, &paths, &mut input, &mut output).unwrap_err();
        assert_eq!(err.code, "missing_lf");
    }

    #[test]
    fn extra_socket_field_is_rejected() {
        let grant = grant();
        let paths = paths();
        let mut input = Cursor::new(
            br#"{"version":1,"operation":"open","session":"default","socket":"/tmp/x.sock"}"#
                .to_vec(),
        );
        input.get_mut().push(b'\n');
        let mut output = Vec::new();
        let err = serve(&grant, &paths, &mut input, &mut output).unwrap_err();
        assert_eq!(err.code, "invalid_prelude");
    }

    #[test]
    fn oversized_prelude_is_rejected() {
        let grant = grant();
        let paths = paths();
        let mut data = vec![b'x'; crate::frames::MAX_FRAME_BYTES];
        data.push(b'\n');
        let mut input = Cursor::new(data);
        let mut output = Vec::new();
        let err = serve(&grant, &paths, &mut input, &mut output).unwrap_err();
        assert_eq!(err.code, "frame_too_large");
    }

    #[test]
    fn open_unknown_session_is_rejected() {
        let grant = grant();
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_parts(
            dir.path().join("host"),
            dir.path().join("authorized_keys"),
            dir.path().join("luvus"),
        );
        let mut input =
            Cursor::new(br#"{"version":1,"operation":"open","session":"default"}"#.to_vec());
        input.get_mut().push(b'\n');
        let mut output = Vec::new();
        let err = serve(&grant, &paths, &mut input, &mut output).unwrap_err();
        assert_eq!(err.code, "unknown_session");
        let frame = std::str::from_utf8(&output[..output.len() - 1]).unwrap();
        let value: Value = serde_json::from_str(frame).unwrap();
        assert_eq!(value["error"]["code"], "unknown_session");
    }

    #[test]
    fn client_supplied_auth_is_refused() {
        let caps = capabilities::fixture();
        let tokens = tokens();
        let grant = grant();
        let request = br#"{"id":"1","method":"ping","params":{},"auth":"secret"}"#;
        let err = prepare_request(&grant, &caps, &tokens, request).unwrap_err();
        assert_eq!(err.code, "auth_rejected");
    }

    #[test]
    fn application_params_are_not_treated_as_an_account_switch() {
        let caps = capabilities::fixture();
        let tokens = tokens();
        let grant = grant();
        assert_eq!(grant.role, Role::Observer);
        for request in [
            br#"{"id":"1","method":"ping","mode":"account"}"#.as_slice(),
            br#"{"id":"1","method":"ping","params":{},"role":"controller"}"#.as_slice(),
            br#"{"id":"1","method":"session.snapshot","personal":true}"#.as_slice(),
        ] {
            let err = prepare_request(&grant, &caps, &tokens, request).unwrap_err();
            assert_eq!(err.code, "invalid_request", "{request:?}");
            assert_eq!(grant.role, Role::Observer);
        }
        let unknown = prepare_request(
            &grant,
            &caps,
            &tokens,
            br#"{"id":"1","method":"luvia.account","params":{}}"#,
        )
        .unwrap_err();
        assert_eq!(unknown.code, "forbidden");
        let prepared = prepare_request(
            &grant,
            &caps,
            &tokens,
            br#"{"id":"1","method":"ping","params":{"role":"controller","note":"personal"}}"#,
        )
        .unwrap();
        assert_eq!(prepared.token_kind, TokenKind::Action);
        assert_eq!(grant.role, Role::Observer);
        let injected: Value = serde_json::from_slice(&prepared.injected).unwrap();
        assert_eq!(injected["auth"], "luv_tok_action");
        assert_eq!(injected["params"]["role"], "controller");
    }

    #[test]
    fn unknown_method_is_denied() {
        let caps = capabilities::fixture();
        let err =
            prepare_request(&grant(), &caps, &tokens(), &frame("1", "not.a.method")).unwrap_err();
        assert_eq!(err.code, "forbidden");
        assert!(err.message.contains("unknown"));
    }

    #[test]
    fn observer_second_frame_out_of_scope_is_denied() {
        let caps = capabilities::fixture();
        let tokens = tokens();
        let grant = grant();
        let first = prepare_request(&grant, &caps, &tokens, &frame("1", "ping")).unwrap();
        assert_eq!(first.token_kind, TokenKind::Action);
        let injected: Value = serde_json::from_slice(&first.injected).unwrap();
        assert_eq!(injected["auth"], "luv_tok_action");
        let err = prepare_request(&grant, &caps, &tokens, &frame("2", "agent.start")).unwrap_err();
        assert_eq!(err.code, "forbidden");
        let err = prepare_request(
            &grant,
            &caps,
            &tokens,
            &frame("3", "terminal.backend.control"),
        )
        .unwrap_err();
        assert_eq!(err.code, "forbidden");
    }

    #[test]
    fn stream_follow_up_never_routes_admin_to_session_token() {
        let caps = capabilities::fixture();
        let grant = grant();
        for method in ["session.snapshot", "server.stop", "config.patch"] {
            let payload = frame("2", method);
            let error = stream_follow_up_error(&grant, &caps, &payload, method);
            assert_eq!(error.code, "forbidden", "{method}");
            assert!(!error.message.contains("luv_tok"));
        }
        let snapshot =
            prepare_request(&grant, &caps, &tokens(), &frame("1", "session.snapshot")).unwrap();
        assert_eq!(snapshot.token_kind, TokenKind::Session);
        let injected: Value = serde_json::from_slice(&snapshot.injected).unwrap();
        assert_eq!(injected["auth"], "luv_tok_session");
        let follow = stream_follow_up_error(
            &grant,
            &caps,
            &frame("2", "session.snapshot"),
            "session.snapshot",
        );
        assert_eq!(follow.code, "forbidden");
        assert!(!follow.message.contains("luv_tok_session"));
    }

    #[test]
    fn ping_injects_action_token_not_session_token() {
        let prepared = prepare_request(
            &grant(),
            &capabilities::fixture(),
            &tokens(),
            &frame("1", "uhp.capabilities"),
        )
        .unwrap();
        assert_eq!(prepared.token_kind, TokenKind::Action);
        let injected: Value = serde_json::from_slice(&prepared.injected).unwrap();
        assert_eq!(injected["auth"], "luv_tok_action");
        assert_ne!(injected["auth"], "luv_tok_session");
    }

    #[test]
    fn idle_timeout_on_a_pipe_is_timed_out_not_enotsock() {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (r, w) = (fds[0], fds[1]);
        let file = unsafe { std::fs::File::from_raw_fd(r) };
        let mut reader = IdleTimeout::new(file, r, Duration::from_millis(40));
        let mut buf = [0u8; 8];
        let err = reader.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_ne!(err.raw_os_error(), Some(libc::ENOTSOCK));
        unsafe {
            libc::close(w);
        }
    }

    #[test]
    fn bridge_refuses_a_tty() {
        let err = reject_tty(true, false).unwrap_err();
        assert_eq!(err.code, "tty_refused");
        assert!(err.message.contains("ssh -T"));
        let err = reject_tty(false, true).unwrap_err();
        assert_eq!(err.code, "tty_refused");
        reject_tty(false, false).unwrap();
    }

    #[test]
    fn capabilities_are_augmented_when_an_acp_agent_is_available() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_parts(
            dir.path().join("host"),
            dir.path().join("authorized_keys"),
            dir.path().join("luvus"),
        );
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(
            paths.config_dir.join("acp-agents.json"),
            br#"[{"id":"sh","name":"Shell","command":"/bin/sh"}]"#,
        )
        .unwrap();
        let mut frame = serde_json::to_vec(&json!({
            "id": "1",
            "result": {
                "methods": ["ping"],
                "method_contracts": [
                    {"method":"ping","access":"read","scope":"read","idempotent":true}
                ]
            }
        }))
        .unwrap();
        frame.push(b'\n');
        let out = crate::acp::augment_capabilities(&frame, &paths).unwrap();
        assert!(out.ends_with(b"\n"));
        let value: Value = serde_json::from_slice(&out[..out.len() - 1]).unwrap();
        let methods = value["result"]["methods"].as_array().unwrap();
        assert!(methods.iter().any(|method| method == "luvia.acp.agents"));
        assert!(methods
            .iter()
            .any(|method| method == "luvia.acp.session.open"));
        let contracts = value["result"]["method_contracts"].as_array().unwrap();
        assert!(contracts.iter().any(|contract| {
            contract["method"] == "luvia.acp.agents"
                && contract["access"] == "read"
                && contract["scope"] == "read"
                && contract["idempotent"] == true
        }));
        assert!(contracts.iter().any(|contract| {
            contract["method"] == "luvia.acp.session.open"
                && contract["access"] == "write"
                && contract["scope"] == "agent"
                && contract["idempotent"] == false
        }));
    }

    #[test]
    fn luvia_acp_agents_is_answered_without_proxying() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_parts(
            dir.path().join("host"),
            dir.path().join("authorized_keys"),
            dir.path().join("luvus"),
        );
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(
            paths.config_dir.join("acp-agents.json"),
            br#"[{"id":"sh","name":"Shell","command":"/bin/sh"}]"#,
        )
        .unwrap();
        let request = serde_json::to_vec(&json!({
            "id": "1",
            "method": "luvia.acp.agents",
            "params": {}
        }))
        .unwrap();
        let mut input = Cursor::new(Vec::new());
        let mut output = Vec::new();
        match intercept_luvia_method(
            &grant(),
            &paths,
            "luvia.acp.agents",
            &request,
            &mut input,
            &mut output,
        )
        .unwrap()
        {
            LuviaIntercept::Handled => {}
            _ => panic!("expected unary ACP catalog handling"),
        }
        let value: Value = serde_json::from_slice(&output[..output.len() - 1]).unwrap();
        assert_eq!(value["id"], "1");
        assert_eq!(value["result"]["type"], "acp_agents");
        assert!(value["result"]["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|agent| agent["id"] == "sh" && agent["available"] == true));
    }

    #[test]
    fn luvia_methods_reject_client_supplied_auth() {
        let paths = paths();
        let request = br#"{"id":"1","method":"luvia.acp.agents","params":{},"auth":"secret"}"#;
        let mut input = Cursor::new(Vec::new());
        let mut output = Vec::new();
        match intercept_luvia_method(
            &grant(),
            &paths,
            "luvia.acp.agents",
            request,
            &mut input,
            &mut output,
        )
        .unwrap()
        {
            LuviaIntercept::Handled => {}
            _ => panic!("expected auth rejection to keep the channel open"),
        }
        let value: Value = serde_json::from_slice(&output[..output.len() - 1]).unwrap();
        assert_eq!(value["error"]["code"], "auth_rejected");
    }

    #[test]
    fn snapshot_uses_action_token_when_session_token_is_unneeded() {
        let caps = capabilities::fixture_read_scoped_session();
        assert!(!caps.needs_session_token());
        let prepared = prepare_request(
            &grant(),
            &caps,
            &action_only_tokens(),
            &frame("1", "session.snapshot"),
        )
        .unwrap();
        assert_eq!(prepared.token_kind, TokenKind::Action);
        let injected: Value = serde_json::from_slice(&prepared.injected).unwrap();
        assert_eq!(injected["auth"], "luv_tok_action");
        let subscribe = prepare_request(
            &grant(),
            &caps,
            &action_only_tokens(),
            &frame("2", "events.subscribe"),
        )
        .unwrap();
        assert_eq!(subscribe.token_kind, TokenKind::Action);
        let injected: Value = serde_json::from_slice(&subscribe.injected).unwrap();
        assert_eq!(injected["auth"], "luv_tok_action");
    }

    #[test]
    fn snapshot_keeps_session_token_on_legacy_admin_scope() {
        let caps = capabilities::fixture();
        assert!(caps.needs_session_token());
        let prepared =
            prepare_request(&grant(), &caps, &tokens(), &frame("1", "session.snapshot")).unwrap();
        assert_eq!(prepared.token_kind, TokenKind::Session);
        let injected: Value = serde_json::from_slice(&prepared.injected).unwrap();
        assert_eq!(injected["auth"], "luv_tok_session");
    }
}
