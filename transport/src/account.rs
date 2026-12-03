// Copyright 2026 AsahiArt
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Personal Tailscale SSH session.
//!
//! Tailscale already authenticated the node. The SSH user method is `none`,
//! never password or publickey. The remote command is `luvia-host account`.
//! There is no Prove frame: the Unix account is the authority.
//!
//! First use is two calls. [`observe_account_host_key`] returns the fingerprint
//! and disconnects before any user-auth. It does not store a pin. The app
//! shows that fingerprint and, only after the person confirms it against the
//! host, persists it and passes it to [`AccountSession::connect`]. Connect
//! refuses an empty pin, so observation cannot authorize a session by itself.
//!
//! Check mode (`HoldAndDelegate`) blocks `none` until the server finishes its
//! own fetch. Tailscale SSH sends the user-facing text with
//! `ServerPreAuthConn.SendAuthBanner` inside `clientAuth` while that fetch
//! runs. Banners cannot be sent after authentication completes, and current
//! tailscaled does not offer keyboard-interactive for the check (it panics if
//! `clientAuth` would return that callback). The check URL is not written to
//! the session stderr. Source:
//! <https://github.com/tailscale/tailscale/blob/main/ssh/tailssh/tailssh.go>
//! (`clientAuth`, the `HoldAndDelegate` arm). russh delivers that banner to
//! [`AccountHandler::auth_banner`]. A keyboard-interactive prompt is still
//! scanned if some other server offers that method. Only a safe
//! `https://login.tailscale.com` URL is forwarded. The callback must return
//! without waiting; this connect call is the wait, and it is capped by
//! [`ACCOUNT_CONNECT_TIMEOUT_MAX_MS`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use russh::client::{AuthResult, KeyboardInteractiveAuthResponse};
use russh::keys::PublicKeyOrCertificate;
use russh::{client, ChannelMsg, Disconnect, MethodKind};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use crate::channel::BridgeChannel;
use crate::checkurl::safe_check_urls;
use crate::connection::{connect_tcp, map_handshake_error};
use crate::error::TransportError;
use crate::fingerprint::{
    fingerprints_equal, format_public_key_sha256, format_sha256, parse_sha256_fingerprint,
    public_key_sha256,
};
use crate::jsonutil::parse_unique_json;
use crate::runtime::{bounded_timeout, spawn_background, spawn_on_runtime};

pub const ACCOUNT_COMMAND: &str = "luvia-host account";
pub const ACCOUNT_OBSERVE_TIMEOUT_MAX_MS: u32 = 10_000;
pub const ACCOUNT_CONNECT_TIMEOUT_MAX_MS: u32 = 180_000;
pub const ACCOUNT_PROBE_TIMEOUT_MAX_MS: u32 = 10_000;
pub const ACCOUNT_RESUME_TIMEOUT_MAX_MS: u32 = 10_000;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DISCOVER: &[u8] = b"{\"version\":1,\"operation\":\"discover\"}\n";
const MAX_CHECK_ROUNDS: usize = 3;
const MAX_PROMPTS: usize = 8;

#[uniffi::export]
pub fn account_command() -> String {
    ACCOUNT_COMMAND.to_string()
}

#[uniffi::export]
pub fn account_observe_timeout_max_ms() -> u32 {
    ACCOUNT_OBSERVE_TIMEOUT_MAX_MS
}

#[uniffi::export]
pub fn account_connect_timeout_max_ms() -> u32 {
    ACCOUNT_CONNECT_TIMEOUT_MAX_MS
}

#[uniffi::export]
pub fn account_probe_timeout_max_ms() -> u32 {
    ACCOUNT_PROBE_TIMEOUT_MAX_MS
}

#[uniffi::export]
pub fn account_resume_timeout_max_ms() -> u32 {
    ACCOUNT_RESUME_TIMEOUT_MAX_MS
}

/// Called while Tailscale SSH `none` auth is still in progress.
///
/// [url] has already been restricted to `https://login.tailscale.com`. Open it
/// and return. Do not wait for the user here; [`AccountSession::connect`] is
/// the bounded wait.
#[uniffi::export(callback_interface)]
pub trait CheckForwarder: Send + Sync {
    fn forward_check_url(&self, url: String);
}

struct UrlGate {
    forwarder: Box<dyn CheckForwarder>,
    seen: Mutex<Vec<String>>,
}

