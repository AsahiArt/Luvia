//! Host-first invitation.
//!
//! `luvia-host pair` with no phone key (or `pair --invite`) shows a short QR.
//! The symbol is only a bootstrap: one address, the redeem port, and a 32-byte
//! secret. Host-key pins and the `luvia2:` profile are not in the QR.
//!
//! # Channel
//!
//! The secret is the pre-shared key for
//! `Noise_NNpsk0_25519_ChaChaPoly_SHA256` (see `luvia-wire`). Each attempt uses
//! fresh ephemeral keys. Submit, the profile, and the receipt are transport
//! records. There is no HTTP bearer and no plaintext fallback.
//!
//! The operator sees the submitted name, the full fingerprint, and the host
//! role, then types `yes` once. Comparing the fingerprint with the phone is
//! optional. Anything else denies. A decline, a timeout, or a phone that
//! disconnects before that confirmation writes no grant. The grant is still
//! this device key at the host-assigned role. After a grant is written, a lost
//! reply can be recovered by the same device key; a different key is refused
//! and does not create another grant.
//!
//! # Bootstrap
//!
//! ```text
//! luvia3:<base64url unpadded>
//! raw = u8(1) || u16be(redeem_port) || [u8; 32] secret || utf-8 address
//! ```

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use luvia_wire::{Channel, ClientMessage};

use crate::error::{Error, Result};
use crate::grant::{self, Grant};
use crate::hostinfo::{is_tailnet_ip, HostFacts};
use crate::paircode::PairingPayload;
use crate::paths::Paths;
use crate::role::Role;
use crate::sshkey::parse_openssh_public_key;

pub const PREFIX: &str = "luvia3:";
pub const BOOTSTRAP_VERSION: u8 = 1;
pub const DEFAULT_INVITE_TTL_SECS: u64 = 180;
pub const MIN_INVITE_TTL_SECS: u64 = 30;
pub const MAX_INVITE_TTL_SECS: u64 = 300;
pub const DEFAULT_CONFIRM_TTL_SECS: u64 = 60;
pub const MIN_CONFIRM_TTL_SECS: u64 = 15;
pub const MAX_CONFIRM_TTL_SECS: u64 = 180;
pub const DEFAULT_REDEEM_PORT: u16 = 8742;
pub const MAX_BOOTSTRAP_ADDRESS_BYTES: usize = 64;

const MAX_CONCURRENT: usize = 4;
const MAX_REPLAYS: u8 = 3;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(5);
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(5);
const RECOVERY_WAIT: Duration = Duration::from_secs(30);
const DISCONNECTED: &str = "device disconnected before confirmation; no grant was written";

struct Secret([u8; 32]);

impl Secret {
    fn random() -> Result<Self> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes)
            .map_err(|_| Error::new("io", "secure random is unavailable"))?;
        Ok(Self(bytes))
    }

    fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Clone for Secret {
    fn clone(&self) -> Self {
        Self(self.0)
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Secret(<redacted>)")
    }
}

#[derive(Clone, Debug)]
pub struct Bootstrap {
    pub address: String,
    pub redeem_port: u16,
    secret: Secret,
}

impl Bootstrap {
    pub fn encode(&self) -> Result<String> {
        validate_address(&self.address)?;
        if self.redeem_port == 0 {
            return Err(Error::new("invalid_port", "redeem port must be non-zero"));
        }
        let mut raw = Vec::with_capacity(35 + self.address.len());
        raw.push(BOOTSTRAP_VERSION);
        raw.extend_from_slice(&self.redeem_port.to_be_bytes());
        raw.extend_from_slice(self.secret.as_bytes());
        raw.extend_from_slice(self.address.as_bytes());
        Ok(format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(raw)))
    }

    pub fn decode(code: &str) -> Result<Self> {
        let rest = code.trim();
        let Some(body) = rest
            .get(..PREFIX.len())
            .filter(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
            .map(|_| &rest[PREFIX.len()..])
        else {
            return Err(Error::new(
                "invalid_invite",
                "invitation must start with luvia3:",
            ));
        };
        if body.is_empty() || body.contains('=') {
            return Err(Error::new(
                "invalid_invite",
                "invitation body is not valid base64url",
            ));
        }
        let raw = URL_SAFE_NO_PAD
            .decode(body.as_bytes())
            .map_err(|_| Error::new("invalid_invite", "invitation body is not valid base64url"))?;
        if raw.len() < 35 || raw[0] != BOOTSTRAP_VERSION {
            return Err(Error::new(
                "invalid_invite",
                "invitation bootstrap version is not 1",
            ));
        }
        let port = u16::from_be_bytes([raw[1], raw[2]]);
        if port == 0 {
            return Err(Error::new("invalid_port", "redeem port must be non-zero"));
        }
        let mut secret = [0u8; 32];
        secret.copy_from_slice(&raw[3..35]);
        let address = std::str::from_utf8(&raw[35..])
            .map_err(|_| Error::new("invalid_invite", "invitation address is not UTF-8"))?
            .to_string();
        validate_address(&address)?;
        Ok(Self {
            address,
            redeem_port: port,
            secret: Secret::from_bytes(secret),
        })
    }
}

pub fn validate_address(address: &str) -> Result<()> {
    if address.is_empty() || address.len() > MAX_BOOTSTRAP_ADDRESS_BYTES {
        return Err(Error::new(
            "invalid_invite",
            format!("bootstrap address must be 1 to {MAX_BOOTSTRAP_ADDRESS_BYTES} bytes so the QR stays scannable"),
        ));
    }
    if address
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '/' | '@' | '[' | ']'))
    {
        return Err(Error::new(
            "invalid_invite",
            "bootstrap address must be one hostname or IP, without a user or brackets",
        ));
    }
    Ok(())
}

