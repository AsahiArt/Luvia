//! Invite channel: `Noise_NNpsk0_25519_ChaChaPoly_SHA256`.
//!
//! The QR secret is the pre-shared key. Each handshake uses fresh ephemeral
//! X25519 keys. Handshake and transport messages are `u16be` length-prefixed
//! Noise records. There is one pattern and one prologue, so a peer cannot
//! negotiate a weaker handshake or a plaintext fallback.
//!
//! Application bytes are JSON inside transport records. Callers frame those
//! records the same way for blocking and async sockets.

use std::collections::HashSet;
use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Serialize;
use serde_json::{Map, Value};
use snow::{Builder, HandshakeState, TransportState};

/// Only handshake this crate will build.
pub const PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";
/// Bound into the handshake hash so a different protocol cannot resume it.
pub const PROLOGUE: &[u8] = b"luvia3-invite-v1";

pub const MAX_PLAINTEXT: usize = 16 * 1024;
const TAG_LEN: usize = 16;
/// Ciphertext ceiling: plaintext plus the Poly1305 tag.
pub const MAX_FRAME_BODY: usize = MAX_PLAINTEXT + TAG_LEN;
/// NNpsk0 with an empty payload is 48 bytes. Larger first flights are refused
/// before they reach the cipher.
pub const MAX_HANDSHAKE_BODY: usize = 128;

const KNOWN_ERRORS: &[&str] = &[
    "unauthorized",
    "expired",
    "used",
    "denied",
    "timeout",
    "rejected",
    "duplicate_key",
    "duplicate_name",
    "failed",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    Protocol,
    Frame,
    Crypto,
}

impl fmt::Display for WireError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            WireError::Protocol => "invite message is not valid",
            WireError::Frame => "invite frame is not valid",
            WireError::Crypto => "invite handshake failed",
        })
    }
}

impl std::error::Error for WireError {}

pub fn is_known_error(code: &str) -> bool {
    KNOWN_ERRORS.contains(&code)
}

fn builder(psk: &[u8; 32]) -> Result<Builder<'_>, WireError> {
    let params = PATTERN.parse().map_err(|_| WireError::Protocol)?;
    Ok(Builder::new(params).prologue(PROLOGUE).psk(0, psk))
}

fn write_handshake(state: &mut HandshakeState) -> Result<Vec<u8>, WireError> {
    let mut buf = vec![0u8; MAX_HANDSHAKE_BODY];
    let written = state
        .write_message(&[], &mut buf)
        .map_err(|_| WireError::Crypto)?;
    if written == 0 || written > MAX_HANDSHAKE_BODY {
        return Err(WireError::Protocol);
    }
    buf.truncate(written);
    Ok(buf)
}

fn read_handshake(state: &mut HandshakeState, message: &[u8]) -> Result<(), WireError> {
    if message.is_empty() || message.len() > MAX_HANDSHAKE_BODY {
        return Err(WireError::Frame);
    }
    let mut payload = vec![0u8; message.len()];
    let read = state
        .read_message(message, &mut payload)
        .map_err(|_| WireError::Crypto)?;
    if read != 0 {
        return Err(WireError::Protocol);
    }
    Ok(())
}

pub struct Initiator {
    state: HandshakeState,
}

impl Initiator {
    /// First framed handshake message. The payload is empty; the PSK and a
    /// fresh ephemeral key authenticate it.
    pub fn start(psk: &[u8; 32]) -> Result<(Self, Vec<u8>), WireError> {
        let mut state = builder(psk)?
            .build_initiator()
            .map_err(|_| WireError::Crypto)?;
        let message = write_handshake(&mut state)?;
        Ok((Self { state }, frame(&message)?))
    }

    pub fn finish(mut self, reply: &[u8]) -> Result<Channel, WireError> {
        let body = unframe(reply, MAX_HANDSHAKE_BODY)?;
        read_handshake(&mut self.state, body)?;
        let transport = self
            .state
            .into_transport_mode()
            .map_err(|_| WireError::Crypto)?;
        Ok(Channel { transport })
    }
}