impl UrlGate {
    fn forward_text(&self, text: &str) {
        for url in safe_check_urls(text) {
            let mut seen = self.seen.lock().unwrap_or_else(|err| err.into_inner());
            if seen.iter().any(|existing| existing == &url) {
                continue;
            }
            seen.push(url.clone());
            drop(seen);
            self.forwarder.forward_check_url(url);
        }
    }
}

struct ObserveHandler {
    fingerprint: Arc<Mutex<String>>,
}

impl client::Handler for ObserveHandler {
    type Error = TransportError;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // Returning true only lets KEX finish so the fingerprint can be read.
        // The caller disconnects before authenticate_none. Nothing is stored.
        let fingerprint = format_public_key_sha256(&server_public_key.public_key());
        *self
            .fingerprint
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = fingerprint;
        Ok(true)
    }
}

struct AccountHandler {
    expected: [u8; 32],
    verified: Arc<AtomicBool>,
    fingerprint: Arc<Mutex<String>>,
    urls: Arc<UrlGate>,
}

impl client::Handler for AccountHandler {
    type Error = TransportError;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let actual_key = server_public_key.public_key();
        let actual = public_key_sha256(&actual_key);
        if !fingerprints_equal(&self.expected, &actual) {
            return Err(TransportError::HostKeyMismatch {
                expected: format_sha256(&self.expected),
                actual: format_public_key_sha256(&actual_key),
            });
        }
        *self
            .fingerprint
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = format_public_key_sha256(&actual_key);
        self.verified.store(true, Ordering::SeqCst);
        Ok(true)
    }

    async fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        if self.verified.load(Ordering::SeqCst) {
            self.urls.forward_text(banner);
        }
        Ok(())
    }
}

/// Tailscale SSH session that execs `luvia-host account`.
#[derive(uniffi::Object)]
pub struct AccountSession {
    handle: Arc<AsyncMutex<Option<client::Handle<AccountHandler>>>>,
    host_key_fingerprint: String,
}

impl std::fmt::Debug for AccountSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountSession")
            .field("host_key_fingerprint", &self.host_key_fingerprint)
            .finish_non_exhaustive()
    }
}

/// Read the SSH host key and disconnect before user-auth.
///
/// The returned fingerprint is not a pin. Show it and wait for an explicit
/// confirmation that did not come from this call. Persist it in the app, then
/// pass that same string to [`AccountSession::connect`].
#[uniffi::export(async_runtime = "tokio")]
pub async fn observe_account_host_key(
    address: String,
    port: u16,
    timeout_ms: u32,
) -> Result<String, TransportError> {
    if port == 0 || address.is_empty() {
        return Err(TransportError::io("host and user are required"));
    }
    let timeout = bounded_timeout(timeout_ms, ACCOUNT_OBSERVE_TIMEOUT_MAX_MS)?;
    spawn_on_runtime(async move { observe_inner(address, port, timeout).await }).await?
}

fn validate_account_user_shape(user: &str) -> Result<(), TransportError> {
    let bytes = user.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return Err(TransportError::io(
            "local account name must be 1 to 32 bytes",
        ));
    }
    let [first, rest @ ..] = bytes else {
        return Err(TransportError::io(
            "local account name must be 1 to 32 bytes",
        ));
    };
    if !first.is_ascii_alphabetic() && *first != b'_' {
        return Err(TransportError::io(
            "local account name must start with a letter or underscore",
        ));
    }
    if !rest
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(TransportError::io(
            "local account name contains unsupported characters",
        ));
    }
    Ok(())
}

async fn observe_inner(
    address: String,
    port: u16,
    timeout: Duration,
) -> Result<String, TransportError> {
    let deadline = Instant::now() + timeout;
    let stream = connect_tcp(&address, port, deadline).await?;
    let fingerprint = Arc::new(Mutex::new(String::new()));
    let session = handshake(
        stream,
        ObserveHandler {
            fingerprint: Arc::clone(&fingerprint),
        },
        deadline,
    )
    .await?;
    let found = fingerprint
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    let _ = session.disconnect(Disconnect::ByApplication, "", "").await;
    if found.is_empty() {
        return Err(TransportError::HandshakeFailed {
            reason: "ssh handshake failed".into(),
        });
    }
    Ok(found)
}

