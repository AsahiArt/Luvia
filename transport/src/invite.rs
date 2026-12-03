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

//! Redeem a `luvia3:` invite. The QR is only an address, a port, and a
//! 32-byte Noise PSK. Host-key pins arrive in the `luvia2:` profile after the
//! operator confirms the device. The submit and the profile are
//! `Noise_NNpsk0_25519_ChaChaPoly_SHA256` transport records. A lost reply is
//! retried on a new handshake; plaintext HTTP is not a fallback.

use std::time::{Duration, Instant};

use data_encoding::BASE64URL_NOPAD;
use luvia_wire::{Initiator, ServerMessage};
use russh::keys::PublicKey;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use zeroize::Zeroize;

use crate::connection::connect_tcp;
use crate::error::TransportError;
use crate::runtime::{bounded_timeout, spawn_on_runtime};

pub const INVITE_REDEEM_TIMEOUT_MAX_MS: u32 = 240_000;

const PREFIX: &str = "luvia3:";
const BOOTSTRAP_VERSION: u8 = 1;
const MAX_ADDRESS_BYTES: usize = 64;
const MAX_NAME_BYTES: usize = 64;
/// One confirmation attempt plus three lost-reply handshakes.
const MAX_ATTEMPTS: u32 = 4;
const RETRY_PAUSE: Duration = Duration::from_millis(50);

#[uniffi::export]
pub fn invite_redeem_timeout_max_ms() -> u32 {
    INVITE_REDEEM_TIMEOUT_MAX_MS
}

/// Profile the host returned after the operator confirmed this device.
/// `profile` is a `luvia2:` pairing code and is the only place host-key pins
/// appear. The invite URI is not a pin.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct InviteGrant {
    pub profile: String,
    pub device_id: String,
    pub role: String,
    pub fingerprint: String,
}

struct Bootstrap {
    address: String,
    port: u16,
    secret: [u8; 32],
}

impl Drop for Bootstrap {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

impl Bootstrap {
    fn decode(mut code: String) -> Result<Self, TransportError> {
        let parsed = decode_bootstrap(&code);
        code.zeroize();
        parsed
    }
}

fn invalid(reason: impl Into<String>) -> TransportError {
    TransportError::InvalidInvite {
        reason: reason.into(),
    }
}

fn decode_bootstrap(code: &str) -> Result<Bootstrap, TransportError> {
    let rest = code.trim();
    let Some(body) = rest
        .get(..PREFIX.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
        .map(|_| &rest[PREFIX.len()..])
    else {
        return Err(invalid("invitation must start with luvia3:"));
    };
    if body.is_empty() || body.contains('=') {
        return Err(invalid("invitation body is not valid base64url"));
    }
    let raw = BASE64URL_NOPAD
        .decode(body.as_bytes())
        .map_err(|_| invalid("invitation body is not valid base64url"))?;
    if raw.len() < 35 || raw[0] != BOOTSTRAP_VERSION {
        return Err(invalid("invitation bootstrap version is not 1"));
    }
    let port = u16::from_be_bytes([raw[1], raw[2]]);
    if port == 0 {
        return Err(invalid("redeem port must be non-zero"));
    }
    let mut secret = [0u8; 32];
    secret.copy_from_slice(&raw[3..35]);
    let address = std::str::from_utf8(&raw[35..])
        .map_err(|_| invalid("invitation address is not UTF-8"))?
        .to_string();
    validate_address(&address)?;
    Ok(Bootstrap {
        address,
        port,
        secret,
    })
}

fn validate_address(address: &str) -> Result<(), TransportError> {
    if address.is_empty() || address.len() > MAX_ADDRESS_BYTES {
        return Err(invalid(
            "bootstrap address must be 1 to 64 bytes so the QR stays scannable",
        ));
    }
    if address
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '/' | '@' | '[' | ']'))
    {
        return Err(invalid(
            "bootstrap address must be one hostname or IP, without a user or brackets",
        ));
    }
    Ok(())
}

fn validate_device_name(name: &str) -> Result<(), TransportError> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err(invalid("device name must be 1 to 64 bytes"));
    }
    if name
        .chars()
        .any(|ch| ch.is_control() || ch == '\n' || ch == '\r')
    {
        return Err(invalid("device name must not contain control characters"));
    }
    Ok(())
}