/// One reachable name for the QR. MagicDNS when the operator set it, otherwise
/// a tailnet address, otherwise the first hint. The profile after approval
/// still lists every hint.
pub fn bootstrap_address(facts: &HostFacts) -> Result<String> {
    if let Some(fqdn) = facts.fqdn.as_deref() {
        validate_address(fqdn)?;
        return Ok(fqdn.to_string());
    }
    if let Some(tailnet) = facts
        .hints
        .iter()
        .find(|hint| is_tailnet_ip(hint) || hint.ends_with(".ts.net"))
    {
        validate_address(tailnet)?;
        return Ok(tailnet.clone());
    }
    let Some(address) = facts.hints.first() else {
        return Err(Error::new(
            "no_address",
            "invite QR needs one address; pass --address or --tailnet-name",
        ));
    };
    validate_address(address)?;
    Ok(address.clone())
}

pub fn validate_ttl(ttl_secs: u64, confirm_secs: u64) -> Result<()> {
    if !(MIN_INVITE_TTL_SECS..=MAX_INVITE_TTL_SECS).contains(&ttl_secs) {
        return Err(Error::new(
            "invalid_invite",
            format!("invite ttl must be {MIN_INVITE_TTL_SECS} to {MAX_INVITE_TTL_SECS} seconds"),
        ));
    }
    if !(MIN_CONFIRM_TTL_SECS..=MAX_CONFIRM_TTL_SECS).contains(&confirm_secs) {
        return Err(Error::new(
            "invalid_invite",
            format!(
                "confirm timeout must be {MIN_CONFIRM_TTL_SECS} to {MAX_CONFIRM_TTL_SECS} seconds"
            ),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Decision {
    Grant,
    Deny,
    Timeout,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubmittedDevice {
    pub name: String,
    pub fingerprint: String,
    pub public_key: String,
}

pub type ConfirmFn = Box<dyn FnOnce(&SubmittedDevice, Role) -> Decision + Send>;

/// One `yes` confirms the name, fingerprint, and role already on screen.
/// The fingerprint is not retyped. An empty line denies. EOF is a timeout.
/// A fingerprint that is not a `SHA256:` pin cannot be confirmed.
pub fn confirmation_grants(line: &str, fingerprint: &str, role: Role) -> bool {
    if !matches!(role, Role::Observer | Role::Controller) {
        return false;
    }
    let Some(body) = fingerprint.strip_prefix("SHA256:") else {
        return false;
    };
    if body.chars().count() < 6 {
        return false;
    }
    line.trim().eq_ignore_ascii_case("yes")
}

pub fn decision_from_line(line: Option<&str>, fingerprint: &str, role: Role) -> Decision {
    let Some(line) = line else {
        return Decision::Timeout;
    };
    if confirmation_grants(line, fingerprint, role) {
        Decision::Grant
    } else {
        Decision::Deny
    }
}

#[derive(Clone, Debug)]
pub struct InviteOptions {
    pub ttl_secs: u64,
    pub confirm_secs: u64,
    pub redeem_port: u16,
    /// Test override. `None` binds all interfaces on `redeem_port`.
    pub bind: Option<SocketAddr>,
}

impl Default for InviteOptions {
    fn default() -> Self {
        Self {
            ttl_secs: DEFAULT_INVITE_TTL_SECS,
            confirm_secs: DEFAULT_CONFIRM_TTL_SECS,
            redeem_port: DEFAULT_REDEEM_PORT,
            bind: None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum InviteEnd {
    Granted {
        id: String,
        code: String,
        fingerprint: String,
        role: Role,
    },
    Denied,
    TimedOut,
    Expired,
    Rejected,
    Failed {
        message: String,
    },
}

pub struct RunningInvite {
    pub code: String,
    pub address: String,
    pub redeem_port: u16,
    pub role: Role,
    state: Arc<Mutex<State>>,
    join: Option<JoinHandle<InviteEnd>>,
}

impl RunningInvite {
    pub fn wait(mut self) -> Result<InviteEnd> {
        self.join
            .take()
            .ok_or_else(|| Error::new("io", "invite already waited"))?
            .join()
            .map_err(|_| Error::new("io", "invite thread failed"))
    }
}

impl Drop for RunningInvite {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            let mut state = lock(&self.state);
            if matches!(state.phase, Phase::Open) {
                state.deadline = Instant::now();
            }
            drop(state);
            let _ = join.join();
        }
    }
}

pub fn start(
    paths: &Paths,
    exe: &Path,
    role: Role,
    facts: &HostFacts,
    options: InviteOptions,
    confirm: ConfirmFn,
) -> Result<RunningInvite> {
    validate_ttl(options.ttl_secs, options.confirm_secs)?;
    if facts.hk.is_empty() {
        return Err(Error::new(
            "no_host_keys",
            "invite profile would have an empty host-key pin set",
        ));
    }
    for pin in &facts.hk {
        validate_host_pin(pin)?;
    }
    if facts.host_id.len() != 32 {
        return Err(Error::new("invalid_invite", "host_id is not set"));
    }
    let address = bootstrap_address(facts)?;
    let listeners = bind_listener(options.redeem_port, options.bind)?;
    let redeem_port = listeners
        .first()
        .and_then(|listener| listener.local_addr().ok())
        .map(|addr| addr.port())
        .ok_or_else(|| Error::new("io", "invite listener has no local port"))?;
    let secret = Secret::random()?;
    let bootstrap = Bootstrap {
        address: address.clone(),
        redeem_port,
        secret,
    };
    let code = bootstrap.encode()?;
    let ttl = Duration::from_secs(options.ttl_secs);
    let state = Arc::new(Mutex::new(State {
        secret: bootstrap.secret.clone(),
        deadline: Instant::now() + ttl,
        phase: Phase::Open,
        confirm: Some(confirm),
        confirm_timeout: Duration::from_secs(options.confirm_secs),
        committing: false,
        role,
        paths: paths.clone(),
        exe: exe.to_path_buf(),
        facts: facts.clone(),
        inflight: 0,
        pending_grant: None,
        recovery_until: None,
        outcome: None,
    }));
    for listener in &listeners {
        listener
            .set_nonblocking(true)
            .map_err(|error| Error::new("io", error.to_string()))?;
    }
    let worker_state = Arc::clone(&state);
    let join = thread::spawn(move || accept_loop(listeners, worker_state, ttl));
    Ok(RunningInvite {
        code,
        address,
        redeem_port,
        role,
        state,
        join: Some(join),
    })
}

enum Phase {
    Open,
    Confirming,
    Replay {
        public_key: String,
        response: Vec<u8>,
        left: u8,
    },
}

struct State {
    secret: Secret,
    deadline: Instant,
    phase: Phase,
    confirm: Option<ConfirmFn>,
    confirm_timeout: Duration,
    committing: bool,
    role: Role,
    paths: Paths,
    exe: PathBuf,
    facts: HostFacts,
    inflight: usize,
    pending_grant: Option<InviteEnd>,
    recovery_until: Option<Instant>,
    outcome: Option<InviteEnd>,
}

struct HostCtx {
    role: Role,
    paths: Paths,
    exe: PathBuf,
    facts: HostFacts,
}

fn lock(state: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|error| error.into_inner())
}

fn bind_listener(port: u16, explicit: Option<SocketAddr>) -> Result<Vec<TcpListener>> {
    if let Some(addr) = explicit {
        return TcpListener::bind(addr)
            .map(|listener| vec![listener])
            .map_err(|error| Error::new("io", format!("cannot bind invite listener: {error}")));
    }
    if port == 0 {
        return Err(Error::new("invalid_port", "redeem port must be non-zero"));
    }
    let mut listeners = Vec::new();
    let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    if let Ok(listener) = TcpListener::bind(v6) {
        listeners.push(listener);
    }
    let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    match TcpListener::bind(v4) {
        Ok(listener) => listeners.push(listener),
        Err(error) if listeners.is_empty() => {
            return Err(Error::new(
                "io",
                format!("cannot bind invite port {port}: {error}"),
            ));
        }
        Err(_) => {}
    }
    Ok(listeners)
}

fn accept_loop(listeners: Vec<TcpListener>, state: Arc<Mutex<State>>, ttl: Duration) -> InviteEnd {
    let mut threads = Vec::new();
    let started = Instant::now();
    loop {
        let stop = {
            let mut guard = lock(&state);
            if guard.outcome.is_some() {
                true
            } else if let Some(until) = guard.recovery_until {
                if Instant::now() >= until {
                    guard.outcome = guard.pending_grant.take().or_else(|| {
                        Some(InviteEnd::Failed {
                            message: "invite recovery ended without a saved grant".into(),
                        })
                    });
                    guard.secret.0.fill(0);
                    true
                } else {
                    false
                }
            } else if matches!(guard.phase, Phase::Open) && Instant::now() >= guard.deadline {
                guard.outcome = Some(InviteEnd::Expired);
                guard.secret.0.fill(0);
                true
            } else if matches!(guard.phase, Phase::Confirming)
                && !guard.committing
                && Instant::now() >= started + ttl + guard.confirm_timeout + Duration::from_secs(5)
            {
                guard.outcome = Some(InviteEnd::TimedOut);
                guard.secret.0.fill(0);
                true
            } else {
                false
            }
        };
        if stop {
            break;
        }
        if lock(&state).inflight >= MAX_CONCURRENT {
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        let mut accepted = false;
        let mut failed: Option<std::io::Error> = None;
        for listener in &listeners {
            match listener.accept() {
                Ok((stream, _)) => {
                    accepted = true;
                    if !try_acquire(&state) {
                        drop(stream);
                        continue;
                    }
                    let task_state = Arc::clone(&state);
                    threads.push(thread::spawn(move || {
                        let _slot = Inflight(&task_state);
                        if let Err(error) = handle_connection(stream, Arc::clone(&task_state)) {
                            eprintln!("luvia-host: invite connection closed: {error}");
                        }
                    }));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => failed = Some(error),
            }
        }
        if let Some(error) = failed {
            if !accepted {
                let mut guard = lock(&state);
                if guard.outcome.is_none() {
                    guard.outcome = Some(InviteEnd::Failed {
                        message: error.to_string(),
                    });
                }
                break;
            }
        }
        threads.retain(|handle| !handle.is_finished());
        if !accepted {
            thread::sleep(Duration::from_millis(20));
        }
    }
    for thread in threads {
        let _ = thread.join();
    }
    let mut guard = lock(&state);
    guard.secret.0.fill(0);
    guard.outcome.take().unwrap_or(InviteEnd::Expired)
}

struct Inflight<'a>(&'a Mutex<State>);

impl Drop for Inflight<'_> {
    fn drop(&mut self) {
        let mut guard = lock(self.0);
        guard.inflight = guard.inflight.saturating_sub(1);
    }
}

fn try_acquire(state: &Mutex<State>) -> bool {
    let mut guard = lock(state);
    if guard.outcome.is_some() || guard.inflight >= MAX_CONCURRENT {
        return false;
    }
    guard.inflight += 1;
    true
}

fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<State>>) -> Result<()> {
    // macOS accept() inherits the listener's nonblocking flag. Timeouts below
    // require a blocking socket; WouldBlock is not a peer disconnect.
    stream.set_nonblocking(false)?;
    let _ = stream.set_nodelay(true);
    let Some(mut channel) = establish(&mut stream, &state) else {
        return Ok(());
    };
    let frame = match read_frame(&mut stream, luvia_wire::MAX_FRAME_BODY, SUBMIT_TIMEOUT) {
        Ok(frame) => frame,
        Err(_) => return Ok(()),
    };
    let plain = match channel.open(&frame) {
        Ok(plain) => plain,
        Err(_) => return Ok(()),
    };
    let message = match luvia_wire::decode_client(&plain) {
        Ok(message) => message,
        Err(_) => {
            let reject = {
                let mut guard = lock(&state);
                if guard.outcome.is_none() && matches!(guard.phase, Phase::Open) {
                    guard.outcome = Some(InviteEnd::Rejected);
                    guard.secret.0.fill(0);
                    true
                } else {
                    false
                }
            };
            if reject {
                send_error(&mut stream, &mut channel, "rejected");
            }
            return Ok(());
        }
    };
    let (name, key) = match message {
        ClientMessage::Submit { name, key } => (name, key),
        ClientMessage::Receipt => return Ok(()),
    };
    match claim(&state, &name, &key) {
        Claim::Reply(code) => send_error(&mut stream, &mut channel, &code),
        Claim::Replay(response) => {
            if send_plaintext(&mut stream, &mut channel, &response).is_ok()
                && take_receipt(&mut stream, &mut channel)
            {
                finish_grant(&state);
            }
        }
        Claim::Confirm(device) => {
            let (confirm, ctx) = {
                let mut guard = lock(&state);
                let ctx = HostCtx {
                    role: guard.role,
                    paths: guard.paths.clone(),
                    exe: guard.exe.clone(),
                    facts: guard.facts.clone(),
                };
                (guard.confirm.take(), ctx)
            };
            run_confirmation(&mut stream, &mut channel, &state, device, confirm, ctx);
        }
    }
    Ok(())
}

enum Claim {
    Reply(String),
    Replay(Vec<u8>),
    Confirm(SubmittedDevice),
}

fn claim(state: &Mutex<State>, name: &str, key: &str) -> Claim {
    let parsed = submitted_device(name.to_string(), key.to_string());
    let mut guard = lock(state);
    if guard.outcome.is_some() {
        return Claim::Reply("used".into());
    }
    let recovery_over = guard
        .recovery_until
        .is_some_and(|until| Instant::now() >= until);
    match &mut guard.phase {
        Phase::Open => {
            if Instant::now() >= guard.deadline {
                guard.outcome = Some(InviteEnd::Expired);
                guard.secret.0.fill(0);
                return Claim::Reply("expired".into());
            }
            let device = match parsed {
                Ok(device) => device,
                Err(_) => {
                    guard.outcome = Some(InviteEnd::Rejected);
                    guard.secret.0.fill(0);
                    return Claim::Reply("rejected".into());
                }
            };
            guard.phase = Phase::Confirming;
            Claim::Confirm(device)
        }
        Phase::Confirming => Claim::Reply("used".into()),
        Phase::Replay {
            public_key,
            response,
            left,
        } => {
            if recovery_over {
                return Claim::Reply("used".into());
            }
            let Ok(device) = parsed else {
                return Claim::Reply("rejected".into());
            };
            if device.public_key != *public_key || *left == 0 {
                return Claim::Reply("used".into());
            }
            *left -= 1;
            Claim::Replay(response.clone())
        }
    }
}

fn run_confirmation(
    stream: &mut TcpStream,
    channel: &mut Channel,
    state: &Mutex<State>,
    device: SubmittedDevice,
    confirm: Option<ConfirmFn>,
    ctx: HostCtx,
) {
    let gone = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = stream.try_clone().ok().map(|cloned| {
        let gone = Arc::clone(&gone);
        let stop = Arc::clone(&stop);
        thread::spawn(move || watch_peer(cloned, &gone, &stop))
    });
    if watcher.is_none() {
        finish(
            state,
            InviteEnd::Failed {
                message: DISCONNECTED.into(),
            },
        );
        return;
    }
    let decision = match confirm {
        Some(confirm) => confirm(&device, ctx.role),
        None => Decision::Deny,
    };
    stop.store(true, Ordering::SeqCst);
    if let Some(watcher) = watcher {
        let _ = watcher.join();
    }
    let left = gone.load(Ordering::SeqCst) || socket_closed(stream, 0);
    if matches!(decision, Decision::Grant) {
        if lock(state).outcome.is_some() {
            return;
        }
        if left {
            finish(
                state,
                InviteEnd::Failed {
                    message: DISCONNECTED.into(),
                },
            );
            return;
        }
        commit_grant(stream, channel, state, &ctx, &device);
        return;
    }
    let (code, end) = match decision {
        Decision::Timeout => ("timeout", InviteEnd::TimedOut),
        Decision::Deny | Decision::Grant => ("denied", InviteEnd::Denied),
    };
    send_error(stream, channel, code);
    finish(state, end);
}

fn commit_grant(
    stream: &mut TcpStream,
    channel: &mut Channel,
    state: &Mutex<State>,
    ctx: &HostCtx,
    device: &SubmittedDevice,
) {
    {
        let mut guard = lock(state);
        if guard.outcome.is_some() {
            return;
        }
        guard.committing = true;
    }
    let (grant, profile) = match grant_submitted(&ctx.paths, &ctx.exe, ctx.role, &ctx.facts, device)
    {
        Ok(granted) => granted,
        Err(error) => {
            let code = if error.code == "duplicate_key" || error.code == "duplicate_name" {
                error.code
            } else {
                "failed"
            };
            send_error(stream, channel, code);
            finish(
                state,
                InviteEnd::Failed {
                    message: error.message,
                },
            );
            return;
        }
    };
    let plain = match luvia_wire::encode_grant(
        &profile,
        &grant.id,
        grant.role.as_str(),
        &grant.fingerprint,
    ) {
        Ok(plain) => plain,
        Err(_) => {
            let _ = grant::revoke_device(&ctx.paths, &grant.id);
            send_error(stream, channel, "failed");
            finish(
                state,
                InviteEnd::Failed {
                    message: "invite profile could not be encoded".into(),
                },
            );
            return;
        }
    };
    let end = InviteEnd::Granted {
        id: grant.id,
        code: profile,
        fingerprint: grant.fingerprint,
        role: grant.role,
    };
    {
        let mut guard = lock(state);
        if guard.outcome.is_some() {
            if let InviteEnd::Granted { id, .. } = &end {
                let _ = grant::revoke_device(&ctx.paths, id);
            }
            guard.committing = false;
            return;
        }
        guard.phase = Phase::Replay {
            public_key: device.public_key.clone(),
            response: plain.clone(),
            left: MAX_REPLAYS,
        };
        guard.pending_grant = Some(end);
        guard.recovery_until = Some(Instant::now() + RECOVERY_WAIT);
        guard.committing = false;
    }
    if send_plaintext(stream, channel, &plain).is_err() {
        return;
    }
    if take_receipt(stream, channel) {
        finish_grant(state);
    }
}

fn finish(state: &Mutex<State>, end: InviteEnd) {
    let mut guard = lock(state);
    if guard.outcome.is_none() {
        guard.outcome = Some(end);
    }
    guard.secret.0.fill(0);
    guard.committing = false;
}

fn finish_grant(state: &Mutex<State>) {
    let mut guard = lock(state);
    if guard.outcome.is_none() {
        guard.outcome = guard.pending_grant.take();
    }
    if guard.outcome.is_some() {
        guard.secret.0.fill(0);
    }
}

fn establish(stream: &mut TcpStream, state: &Mutex<State>) -> Option<Channel> {
    let first = read_frame(stream, luvia_wire::MAX_HANDSHAKE_BODY, HANDSHAKE_TIMEOUT).ok()?;
    let secret = lock(state).secret.clone();
    if lock(state).outcome.is_some() {
        return None;
    }
    let (reply, channel) = luvia_wire::respond(secret.as_bytes(), &first).ok()?;
    write_all_timeout(stream, &reply).ok()?;
    Some(channel)
}

fn grant_submitted(
    paths: &Paths,
    exe: &Path,
    role: Role,
    facts: &HostFacts,
    device: &SubmittedDevice,
) -> Result<(Grant, String)> {
    let key = parse_openssh_public_key(&device.public_key)?;
    let grant = grant::pair_device(paths, &device.name, role, &key, exe)?;
    if grant.fingerprint != device.fingerprint {
        let _ = grant::revoke_device(paths, &grant.id);
        return Err(Error::new(
            "invalid_invite",
            "granted fingerprint did not match the confirmed device",
        ));
    }
    let profile =
        match PairingPayload::from_grant(&grant, facts).and_then(|payload| payload.encode()) {
            Ok(profile) => profile,
            Err(error) => {
                let _ = grant::revoke_device(paths, &grant.id);
                return Err(error);
            }
        };
    Ok((grant, profile))
}

fn submitted_device(name: String, key: String) -> Result<SubmittedDevice> {
    grant::validate_device_name(&name)?;
    let parsed = parse_openssh_public_key(&key)?;
    crate::auth::require_ed25519(&parsed)?;
    let fingerprint = parsed.fingerprint()?;
    Ok(SubmittedDevice {
        name,
        fingerprint,
        public_key: key,
    })
}

fn send_error(stream: &mut TcpStream, channel: &mut Channel, code: &str) {
    if let Ok(plain) = luvia_wire::encode_error(code) {
        let _ = send_plaintext(stream, channel, &plain);
    }
}

fn send_plaintext(stream: &mut TcpStream, channel: &mut Channel, plain: &[u8]) -> Result<()> {
    let framed = channel
        .seal(plain)
        .map_err(|_| Error::new("invalid_invite", "invite seal failed"))?;
    write_all_timeout(stream, &framed)
}

fn take_receipt(stream: &mut TcpStream, channel: &mut Channel) -> bool {
    let Ok(frame) = read_frame(stream, luvia_wire::MAX_FRAME_BODY, RECEIPT_TIMEOUT) else {
        return false;
    };
    let Ok(plain) = channel.open(&frame) else {
        return false;
    };
    matches!(
        luvia_wire::decode_client(&plain),
        Ok(ClientMessage::Receipt)
    )
}

fn write_all_timeout(stream: &mut TcpStream, bytes: &[u8]) -> Result<()> {
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.write_all(bytes)?;
    stream.flush()?;
    Ok(())
}

enum ReadFail {
    Closed,
    Bad,
}

fn read_frame(
    stream: &mut TcpStream,
    max_body: usize,
    timeout: Duration,
) -> std::result::Result<Vec<u8>, ReadFail> {
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|_| ReadFail::Closed)?;
    let mut header = [0u8; 2];
    stream
        .read_exact(&mut header)
        .map_err(|_| ReadFail::Closed)?;
    let len = luvia_wire::body_len(header, max_body).map_err(|_| ReadFail::Bad)?;
    let mut frame = vec![0u8; 2 + len];
    frame[..2].copy_from_slice(&header);
    stream
        .read_exact(&mut frame[2..])
        .map_err(|_| ReadFail::Closed)?;
    Ok(frame)
}

fn watch_peer(stream: TcpStream, gone: &AtomicBool, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        if socket_closed(&stream, 200) {
            gone.store(true, Ordering::SeqCst);
            return;
        }
    }
}

fn socket_closed(stream: &TcpStream, wait_ms: i32) -> bool {
    let mut polled = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut polled, 1, wait_ms) };
    if ready == 0 {
        return false;
    }
    if ready < 0 {
        return std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted;
    }
    let events = polled.revents;
    if (events & (libc::POLLERR | libc::POLLNVAL)) != 0 {
        return true;
    }
    if (events & libc::POLLIN) != 0 {
        let mut buf = [0u8; 1];
        match stream.peek(&mut buf) {
            Ok(0) | Ok(_) => true,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                (events & libc::POLLHUP) != 0
            }
            Err(_) => true,
        }
    } else {
        (events & libc::POLLHUP) != 0
    }
}