/// Complete the responder handshake. `first` is the framed initiator message.
/// The returned bytes are the framed reply.
pub fn respond(psk: &[u8; 32], first: &[u8]) -> Result<(Vec<u8>, Channel), WireError> {
    let mut state = builder(psk)?
        .build_responder()
        .map_err(|_| WireError::Crypto)?;
    let body = unframe(first, MAX_HANDSHAKE_BODY)?;
    read_handshake(&mut state, body)?;
    let reply = write_handshake(&mut state)?;
    let transport = state.into_transport_mode().map_err(|_| WireError::Crypto)?;
    Ok((frame(&reply)?, Channel { transport }))
}

pub struct Channel {
    transport: TransportState,
}

impl Channel {
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, WireError> {
        if plaintext.is_empty() || plaintext.len() > MAX_PLAINTEXT {
            return Err(WireError::Frame);
        }
        let mut buf = vec![0u8; plaintext.len() + TAG_LEN];
        let written = self
            .transport
            .write_message(plaintext, &mut buf)
            .map_err(|_| WireError::Crypto)?;
        if written != plaintext.len() + TAG_LEN {
            return Err(WireError::Protocol);
        }
        buf.truncate(written);
        frame(&buf)
    }

    pub fn open(&mut self, framed: &[u8]) -> Result<Vec<u8>, WireError> {
        let message = unframe(framed, MAX_FRAME_BODY)?;
        if message.len() < TAG_LEN {
            return Err(WireError::Frame);
        }
        let mut buf = vec![0u8; message.len()];
        let read = self
            .transport
            .read_message(message, &mut buf)
            .map_err(|_| WireError::Crypto)?;
        if read > MAX_PLAINTEXT {
            return Err(WireError::Frame);
        }
        buf.truncate(read);
        Ok(buf)
    }
}

pub fn body_len(header: [u8; 2], max_body: usize) -> Result<usize, WireError> {
    let len = usize::from(u16::from_be_bytes(header));
    if len == 0 || len > max_body || len > MAX_FRAME_BODY {
        return Err(WireError::Frame);
    }
    Ok(len)
}

pub fn frame(body: &[u8]) -> Result<Vec<u8>, WireError> {
    if body.is_empty() || body.len() > MAX_FRAME_BODY || body.len() > usize::from(u16::MAX) {
        return Err(WireError::Frame);
    }
    let mut out = Vec::with_capacity(2 + body.len());
    let len = u16::try_from(body.len()).map_err(|_| WireError::Frame)?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(body);
    Ok(out)
}