#[uniffi::export(async_runtime = "tokio")]
impl AccountSession {
    /// SSH `none` to [username] at [address], accepting only [pinned_host_key].
    ///
    /// An empty pin fails before the TCP connection. Check-mode URLs seen in
    /// the auth banner or a keyboard-interactive prompt are passed to
    /// [check_forwarder]. Password and publickey are not attempted.
    #[uniffi::constructor]
    pub async fn connect(
        address: String,
        port: u16,
        username: String,
        pinned_host_key: String,
        check_forwarder: Box<dyn CheckForwarder>,
        timeout_ms: u32,
    ) -> Result<Arc<Self>, TransportError> {
        if port == 0 || address.is_empty() {
            return Err(TransportError::io("host and user are required"));
        }
        validate_account_user_shape(&username)?;
        let pin = pinned_host_key.trim();
        if pin.is_empty() {
            return Err(TransportError::HostKeyPinRequired);
        }
        let expected = parse_sha256_fingerprint(pin)?;
        let timeout = bounded_timeout(timeout_ms, ACCOUNT_CONNECT_TIMEOUT_MAX_MS)?;
        let forwarder = check_forwarder;
        spawn_on_runtime(async move {
            connect_inner(address, port, username, expected, forwarder, timeout).await
        })
        .await?
    }

    /// Exec `luvia-host account`, send discover, and require a version-1
    /// sessions frame. The channel is closed before this returns.
    pub async fn probe(&self, timeout_ms: u32) -> Result<(), TransportError> {
        let timeout = bounded_timeout(timeout_ms, ACCOUNT_PROBE_TIMEOUT_MAX_MS)?;
        let slots = Arc::clone(&self.handle);
        spawn_on_runtime(async move { probe_inner(slots, timeout).await }).await?
    }

    /// Open another `luvia-host account` channel on this SSH session.
    ///
    /// The bridge process exits when its stdin closes. The next call starts a
    /// new one. Bytes are the prelude, not a device Prove.
    pub async fn resume(&self, timeout_ms: u32) -> Result<Arc<BridgeChannel>, TransportError> {
        let timeout = bounded_timeout(timeout_ms, ACCOUNT_RESUME_TIMEOUT_MAX_MS)?;
        let slots = Arc::clone(&self.handle);
        spawn_on_runtime(async move { resume_inner(slots, timeout).await }).await?
    }

    pub fn host_key_fingerprint(&self) -> String {
        self.host_key_fingerprint.clone()
    }

    pub async fn shutdown(&self) -> Result<(), TransportError> {
        let handle = self.handle.lock().await.take();
        if let Some(handle) = handle {
            spawn_on_runtime(async move {
                let _ = handle.disconnect(Disconnect::ByApplication, "", "").await;
            })
            .await?;
        }
        Ok(())
    }
}

impl Drop for AccountSession {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.handle.try_lock() {
            if let Some(handle) = guard.take() {
                spawn_background(async move {
                    let _ = handle.disconnect(Disconnect::ByApplication, "", "").await;
                });
            }
        }
    }
}

async fn connect_inner(
    address: String,
    port: u16,
    username: String,
    expected: [u8; 32],
    forwarder: Box<dyn CheckForwarder>,
    timeout: Duration,
) -> Result<Arc<AccountSession>, TransportError> {
    let deadline = Instant::now() + timeout;
    let stream = connect_tcp(&address, port, deadline).await?;
    let verified = Arc::new(AtomicBool::new(false));
    let fingerprint = Arc::new(Mutex::new(String::new()));
    let urls = Arc::new(UrlGate {
        forwarder,
        seen: Mutex::new(Vec::new()),
    });
    let mut session = handshake(
        stream,
        AccountHandler {
            expected,
            verified: Arc::clone(&verified),
            fingerprint: Arc::clone(&fingerprint),
            urls: Arc::clone(&urls),
        },
        deadline,
    )
    .await?;
    if !verified.load(Ordering::SeqCst) {
        let _ = session.disconnect(Disconnect::ByApplication, "", "").await;
        return Err(TransportError::HostKeyUnverified);
    }
    if let Err(err) = authenticate_account(&mut session, &username, &urls, deadline).await {
        let _ = session.disconnect(Disconnect::ByApplication, "", "").await;
        return Err(err);
    }
    let host_key_fingerprint = fingerprint
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    if host_key_fingerprint.is_empty() {
        let _ = session.disconnect(Disconnect::ByApplication, "", "").await;
        return Err(TransportError::HostKeyUnverified);
    }
    Ok(Arc::new(AccountSession {
        handle: Arc::new(AsyncMutex::new(Some(session))),
        host_key_fingerprint,
    }))
}