/// Reject a key the host would refuse, before the one-use secret is spent.
fn validate_device_public_key(line: &str) -> Result<(), TransportError> {
    if line.len() > 512 || line.bytes().any(|byte| byte == b'\n' || byte == b'\r') {
        return Err(TransportError::invalid_key());
    }
    let parsed = PublicKey::from_openssh(line).map_err(|_| TransportError::invalid_key())?;
    if parsed.algorithm() != russh::keys::Algorithm::Ed25519 {
        return Err(TransportError::InvalidKey {
            reason: "device key must be ssh-ed25519".into(),
        });
    }
    Ok(())
}

/// Redeem `uri` against the host that printed it.
///
/// The Noise session stays open until the operator types `yes` for the
/// displayed name, fingerprint, and role, or [timeout_ms] elapses. Cancelling
/// this call drops the TCP connection. A disconnect before the host has
/// confirmed does not leave a grant behind. A disconnect after the grant was
/// written is retried with a fresh handshake so a lost reply can be recovered.
/// [timeout_ms] has to cover confirmation (host maximum 180s). The cap is
/// [`INVITE_REDEEM_TIMEOUT_MAX_MS`].
#[uniffi::export(async_runtime = "tokio")]
pub async fn redeem_invite(
    uri: String,
    device_name: String,
    device_public_key: String,
    timeout_ms: u32,
) -> Result<InviteGrant, TransportError> {
    let bootstrap = Bootstrap::decode(uri)?;
    validate_device_name(&device_name)?;
    validate_device_public_key(&device_public_key)?;
    let timeout = bounded_timeout(timeout_ms, INVITE_REDEEM_TIMEOUT_MAX_MS)?;
    spawn_on_runtime(async move {
        redeem_inner(bootstrap, device_name, device_public_key, timeout).await
    })
    .await?
}

async fn redeem_inner(
    bootstrap: Bootstrap,
    device_name: String,
    device_public_key: String,
    timeout: Duration,
) -> Result<InviteGrant, TransportError> {
    let deadline = Instant::now() + timeout;
    let mut last = None;
    for attempt in 0..MAX_ATTEMPTS {
        if remaining(deadline).is_zero() {
            return Err(last.unwrap_or(TransportError::InviteFailed {
                code: "timeout".into(),
            }));
        }
        match attempt_once(&bootstrap, &device_name, &device_public_key, deadline).await {
            Ok(grant) => return Ok(grant),
            Err(Flow::Terminal(error)) => return Err(error),
            Err(Flow::Retry(error)) => {
                last = Some(error);
                if attempt + 1 == MAX_ATTEMPTS || remaining(deadline) <= RETRY_PAUSE {
                    break;
                }
                tokio::time::sleep(RETRY_PAUSE).await;
            }
        }
    }
    Err(last.unwrap_or_else(|| TransportError::io("invite connection closed")))
}

enum Flow {
    Terminal(TransportError),
    Retry(TransportError),
}

async fn attempt_once(
    bootstrap: &Bootstrap,
    device_name: &str,
    device_public_key: &str,
    deadline: Instant,
) -> Result<InviteGrant, Flow> {
    let mut stream = connect_tcp(&bootstrap.address, bootstrap.port, deadline)
        .await
        .map_err(Flow::Retry)?;
    let (initiator, first) = Initiator::start(&bootstrap.secret)
        .map_err(|_| Flow::Retry(TransportError::io("invite handshake failed")))?;
    write_all(&mut stream, &first, deadline)
        .await
        .map_err(Flow::Retry)?;
    let reply = read_frame(&mut stream, luvia_wire::MAX_HANDSHAKE_BODY, deadline).await?;
    let mut channel = initiator
        .finish(&reply)
        .map_err(|_| Flow::Retry(TransportError::io("invite handshake failed")))?;
    let submit = luvia_wire::encode_submit(device_name, device_public_key)
        .map_err(|_| Flow::Terminal(invalid("invite request")))?;
    let sealed = channel
        .seal(&submit)
        .map_err(|_| Flow::Terminal(invalid("invite request")))?;
    write_all(&mut stream, &sealed, deadline)
        .await
        .map_err(Flow::Retry)?;
    let response = read_frame(&mut stream, luvia_wire::MAX_FRAME_BODY, deadline).await?;
    let plain = channel
        .open(&response)
        .map_err(|_| Flow::Retry(TransportError::io("invite handshake failed")))?;
    let message = luvia_wire::decode_server(&plain)
        .map_err(|_| Flow::Terminal(invalid("invite response is not valid")))?;
    match message {
        ServerMessage::Failed { code } => {
            let code = if luvia_wire::is_known_error(&code) {
                code
            } else {
                "failed".into()
            };
            Err(Flow::Terminal(TransportError::InviteFailed { code }))
        }
        ServerMessage::Granted(granted) => {
            let grant = validate_grant(&granted, &bootstrap.secret).map_err(Flow::Terminal)?;
            if let Ok(receipt) = channel.seal(&luvia_wire::encode_receipt()) {
                let _ = write_all(&mut stream, &receipt, deadline).await;
                let _ = stream.flush().await;
            }
            Ok(grant)
        }
    }
}