pub fn validate_host_pin(pin: &str) -> Result<()> {
    let Some(body) = pin.strip_prefix("SHA256:") else {
        return Err(Error::new(
            "no_host_keys",
            "host key pin must be a SHA256 fingerprint",
        ));
    };
    if body.is_empty()
        || !body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'-' | b'_'))
    {
        return Err(Error::new("no_host_keys", "host key pin is not base64"));
    }
    let mut padded = body.to_string();
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    let bytes = STANDARD
        .decode(padded.as_bytes())
        .map_err(|_| Error::new("no_host_keys", "host key pin is not base64"))?;
    if bytes.len() != 32 {
        return Err(Error::new("no_host_keys", "host key pin must be 32 bytes"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin() -> String {
        let digest = [0x11u8; 32];
        format!(
            "SHA256:{}",
            base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest)
        )
    }

    fn facts() -> HostFacts {
        HostFacts {
            name: "studio".into(),
            user: "misaka".into(),
            port: 22,
            hints: vec!["127.0.0.1".into(), "192.168.1.20".into()],
            hk: vec![pin()],
            fqdn: Some("yui.java-tiyanki.ts.net".into()),
            bridge: "/usr/local/bin/luvia-host".into(),
            host_id: "ab".repeat(16),
        }
    }

    fn paths_in(dir: &std::path::Path) -> Paths {
        std::fs::create_dir_all(dir.join("ssh")).unwrap();
        Paths::from_parts(
            dir.join("host"),
            dir.join("ssh").join("authorized_keys"),
            dir.join("luvus"),
        )
    }

    struct Session {
        stream: TcpStream,
        channel: Channel,
    }

    impl Session {
        fn open(bootstrap: &Bootstrap, psk: &[u8; 32]) -> std::result::Result<Self, String> {
            let mut stream =
                TcpStream::connect((bootstrap.address.as_str(), bootstrap.redeem_port))
                    .map_err(|error| error.to_string())?;
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            stream.set_nodelay(true).unwrap();
            let (initiator, first) =
                luvia_wire::Initiator::start(psk).map_err(|error| error.to_string())?;
            stream
                .write_all(&first)
                .map_err(|error| error.to_string())?;
            stream.flush().unwrap();
            let reply = read_test_frame(&mut stream, luvia_wire::MAX_HANDSHAKE_BODY)?;
            let channel = initiator
                .finish(&reply)
                .map_err(|error| error.to_string())?;
            Ok(Self { stream, channel })
        }

        fn submit(
            &mut self,
            name: &str,
            key: &str,
        ) -> std::result::Result<luvia_wire::ServerMessage, String> {
            let plain = luvia_wire::encode_submit(name, key).map_err(|error| error.to_string())?;
            self.round_trip(&plain)
        }

        fn round_trip(
            &mut self,
            plain: &[u8],
        ) -> std::result::Result<luvia_wire::ServerMessage, String> {
            let sealed = self
                .channel
                .seal(plain)
                .map_err(|error| error.to_string())?;
            self.stream
                .write_all(&sealed)
                .map_err(|error| error.to_string())?;
            self.stream.flush().unwrap();
            let frame = read_test_frame(&mut self.stream, luvia_wire::MAX_FRAME_BODY)?;
            let opened = self
                .channel
                .open(&frame)
                .map_err(|error| error.to_string())?;
            luvia_wire::decode_server(&opened).map_err(|error| error.to_string())
        }

        fn receipt(&mut self) {
            let sealed = self.channel.seal(&luvia_wire::encode_receipt()).unwrap();
            let _ = self.stream.write_all(&sealed);
            let _ = self.stream.flush();
        }
    }

    fn read_test_frame(
        stream: &mut TcpStream,
        max_body: usize,
    ) -> std::result::Result<Vec<u8>, String> {
        let mut header = [0u8; 2];
        stream
            .read_exact(&mut header)
            .map_err(|_| "closed".to_string())?;
        let len = luvia_wire::body_len(header, max_body).map_err(|error| error.to_string())?;
        let mut frame = vec![0u8; 2 + len];
        frame[..2].copy_from_slice(&header);
        stream
            .read_exact(&mut frame[2..])
            .map_err(|_| "closed".to_string())?;
        Ok(frame)
    }

    fn local_invite(paths: &Paths, role: Role, confirm: ConfirmFn) -> RunningInvite {
        let mut host_facts = facts();
        host_facts.fqdn = None;
        host_facts.hints = vec!["127.0.0.1".into()];
        start(
            paths,
            Path::new("/usr/local/bin/luvia-host"),
            role,
            &host_facts,
            InviteOptions {
                ttl_secs: 30,
                confirm_secs: 15,
                redeem_port: 0,
                bind: Some("127.0.0.1:0".parse().unwrap()),
            },
            confirm,
        )
        .unwrap()
    }

    #[test]
    fn bootstrap_is_short_and_round_trips_without_host_pins() {
        let secret = Secret::from_bytes([0x11; 32]);
        let bootstrap = Bootstrap {
            address: "100.64.0.8".into(),
            redeem_port: 8742,
            secret,
        };
        let code = bootstrap.encode().unwrap();
        assert_eq!(
            code,
            "luvia3:ASImERERERERERERERERERERERERERERERERERERERERERExMDAuNjQuMC44"
        );
        assert!(code.len() <= 90, "{}", code.len());
        assert!(!code.contains("SHA256"));
        assert!(!code.contains("host"));
        let decoded = Bootstrap::decode(&code).unwrap();
        assert_eq!(decoded.address, "100.64.0.8");
        assert_eq!(decoded.redeem_port, 8742);
        assert_eq!(decoded.secret.as_bytes(), &[0x11; 32]);
        assert!(Bootstrap::decode("luvia2:aaaa").is_err());
    }

    #[test]
    fn usual_address_prefers_magicdns_then_tailnet() {
        let mut facts = facts();
        assert_eq!(
            bootstrap_address(&facts).unwrap(),
            "yui.java-tiyanki.ts.net"
        );
        facts.fqdn = None;
        facts.hints = vec!["192.168.1.20".into(), "100.64.0.8".into()];
        assert_eq!(bootstrap_address(&facts).unwrap(), "100.64.0.8");
        facts.hints = vec!["192.168.1.20".into()];
        assert_eq!(bootstrap_address(&facts).unwrap(), "192.168.1.20");
    }

    #[test]
    fn confirm_is_one_yes_for_the_displayed_device() {
        let fingerprint = "SHA256:ypeBEsobvcr6wjGzmiPcTaeG7/gUfE5yuYB3ha/uSLs";
        assert!(confirmation_grants("yes\n", fingerprint, Role::Controller));
        assert!(confirmation_grants(" YES ", fingerprint, Role::Observer));
        assert_eq!(
            decision_from_line(Some("yes"), fingerprint, Role::Controller),
            Decision::Grant
        );
        for line in ["", "y", "controller", "ypeBEs controller", "no"] {
            assert!(
                !confirmation_grants(line, fingerprint, Role::Controller),
                "{line}"
            );
            assert_eq!(
                decision_from_line(Some(line), fingerprint, Role::Controller),
                Decision::Deny
            );
        }
        assert!(!confirmation_grants("yes", "MD5:ab", Role::Controller));
        assert!(!confirmation_grants("yes", "SHA256:ab", Role::Controller));
        assert_eq!(
            decision_from_line(None, fingerprint, Role::Controller),
            Decision::Timeout
        );
    }

    #[test]
    fn wrong_psk_does_not_consume_and_plaintext_http_is_not_a_profile() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let running = local_invite(
            &paths,
            Role::Controller,
            Box::new(|device, role| {
                assert_eq!(role, Role::Controller);
                assert!(device.fingerprint.starts_with("SHA256:"));
                Decision::Deny
            }),
        );
        let bootstrap = Bootstrap::decode(&running.code).unwrap();
        let (_signing, line) = device_line(4);
        let mut http =
            TcpStream::connect((bootstrap.address.as_str(), bootstrap.redeem_port)).unwrap();
        http.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        http.write_all(
            b"POST /pair/invite HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\nAuthorization: Bearer AAAA\r\n\r\n{}",
        )
        .unwrap();
        let mut buf = Vec::new();
        let _ = http.read_to_end(&mut buf);
        assert!(
            !buf.windows(4).any(|window| window == b"HTTP"),
            "plaintext HTTP must not be answered"
        );
        assert!(!buf.windows(6).any(|window| window == b"luvia2"));
        assert!(Session::open(&bootstrap, &[0u8; 32]).is_err());
        let mut session = Session::open(&bootstrap, bootstrap.secret.as_bytes()).unwrap();
        let message = session.submit("phone", &line).unwrap();
        assert_eq!(
            message,
            luvia_wire::ServerMessage::Failed {
                code: "denied".into()
            }
        );
        assert!(matches!(running.wait().unwrap(), InviteEnd::Denied));
        assert!(grant::list_grants(&paths).unwrap().is_empty());
    }

    #[test]
    fn explicit_confirm_grants_profile_and_replay_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let (_signing, line) = device_line(8);
        let line_for_confirm = line.clone();
        let running = local_invite(
            &paths,
            Role::Observer,
            Box::new(move |device, role| {
                assert_eq!(role, Role::Observer);
                assert!(device
                    .public_key
                    .contains(line_for_confirm.split_whitespace().nth(1).unwrap()));
                assert!(!confirmation_grants(
                    "ypeBEs observer",
                    &device.fingerprint,
                    role
                ));
                assert!(confirmation_grants("yes", &device.fingerprint, role));
                Decision::Grant
            }),
        );
        let bootstrap = Bootstrap::decode(&running.code).unwrap();
        assert!(!running.code.contains("SHA256"));
        let mut session = Session::open(&bootstrap, bootstrap.secret.as_bytes()).unwrap();
        let granted = match session.submit("phone", &line).unwrap() {
            luvia_wire::ServerMessage::Granted(granted) => granted,
            other => panic!("expected grant, got {other:?}"),
        };
        assert!(granted.profile.starts_with("luvia2:"));
        let decoded = PairingPayload::decode(&granted.profile).unwrap();
        assert_eq!(decoded.role, Role::Observer);
        assert_eq!(decoded.hk, facts().hk);
        assert_eq!(decoded.user, "misaka");
        assert_eq!(grant::list_grants(&paths).unwrap().len(), 1);
        drop(session);

        let (_other_key, other_line) = device_line(9);
        let mut intruder = Session::open(&bootstrap, bootstrap.secret.as_bytes()).unwrap();
        assert_eq!(
            intruder.submit("other", &other_line).unwrap(),
            luvia_wire::ServerMessage::Failed {
                code: "used".into()
            }
        );
        assert_eq!(grant::list_grants(&paths).unwrap().len(), 1);

        let mut replay = Session::open(&bootstrap, bootstrap.secret.as_bytes()).unwrap();
        let again = match replay.submit("phone", &line).unwrap() {
            luvia_wire::ServerMessage::Granted(granted) => granted,
            other => panic!("expected replay, got {other:?}"),
        };
        assert_eq!(again.profile, granted.profile);
        assert_eq!(again.device_id, granted.device_id);
        replay.receipt();
        let grants = grant::list_grants(&paths).unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].role, Role::Observer);
        assert_eq!(decoded.device_key, grants[0].fingerprint);
        let keys = std::fs::read_to_string(&paths.authorized_keys).unwrap();
        assert!(keys.contains("bridge"));
        assert!(!keys.contains("account"));
        let end = running.wait().unwrap();
        match end {
            InviteEnd::Granted { role, .. } => assert_eq!(role, Role::Observer),
            other => panic!("expected grant, got {other:?}"),
        }
    }

    #[test]
    fn disconnect_before_confirmation_writes_no_grant() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let entered_flag = Arc::clone(&entered);
        let release_flag = Arc::clone(&release);
        let running = local_invite(
            &paths,
            Role::Controller,
            Box::new(move |_device, _role| {
                entered_flag.store(true, Ordering::SeqCst);
                while !release_flag.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(10));
                }
                thread::sleep(Duration::from_millis(250));
                Decision::Grant
            }),
        );
        let bootstrap = Bootstrap::decode(&running.code).unwrap();
        let (_signing, line) = device_line(6);
        let psk = *bootstrap.secret.as_bytes();
        let address = bootstrap.address.clone();
        let port = bootstrap.redeem_port;
        let worker = thread::spawn(move || {
            let mut session = Session::open(
                &Bootstrap {
                    address,
                    redeem_port: port,
                    secret: Secret::from_bytes(psk),
                },
                &psk,
            )
            .unwrap();
            let plain = luvia_wire::encode_submit("phone", &line).unwrap();
            let sealed = session.channel.seal(&plain).unwrap();
            session.stream.write_all(&sealed).unwrap();
            session.stream.flush().unwrap();
            while !entered.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(10));
            }
            drop(session);
            release.store(true, Ordering::SeqCst);
        });
        worker.join().unwrap();
        let end = running.wait().unwrap();
        match end {
            InviteEnd::Failed { message } => assert_eq!(message, DISCONNECTED),
            other => panic!("expected disconnect failure, got {other:?}"),
        }
        assert!(grant::list_grants(&paths).unwrap().is_empty());
    }

    #[test]
    fn role_field_in_submit_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let running = local_invite(
            &paths,
            Role::Observer,
            Box::new(|_device, _role| Decision::Grant),
        );
        let bootstrap = Bootstrap::decode(&running.code).unwrap();
        let (_signing, line) = device_line(3);
        let mut plain = luvia_wire::encode_submit("phone", &line).unwrap();
        plain.pop();
        plain.extend_from_slice(br#","role":"controller"}"#);
        let mut session = Session::open(&bootstrap, bootstrap.secret.as_bytes()).unwrap();
        let message = session.round_trip(&plain).unwrap();
        assert_eq!(
            message,
            luvia_wire::ServerMessage::Failed {
                code: "rejected".into()
            }
        );
        assert!(matches!(running.wait().unwrap(), InviteEnd::Rejected));
        assert!(grant::list_grants(&paths).unwrap().is_empty());
    }

    #[test]
    fn timeout_reply_writes_no_grant() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let running = local_invite(
            &paths,
            Role::Observer,
            Box::new(|_device, _role| Decision::Timeout),
        );
        let bootstrap = Bootstrap::decode(&running.code).unwrap();
        let (_signing, line) = device_line(5);
        let mut session = Session::open(&bootstrap, bootstrap.secret.as_bytes()).unwrap();
        assert_eq!(
            session.submit("phone", &line).unwrap(),
            luvia_wire::ServerMessage::Failed {
                code: "timeout".into()
            }
        );
        assert!(matches!(running.wait().unwrap(), InviteEnd::TimedOut));
        assert!(grant::list_grants(&paths).unwrap().is_empty());
    }

    fn device_line(seed: u8) -> (ed25519_dalek::SigningKey, String) {
        let signing = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        let line = crate::auth::openssh_pubkey_from_raw(&signing.verifying_key().to_bytes());
        (signing, line)
    }
}