async fn handshake<H>(
    stream: tokio::net::TcpStream,
    handler: H,
    deadline: Instant,
) -> Result<client::Handle<H>, TransportError>
where
    H: client::Handler<Error = TransportError> + 'static,
{
    let config = client::Config {
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(30)),
        nodelay: true,
        ..Default::default()
    };
    let budget = remaining(deadline).min(HANDSHAKE_TIMEOUT);
    if budget.is_zero() {
        return Err(account_timeout());
    }
    match tokio::time::timeout(
        budget,
        client::connect_stream(Arc::new(config), stream, handler),
    )
    .await
    {
        Ok(Ok(session)) => Ok(session),
        Ok(Err(err)) => Err(map_handshake_error(err)),
        Err(_) => Err(account_timeout()),
    }
}

async fn authenticate_account(
    session: &mut client::Handle<AccountHandler>,
    username: &str,
    urls: &Arc<UrlGate>,
    deadline: Instant,
) -> Result<(), TransportError> {
    let budget = remaining(deadline);
    if budget.is_zero() {
        return Err(account_timeout());
    }
    let auth = match tokio::time::timeout(budget, session.authenticate_none(username)).await {
        Ok(Ok(auth)) => auth,
        Ok(Err(err)) => return Err(TransportError::from(err)),
        Err(_) => return Err(account_timeout()),
    };
    match auth {
        AuthResult::Success => Ok(()),
        AuthResult::Failure {
            remaining_methods, ..
        } => {
            let keyboard = remaining_methods.contains(&MethodKind::KeyboardInteractive);
            if !keyboard {
                return Err(TransportError::AuthRejected {
                    reason: "ssh none authentication rejected".into(),
                });
            }
            keyboard_check(session, username, urls, deadline).await
        }
    }
}

async fn keyboard_check(
    session: &mut client::Handle<AccountHandler>,
    username: &str,
    urls: &Arc<UrlGate>,
    deadline: Instant,
) -> Result<(), TransportError> {
    let budget = remaining(deadline);
    if budget.is_zero() {
        return Err(account_timeout());
    }
    let mut pending = match tokio::time::timeout(
        budget,
        session.authenticate_keyboard_interactive_start(username, None::<String>),
    )
    .await
    {
        Ok(Ok(pending)) => pending,
        Ok(Err(err)) => return Err(TransportError::from(err)),
        Err(_) => return Err(account_timeout()),
    };
    for _ in 0..MAX_CHECK_ROUNDS {
        match pending {
            KeyboardInteractiveAuthResponse::Success => return Ok(()),
            KeyboardInteractiveAuthResponse::Failure { .. } => {
                return Err(TransportError::AuthRejected {
                    reason: "ssh none authentication rejected".into(),
                });
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                urls.forward_text(&name);
                urls.forward_text(&instructions);
                if prompts.len() > MAX_PROMPTS {
                    return Err(TransportError::AuthRejected {
                        reason: "ssh check prompt was rejected".into(),
                    });
                }
                for prompt in &prompts {
                    urls.forward_text(&prompt.prompt);
                }
                // Empty answers only. Never a password or a typed secret.
                let answers = vec![String::new(); prompts.len()];
                let budget = remaining(deadline);
                if budget.is_zero() {
                    return Err(account_timeout());
                }
                pending = match tokio::time::timeout(
                    budget,
                    session.authenticate_keyboard_interactive_respond(answers),
                )
                .await
                {
                    Ok(Ok(pending)) => pending,
                    Ok(Err(err)) => return Err(TransportError::from(err)),
                    Err(_) => return Err(account_timeout()),
                };
            }
        }
    }
    Err(TransportError::AuthRejected {
        reason: "ssh check prompt was rejected".into(),
    })
}

async fn probe_inner(
    slots: Arc<AsyncMutex<Option<client::Handle<AccountHandler>>>>,
    timeout: Duration,
) -> Result<(), TransportError> {
    let deadline = Instant::now() + timeout;
    let guard = slots.lock().await;
    let handle = guard
        .as_ref()
        .ok_or_else(|| TransportError::disconnected("closed"))?;
    let mut opened = open_account(handle, deadline).await?;
    let wrote = channel_data(&mut opened.channel, DISCOVER, deadline).await;
    if let Err(err) = wrote {
        return fail_open(opened, err).await;
    }
    let frame = match read_frame_until(&mut opened.channel, &mut opened.initial, deadline).await {
        Ok(frame) => frame,
        Err(err) => return fail_open(opened, err).await,
    };
    let parsed = parse_discover(&frame);
    let _ = opened.channel.close().await;
    parsed
}