fn validate_grant(
    granted: &luvia_wire::GrantedProfile,
    secret: &[u8; 32],
) -> Result<InviteGrant, TransportError> {
    let mut bearer = BASE64URL_NOPAD.encode(secret);
    let leaks = granted.profile.contains(&bearer);
    bearer.zeroize();
    if !granted.profile.starts_with("luvia2:") || leaks || granted.profile.len() > 12 * 1024 {
        return Err(invalid("invite response is not valid"));
    }
    if granted.device_id.len() != 32
        || !granted
            .device_id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid("invite response is not valid"));
    }
    if !matches!(granted.role.as_str(), "observer" | "controller") {
        return Err(invalid("invite response is not valid"));
    }
    crate::fingerprint::parse_sha256_fingerprint(&granted.fingerprint)?;
    if !granted.fingerprint.starts_with("SHA256:") {
        return Err(invalid("invite response is not valid"));
    }
    Ok(InviteGrant {
        profile: granted.profile.clone(),
        device_id: granted.device_id.clone(),
        role: granted.role.clone(),
        fingerprint: granted.fingerprint.clone(),
    })
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

async fn write_all(
    stream: &mut TcpStream,
    bytes: &[u8],
    deadline: Instant,
) -> Result<(), TransportError> {
    let budget = remaining(deadline).min(Duration::from_secs(5));
    if budget.is_zero() {
        return Err(TransportError::InviteFailed {
            code: "timeout".into(),
        });
    }
    match tokio::time::timeout(budget, stream.write_all(bytes)).await {
        Ok(Ok(())) => {
            let _ = stream.flush().await;
            Ok(())
        }
        Ok(Err(_)) => Err(TransportError::io("invite connection closed")),
        Err(_) => Err(TransportError::InviteFailed {
            code: "timeout".into(),
        }),
    }
}

async fn read_frame(
    stream: &mut TcpStream,
    max_body: usize,
    deadline: Instant,
) -> Result<Vec<u8>, Flow> {
    let mut header = [0u8; 2];
    read_exact(stream, &mut header, deadline).await?;
    let len = luvia_wire::body_len(header, max_body)
        .map_err(|_| Flow::Terminal(invalid("invite response is not valid")))?;
    let mut frame = vec![0u8; 2 + len];
    frame[..2].copy_from_slice(&header);
    read_exact(stream, &mut frame[2..], deadline).await?;
    Ok(frame)
}