pub fn unframe(frame: &[u8], max_body: usize) -> Result<&[u8], WireError> {
    if frame.len() < 2 {
        return Err(WireError::Frame);
    }
    let len = body_len([frame[0], frame[1]], max_body)?;
    if frame.len() != 2 + len {
        return Err(WireError::Frame);
    }
    Ok(&frame[2..])
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientMessage {
    Submit { name: String, key: String },
    Receipt,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantedProfile {
    pub profile: String,
    pub device_id: String,
    pub role: String,
    pub fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerMessage {
    Granted(GrantedProfile),
    Failed { code: String },
}

#[derive(Serialize)]
struct SubmitBody<'a> {
    v: u8,
    name: &'a str,
    key: &'a str,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    v: u8,
    error: &'a str,
}

#[derive(Serialize)]
struct GrantBody<'a> {
    v: u8,
    profile: &'a str,
    device_id: &'a str,
    role: &'a str,
    fingerprint: &'a str,
}

pub fn encode_submit(name: &str, key: &str) -> Result<Vec<u8>, WireError> {
    if name.is_empty() || key.is_empty() {
        return Err(WireError::Protocol);
    }
    serde_json::to_vec(&SubmitBody { v: 1, name, key }).map_err(|_| WireError::Protocol)
}

pub fn encode_error(code: &str) -> Result<Vec<u8>, WireError> {
    if !is_known_error(code) {
        return Err(WireError::Protocol);
    }
    serde_json::to_vec(&ErrorBody { v: 1, error: code }).map_err(|_| WireError::Protocol)
}

pub fn encode_grant(
    profile: &str,
    device_id: &str,
    role: &str,
    fingerprint: &str,
) -> Result<Vec<u8>, WireError> {
    if profile.is_empty() || device_id.is_empty() || role.is_empty() || fingerprint.is_empty() {
        return Err(WireError::Protocol);
    }
    serde_json::to_vec(&GrantBody {
        v: 1,
        profile,
        device_id,
        role,
        fingerprint,
    })
    .map_err(|_| WireError::Protocol)
}

pub fn encode_receipt() -> Vec<u8> {
    br#"{"v":1,"receipt":true}"#.to_vec()
}

pub fn decode_client(bytes: &[u8]) -> Result<ClientMessage, WireError> {
    let map = parse_object(bytes)?;
    if !version_is_1(&map) {
        return Err(WireError::Protocol);
    }
    if map.len() == 2 && map.contains_key("receipt") {
        return if map.get("receipt") == Some(&Value::Bool(true)) {
            Ok(ClientMessage::Receipt)
        } else {
            Err(WireError::Protocol)
        };
    }
    if map.len() == 3 && map.contains_key("name") && map.contains_key("key") {
        let name = required_str(&map, "name")?;
        let key = required_str(&map, "key")?;
        if name.is_empty() || key.is_empty() {
            return Err(WireError::Protocol);
        }
        return Ok(ClientMessage::Submit {
            name: name.to_string(),
            key: key.to_string(),
        });
    }
    Err(WireError::Protocol)
}

pub fn decode_server(bytes: &[u8]) -> Result<ServerMessage, WireError> {
    let map = parse_object(bytes)?;
    if !version_is_1(&map) {
        return Err(WireError::Protocol);
    }
    if map.contains_key("error") {
        if map.len() != 2 {
            return Err(WireError::Protocol);
        }
        let code = required_str(&map, "error")?;
        if !is_known_error(code) {
            return Err(WireError::Protocol);
        }
        return Ok(ServerMessage::Failed {
            code: code.to_string(),
        });
    }
    if map.len() != 5 {
        return Err(WireError::Protocol);
    }
    for key in ["profile", "device_id", "role", "fingerprint"] {
        if !map.contains_key(key) {
            return Err(WireError::Protocol);
        }
    }
    Ok(ServerMessage::Granted(GrantedProfile {
        profile: required_str(&map, "profile")?.to_string(),
        device_id: required_str(&map, "device_id")?.to_string(),
        role: required_str(&map, "role")?.to_string(),
        fingerprint: required_str(&map, "fingerprint")?.to_string(),
    }))
}

fn required_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a str, WireError> {
    map.get(key)
        .and_then(Value::as_str)
        .ok_or(WireError::Protocol)
}

fn version_is_1(map: &Map<String, Value>) -> bool {
    matches!(map.get("v"), Some(Value::Number(number)) if number.as_u64() == Some(1))
}

fn parse_object(bytes: &[u8]) -> Result<Map<String, Value>, WireError> {
    reject_duplicate_keys(bytes)?;
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let value = Value::deserialize(&mut deserializer).map_err(|_| WireError::Protocol)?;
    deserializer.end().map_err(|_| WireError::Protocol)?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(WireError::Protocol),
    }
}

fn reject_duplicate_keys(bytes: &[u8]) -> Result<(), WireError> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    Unique::deserialize(&mut deserializer).map_err(|_| WireError::Protocol)?;
    deserializer.end().map_err(|_| WireError::Protocol)?;
    Ok(())
}

struct Unique;

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(UniqueVisitor)
    }
}

struct UniqueVisitor;

impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Unique;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("json without duplicate object keys")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Unique, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut keys = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(serde::de::Error::custom("duplicate object key"));
            }
            map.next_value::<Unique>()?;
        }
        Ok(Unique)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Unique, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while sequence.next_element::<Unique>()?.is_some() {}
        Ok(Unique)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_str<E>(self, _: &str) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_string<E>(self, _: String) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_none<E>(self) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_unit<E>(self) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_some<D>(self, deserializer: D) -> Result<Unique, D::Error>
    where
        D: Deserializer<'de>,
    {
        Unique::deserialize(deserializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_is_nnpsk0_and_handshake_hides_the_submit() {
        assert_eq!(PATTERN, "Noise_NNpsk0_25519_ChaChaPoly_SHA256");
        let psk = [0x11u8; 32];
        let (initiator, first) = Initiator::start(&psk).unwrap();
        let (reply, mut responder) = respond(&psk, &first).unwrap();
        let mut initiator = initiator.finish(&reply).unwrap();
        assert_eq!(unframe(&first, MAX_HANDSHAKE_BODY).unwrap().len(), 48);
        assert_eq!(unframe(&reply, MAX_HANDSHAKE_BODY).unwrap().len(), 48);
        let submit = encode_submit("phone", "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFake").unwrap();
        let sealed = initiator.seal(&submit).unwrap();
        assert!(!sealed.windows(11).any(|window| window == b"ssh-ed25519"));
        assert!(!sealed.windows(5).any(|window| window == b"phone"));
        let opened = responder.open(&sealed).unwrap();
        assert_eq!(opened, submit);
        let back = responder.seal(&encode_receipt()).unwrap();
        assert_eq!(
            decode_client(&initiator.open(&back).unwrap()).unwrap(),
            ClientMessage::Receipt
        );
    }

    #[test]
    fn wrong_psk_or_prologue_does_not_complete() {
        let (initiator, first) = Initiator::start(&[0x22; 32]).unwrap();
        assert!(respond(&[0x33; 32], &first).is_err());
        let mut other = snow::Builder::new(PATTERN.parse().unwrap())
            .prologue(b"luvia3-invite-v0")
            .psk(0, &[0x22; 32])
            .build_responder()
            .unwrap();
        let body = unframe(&first, MAX_HANDSHAKE_BODY).unwrap();
        let mut payload = vec![0u8; body.len()];
        assert!(other.read_message(body, &mut payload).is_err());
        drop(initiator);
    }

    #[test]
    fn tampered_transport_record_is_rejected_and_frames_are_bounded() {
        let psk = [9u8; 32];
        let (initiator, first) = Initiator::start(&psk).unwrap();
        let (reply, mut responder) = respond(&psk, &first).unwrap();
        let mut initiator = initiator.finish(&reply).unwrap();
        let mut sealed = initiator.seal(b"{\"v\":1}").unwrap();
        let last = sealed.len() - 1;
        sealed[last] ^= 0x01;
        assert!(responder.open(&sealed).is_err());
        assert!(body_len([0, 0], MAX_FRAME_BODY).is_err());
        assert!(body_len(
            (MAX_HANDSHAKE_BODY as u16 + 1).to_be_bytes(),
            MAX_HANDSHAKE_BODY
        )
        .is_err());
        assert!(frame(&[]).is_err());
        assert!(Initiator::start(&[1; 32])
            .unwrap()
            .0
            .finish(&first)
            .is_err());
    }

    #[test]
    fn messages_reject_role_duplicates_and_unknown_codes() {
        let submit = encode_submit("phone", "ssh-ed25519 AAAA").unwrap();
        match decode_client(&submit).unwrap() {
            ClientMessage::Submit { name, key } => {
                assert_eq!(name, "phone");
                assert_eq!(key, "ssh-ed25519 AAAA");
            }
            ClientMessage::Receipt => panic!("submit decoded as receipt"),
        }
        assert!(decode_client(br#"{"v":1,"name":"phone","key":"k","role":"controller"}"#).is_err());
        assert!(decode_client(br#"{"v":1,"name":"a","name":"b","key":"k"}"#).is_err());
        assert!(decode_client(br#"{"v":1,"receipt":false}"#).is_err());
        assert_eq!(
            decode_client(&encode_receipt()).unwrap(),
            ClientMessage::Receipt
        );
        let granted =
            encode_grant("luvia2:abc", &"ab".repeat(16), "observer", "SHA256:abc").unwrap();
        match decode_server(&granted).unwrap() {
            ServerMessage::Granted(profile) => assert_eq!(profile.role, "observer"),
            ServerMessage::Failed { .. } => panic!("grant decoded as error"),
        }
        assert!(decode_server(br#"{"v":1,"error":"denied","profile":"luvia2:x"}"#).is_err());
        assert!(encode_error("downgrade").is_err());
        let denied = encode_error("denied").unwrap();
        assert_eq!(
            decode_server(&denied).unwrap(),
            ServerMessage::Failed {
                code: "denied".into()
            }
        );
        assert!(!denied.windows(4).any(|window| window == b"HTTP"));
    }
}