async fn resume_inner(
    slots: Arc<AsyncMutex<Option<client::Handle<AccountHandler>>>>,
    timeout: Duration,
) -> Result<Arc<BridgeChannel>, TransportError> {
    let deadline = Instant::now() + timeout;
    let guard = slots.lock().await;
    let handle = guard
        .as_ref()
        .ok_or_else(|| TransportError::disconnected("closed"))?;
    let opened = open_account(handle, deadline).await?;
    Ok(BridgeChannel::spawn(opened.channel, opened.initial))
}

struct OpenedChannel {
    channel: russh::Channel<client::Msg>,
    initial: Vec<u8>,
}

async fn open_account(
    handle: &client::Handle<AccountHandler>,
    deadline: Instant,
) -> Result<OpenedChannel, TransportError> {
    let budget = remaining(deadline);
    if budget.is_zero() {
        return Err(account_timeout());
    }
    let mut channel = match tokio::time::timeout(budget, handle.channel_open_session()).await {
        Ok(Ok(channel)) => channel,
        Ok(Err(err)) => return Err(TransportError::from(err)),
        Err(_) => return Err(account_timeout()),
    };
    let budget = remaining(deadline);
    if budget.is_zero() {
        return fail_channel(channel, account_timeout()).await;
    }
    let exec = tokio::time::timeout(budget, channel.exec(true, ACCOUNT_COMMAND)).await;
    if let Err(err) = match exec {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(TransportError::from(err)),
        Err(_) => Err(account_timeout()),
    } {
        return fail_channel(channel, err).await;
    }
    let mut initial = Vec::new();
    let budget = remaining(deadline);
    if budget.is_zero() {
        return fail_channel(channel, account_timeout()).await;
    }
    let finished = tokio::time::timeout(budget, finish_exec(&mut channel, &mut initial)).await;
    match finished {
        Ok(Ok(())) => Ok(OpenedChannel { channel, initial }),
        Ok(Err(err)) => fail_channel(channel, err).await,
        Err(_) => fail_channel(channel, account_timeout()).await,
    }
}

async fn finish_exec(
    channel: &mut russh::Channel<client::Msg>,
    initial: &mut Vec<u8>,
) -> Result<(), TransportError> {
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => return Ok(()),
            Some(ChannelMsg::Failure) => {
                return Err(TransportError::io("account exec rejected"));
            }
            Some(ChannelMsg::Data { ref data }) => initial.extend(data.iter().copied()),
            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                return Err(TransportError::ChannelClosed);
            }
            _ => {}
        }
    }
}

async fn channel_data(
    channel: &mut russh::Channel<client::Msg>,
    data: &[u8],
    deadline: Instant,
) -> Result<(), TransportError> {
    let budget = remaining(deadline);
    if budget.is_zero() {
        return Err(account_timeout());
    }
    match tokio::time::timeout(budget, channel.data_bytes(Bytes::copy_from_slice(data))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(TransportError::from(err)),
        Err(_) => Err(account_timeout()),
    }
}

async fn read_frame_until(
    channel: &mut russh::Channel<client::Msg>,
    buffered: &mut Vec<u8>,
    deadline: Instant,
) -> Result<Vec<u8>, TransportError> {
    let budget = remaining(deadline);
    if budget.is_zero() {
        return Err(account_timeout());
    }
    match tokio::time::timeout(budget, read_lf_frame(channel, buffered)).await {
        Ok(frame) => frame,
        Err(_) => Err(account_timeout()),
    }
}

async fn read_lf_frame(
    channel: &mut russh::Channel<client::Msg>,
    buffered: &mut Vec<u8>,
) -> Result<Vec<u8>, TransportError> {
    loop {
        if let Some(pos) = buffered.iter().position(|byte| *byte == b'\n') {
            let frame = buffered[..=pos].to_vec();
            buffered.drain(..=pos);
            return Ok(frame);
        }
        match channel.wait().await {
            Some(ChannelMsg::Data { ref data }) => buffered.extend(data.iter().copied()),
            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                return Err(TransportError::ChannelClosed);
            }
            _ => {}
        }
    }
}