async fn read_exact(stream: &mut TcpStream, buf: &mut [u8], deadline: Instant) -> Result<(), Flow> {
    let budget = remaining(deadline);
    if budget.is_zero() {
        return Err(Flow::Terminal(TransportError::InviteFailed {
            code: "timeout".into(),
        }));
    }
    match tokio::time::timeout(budget, stream.read_exact(buf)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(_)) => Err(Flow::Retry(TransportError::io("invite connection closed"))),
        Err(_) => Err(Flow::Terminal(TransportError::InviteFailed {
            code: "timeout".into(),
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_bootstrap_vector_has_no_host_pin() {
        let code = "luvia3:ASImERERERERERERERERERERERERERERERERERERERERERExMDAuNjQuMC44";
        let decoded = decode_bootstrap(code).unwrap();
        assert_eq!(decoded.address, "100.64.0.8");
        assert_eq!(decoded.port, 8742);
        assert_eq!(decoded.secret, [0x11; 32]);
        assert!(!code.contains("SHA256"));
        assert!(decode_bootstrap("luvia2:aaaa").is_err());
        assert!(decode_bootstrap("luvia3:====").is_err());
    }

    #[test]
    fn error_text_does_not_include_the_bearer() {
        let code = "luvia3:ASImERERERERERERERERERERERERERERERERERERERERERExMDAuNjQuMC44";
        let Err(err) = decode_bootstrap("luvia3:aaaaaaaa") else {
            panic!("invalid bootstrap must fail");
        };
        let shown = format!("{err}{err:?}");
        assert!(!shown.contains(code));
        assert!(!shown.contains("ERERERER"));
        let failed = TransportError::InviteFailed {
            code: "denied".into(),
        };
        let shown = format!("{failed}{failed:?}");
        assert!(shown.contains("denied"));
        assert!(!shown.contains("BEGIN OPENSSH"));
        assert!(!shown.contains("Bearer"));
    }

    #[tokio::test]
    async fn timeout_zero_does_not_dial() {
        let err = redeem_invite(
            "luvia3:ASImERERERERERERERERERERERERERERERERERERERERERExMDAuNjQuMC44".into(),
            "phone".into(),
            crate::keys::generate_device_key()
                .unwrap()
                .public_key
                .authorized_keys,
            0,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, TransportError::Io { ref reason } if reason == "timeout out of range"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn reset_is_retried_until_the_host_error_and_http_is_not_a_grant() {
        let secret = [7u8; 32];
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            drop(stream);
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let first = read_std_frame(&mut stream, luvia_wire::MAX_HANDSHAKE_BODY).unwrap();
            let (reply, mut channel) = luvia_wire::respond(&secret, &first).unwrap();
            std::io::Write::write_all(&mut stream, &reply).unwrap();
            let submit = read_std_frame(&mut stream, luvia_wire::MAX_FRAME_BODY).unwrap();
            let _plain = channel.open(&submit).unwrap();
            let denied = luvia_wire::encode_error("denied").unwrap();
            let sealed = channel.seal(&denied).unwrap();
            std::io::Write::write_all(&mut stream, &sealed).unwrap();
        });
        let err = redeem_invite(
            invite_uri(port, &secret),
            "phone".into(),
            device_key(),
            5_000,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, TransportError::InviteFailed { ref code } if code == "denied"),
            "{err:?}"
        );
        server.join().unwrap();

        let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let http_port = http.local_addr().unwrap().port();
        let http_server = std::thread::spawn(move || {
            let (mut stream, _) = http.accept().unwrap();
            let _ = std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
            );
        });
        let err = redeem_invite(
            invite_uri(http_port, &secret),
            "phone".into(),
            device_key(),
            5_000,
        )
        .await
        .unwrap_err();
        let shown = format!("{err}{err:?}");
        assert!(!shown.contains("luvia2:"), "{shown}");
        assert!(!shown.contains("HTTP/1.1"), "{shown}");
        assert!(
            matches!(err, TransportError::InvalidInvite { .. }),
            "{err:?}"
        );
        http_server.join().unwrap();
    }

    fn device_key() -> String {
        crate::keys::generate_device_key()
            .unwrap()
            .public_key
            .authorized_keys
    }

    fn invite_uri(port: u16, secret: &[u8; 32]) -> String {
        let mut raw = Vec::with_capacity(35 + 9);
        raw.push(BOOTSTRAP_VERSION);
        raw.extend_from_slice(&port.to_be_bytes());
        raw.extend_from_slice(secret);
        raw.extend_from_slice(b"127.0.0.1");
        format!("{PREFIX}{}", BASE64URL_NOPAD.encode(&raw))
    }

    fn read_std_frame(
        stream: &mut std::net::TcpStream,
        max_body: usize,
    ) -> std::io::Result<Vec<u8>> {
        use std::io::Read;
        let mut header = [0u8; 2];
        stream.read_exact(&mut header)?;
        let len = luvia_wire::body_len(header, max_body)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "frame"))?;
        let mut frame = vec![0u8; 2 + len];
        frame[..2].copy_from_slice(&header);
        stream.read_exact(&mut frame[2..])?;
        Ok(frame)
    }
}