fn parse_discover(frame: &[u8]) -> Result<(), TransportError> {
    let text = std::str::from_utf8(frame)
        .map_err(|_| TransportError::io("account probe was not a discover response"))?
        .trim_end_matches(['\n', '\r']);
    let value = parse_unique_json(text.as_bytes())
        .map_err(|_| TransportError::io("account probe was not a discover response"))?;
    let object = value
        .as_object()
        .ok_or_else(|| TransportError::io("account probe was not a discover response"))?;
    if object.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(TransportError::io(
            "account probe was not a discover response",
        ));
    }
    if let Some(error) = object.get("error") {
        let error = error
            .as_object()
            .ok_or_else(|| TransportError::io("account probe was not a discover response"))?;
        let code = error
            .get("code")
            .and_then(Value::as_str)
            .filter(|code| {
                !code.is_empty()
                    && code.len() <= 64
                    && code
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            })
            .unwrap_or("rejected");
        let reason = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .filter(|ch| !ch.is_control())
            .take(160)
            .collect();
        return Err(TransportError::AccountRejected {
            code: code.to_string(),
            reason,
        });
    }
    for key in object.keys() {
        match key.as_str() {
            "version" | "sessions" => {}
            "role" => {
                let role = object.get("role").and_then(Value::as_str).unwrap_or("");
                if !matches!(role, "observer" | "controller") {
                    return Err(TransportError::io(
                        "account probe was not a discover response",
                    ));
                }
            }
            _ => {
                return Err(TransportError::io(
                    "account probe was not a discover response",
                ));
            }
        }
    }
    if !object.get("sessions").map(Value::is_array).unwrap_or(false) {
        return Err(TransportError::io(
            "account probe was not a discover response",
        ));
    }
    Ok(())
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn account_timeout() -> TransportError {
    TransportError::io("account timeout")
}

async fn fail_channel<T>(
    channel: russh::Channel<client::Msg>,
    err: TransportError,
) -> Result<T, TransportError> {
    let _ = channel.close().await;
    Err(err)
}

async fn fail_open<T>(opened: OpenedChannel, err: TransportError) -> Result<T, TransportError> {
    let _ = opened.channel.close().await;
    Err(err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_pin_and_bad_user_do_not_need_a_socket() {
        let err = crate::runtime::runtime().block_on(AccountSession::connect(
            "127.0.0.1".into(),
            1,
            "phone".into(),
            "  ".into(),
            Box::new(Silence),
            1_000,
        ));
        assert!(matches!(err, Err(TransportError::HostKeyPinRequired)));
        let shown = format!("{:?}", err.unwrap_err());
        assert!(shown.contains("HostKeyPinRequired"));
        assert!(!shown.contains("BEGIN OPENSSH"));

        let err = crate::runtime::runtime().block_on(AccountSession::connect(
            "127.0.0.1".into(),
            1,
            "1bad".into(),
            "SHA256:ypeBEsobvcr6wjGzmiPcTaeG7/gUfE5yuYB3ha/uSLs".into(),
            Box::new(Silence),
            1_000,
        ));
        assert!(matches!(err, Err(TransportError::Io { .. })), "{err:?}");
    }

    #[test]
    fn discover_frame_accepts_the_account_role_and_rejects_a_foreign_field() {
        parse_discover(b"{\"version\":1,\"sessions\":[]}\n").unwrap();
        parse_discover(b"{\"version\":1,\"sessions\":[],\"role\":\"controller\"}\n").unwrap();
        parse_discover(b"{\"version\":1,\"sessions\":[],\"role\":\"observer\"}\n").unwrap();
        let err =
            parse_discover(b"{\"version\":1,\"sessions\":[],\"role\":\"admin\"}\n").unwrap_err();
        assert!(matches!(err, TransportError::Io { .. }));
        let err = parse_discover(
            b"{\"version\":1,\"error\":{\"code\":\"invalid_prelude\",\"message\":\"no\"}}\n",
        )
        .unwrap_err();
        match err {
            TransportError::AccountRejected { code, .. } => {
                assert_eq!(code, "invalid_prelude");
            }
            other => panic!("{other:?}"),
        }
    }

    struct Silence;

    impl CheckForwarder for Silence {
        fn forward_check_url(&self, _url: String) {}
    }
}
