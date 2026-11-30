use std::collections::HashMap;
use std::io::BufReader;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::discovery::{self, Backend, DiscoveredSession};

use crate::endpoint::Evidence;
use crate::error::{Error, Result};
use crate::frames::{self, FrameError};
use crate::paths::Paths;
use crate::push::{self, WakeKind};
use crate::role::Role;
use crate::uhp::{self, MintedToken};
use crate::unique_json::parse_unique_value;

static STOP: AtomicBool = AtomicBool::new(false);

const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Re-mint before [`uhp::TOKEN_TTL_S`] (3600s). 2700s leaves a 15 minute margin.
const TOKEN_RENEW_AFTER: Duration = Duration::from_secs(uhp::TOKEN_TTL_S * 3 / 4);
/// A fresh snapshot can still fall behind the replay floor if the bus moves
/// faster than subscribe. Retry in-process, then reconnect with backoff.
const MAX_REPLAY_EXPIRY: u32 = 3;

pub fn run(paths: &Paths, interval_secs: u64) -> Result<()> {
    install_stop_handlers();
    let interval = Duration::from_secs(interval_secs.max(1));
    let mut backoff = BACKOFF_MIN;
    let mut statuses = HashMap::new();
    let mut had_prior = false;
    eprintln!("luvia-host watch: starting");
    while !stopped() {
        if let Some(session) = luvus_session(paths) {
            match watch_luvus(paths, &session, &mut statuses, &mut had_prior) {
                Ok(WatchExit::RenewTokens | WatchExit::Stopped) => {
                    backoff = BACKOFF_MIN;
                }
                Ok(WatchExit::Reconnect) => {
                    backoff = BACKOFF_MIN;
                    if !stopped() && luvus_session(paths).is_some() {
                        sleep_interruptible(BACKOFF_MIN);
                    }
                }
                Err(error) => {
                    eprintln!(
                        "luvia-host watch: Luvus disconnected ({}); backing off {}s",
                        error.message,
                        backoff.as_secs()
                    );
                    if stopped() {
                        break;
                    }
                    if luvus_session(paths).is_some() {
                        sleep_interruptible(backoff);
                        backoff = capped_backoff(backoff);
                    }
                }
            }
            continue;
        }
        if let Some(bin) = crate::herdr::resolve_bin() {
            backoff = BACKOFF_MIN;
            eprintln!("luvia-host watch: Luvus not running; polling herdr agent list");
            watch_herdr(paths, interval, &bin)?;
            continue;
        }
        eprintln!(
            "luvia-host watch: waiting for Luvus (backing off {}s)",
            backoff.as_secs()
        );
        sleep_interruptible(backoff);
        backoff = capped_backoff(backoff);
    }
    eprintln!("luvia-host watch: stopped");
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WatchExit {
    RenewTokens,
    Reconnect,
    Stopped,
}

fn watch_luvus(
    paths: &Paths,
    session: &DiscoveredSession,
    statuses: &mut HashMap<String, String>,
    had_prior: &mut bool,
) -> Result<WatchExit> {
    let caps = uhp::fetch_capabilities(&session.address, session.evidence)?;
    let session_token = if caps.needs_session_token() {
        Some(uhp::mint_token(
            &session.address,
            session.evidence,
            Role::session_scopes(),
        )?)
    } else {
        None
    };
    let action_token = match uhp::mint_token(
        &session.address,
        session.evidence,
        Role::Controller.action_scopes(),
    ) {
        Ok(token) => token,
        Err(error) => {
            if let Some(session_token) = &session_token {
                let _ = uhp::revoke_token(&session.address, session.evidence, &session_token.id);
            }
            return Err(error);
        }
    };
    let outcome = watch_luvus_with_tokens(
        paths,
        session,
        session_token.as_ref(),
        &action_token,
        statuses,
        had_prior,
    );
    if let Some(session_token) = &session_token {
        let _ = uhp::revoke_token(&session.address, session.evidence, &session_token.id);
    }
    let _ = uhp::revoke_token(&session.address, session.evidence, &action_token.id);
    outcome
}

fn watch_luvus_with_tokens(
    paths: &Paths,
    session: &DiscoveredSession,
    session_token: Option<&MintedToken>,
    action_token: &MintedToken,
    statuses: &mut HashMap<String, String>,
    had_prior: &mut bool,
) -> Result<WatchExit> {
    let session_secret = session_token.map(|token| token.secret.as_str());
    let action_secret = action_token.secret.as_str();
    let stream_secret = watch_method_secret("events.subscribe", session_secret, action_secret);
    let started = Instant::now();
    let mut replay_expiries = 0u32;
    'subscribe: loop {
        if stopped() {
            return Ok(WatchExit::Stopped);
        }
        if started.elapsed() >= TOKEN_RENEW_AFTER {
            return Ok(WatchExit::RenewTokens);
        }
        let seed = seed_watch(session, session_secret, action_secret);
        let after_sequence = seed.event_sequence;
        if seed.observed {
            if let Some(count) = reconcile_blocked(*had_prior, statuses, &seed.statuses) {
                push::wake(paths, WakeKind::Blocked, count);
            }
            *statuses = seed.statuses;
            *had_prior = true;
        }
        // Omitting `after_sequence` is live-only after the ack fence, so the
        // snapshot and the subscribe would drop events in between. Resume from
        // the snapshot sequence on startup, reconnect, and token renewal.
        let request = events_subscribe_request(stream_secret, after_sequence);
        let payload = serde_json::to_vec(&request)?;
        let stream = uhp::open_request_stream(&session.address, session.evidence, &payload)?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let mut reader = BufReader::new(stream);
        let mut saw_ack = false;
        while !stopped() {
            if started.elapsed() >= TOKEN_RENEW_AFTER {
                return Ok(WatchExit::RenewTokens);
            }
            match frames::read_frame(&mut reader) {
                Ok(frame) => {
                    let payload = strip_lf(&frame);
                    let Ok(value) = parse_unique_value(payload) else {
                        continue;
                    };
                    if !saw_ack {
                        if let Some(error) = value.get("error") {
                            if is_replay_expired(error) {
                                replay_expiries += 1;
                                eprintln!(
                                    "luvia-host watch: event replay expired; snapshotting again ({replay_expiries})"
                                );
                                if replay_expiries >= MAX_REPLAY_EXPIRY {
                                    return Ok(WatchExit::Reconnect);
                                }
                                continue 'subscribe;
                            }
                            let message = error
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("events.subscribe failed");
                            return Err(Error::new("backend_error", message));
                        }
                        saw_ack = true;
                        replay_expiries = 0;
                        continue;
                    }
                    if value.get("event").and_then(Value::as_str) == Some("events.resync_required")
                    {
                        return Ok(WatchExit::Reconnect);
                    }
                    handle_bus_event(
                        paths,
                        session,
                        session_secret,
                        action_secret,
                        statuses,
                        &value,
                    );
                }
                Err(FrameError::Timeout) => continue,
                Err(FrameError::Eof) | Err(FrameError::MissingLf) => {
                    return Ok(WatchExit::Reconnect);
                }
                Err(error) => return Err(error.into_error("events")),
            }
        }
        return Ok(WatchExit::Stopped);
    }
}

fn handle_bus_event(
    paths: &Paths,
    session: &DiscoveredSession,
    session_secret: Option<&str>,
    action_secret: &str,
    statuses: &mut HashMap<String, String>,
    value: &Value,
) {
    let Some(event) = value.get("event").and_then(Value::as_str) else {
        return;
    };
    let data = value.get("data").cloned().unwrap_or(Value::Null);
    match event {
        "pane.agent_status_changed" => {
            if apply_status_event(statuses, &data) {
                let count = blocked_count(statuses);
                push::wake(paths, WakeKind::Blocked, count);
            }
        }
        "task.done" => {
            if let Some(count) = tasks_all_done(session, session_secret, action_secret) {
                push::wake(paths, WakeKind::Done, count);
            }
        }
        _ => {}
    }
}

struct WatchSeed {
    statuses: HashMap<String, String>,
    event_sequence: Option<u64>,
    observed: bool,
}

fn seed_watch(
    session: &DiscoveredSession,
    session_secret: Option<&str>,
    action_secret: &str,
) -> WatchSeed {
    let mut event_sequence = None;
    if let Ok(snapshot) = unary(
        &session.address,
        session.evidence,
        watch_method_secret("session.snapshot", session_secret, action_secret),
        "session.snapshot",
        json!({}),
    ) {
        event_sequence = event_sequence_of(&snapshot);
        let statuses = statuses_from_snapshot(&snapshot);
        if !statuses.is_empty() {
            return WatchSeed {
                statuses,
                event_sequence,
                observed: true,
            };
        }
    }
    match unary(
        &session.address,
        session.evidence,
        watch_method_secret("agent.list", session_secret, action_secret),
        "agent.list",
        json!({}),
    ) {
        Ok(list) => WatchSeed {
            statuses: statuses_from_agents(&list),
            event_sequence,
            observed: true,
        },
        Err(_) if event_sequence.is_some() => WatchSeed {
            statuses: HashMap::new(),
            event_sequence,
            observed: true,
        },
        Err(_) => WatchSeed {
            statuses: HashMap::new(),
            event_sequence: None,
            observed: false,
        },
    }
}

fn tasks_all_done(
    session: &DiscoveredSession,
    session_secret: Option<&str>,
    action_secret: &str,
) -> Option<u32> {
    let value = unary(
        &session.address,
        session.evidence,
        watch_method_secret("task.list", session_secret, action_secret),
        "task.list",
        json!({}),
    )
    .ok()?;
    all_tasks_done(task_values(&value))
}

fn watch_herdr(paths: &Paths, interval: Duration, bin: &Path) -> Result<()> {
    let mut prev: HashMap<String, String> = HashMap::new();
    let mut seeded = false;
    while !stopped() {
        if luvus_session(paths).is_some() {
            return Ok(());
        }
        match herdr_agent_statuses(bin) {
            Ok(map) => {
                if seeded {
                    let newly_blocked = map.iter().any(|(id, status)| {
                        status == "blocked"
                            && prev.get(id).map(String::as_str).unwrap_or("") != "blocked"
                    });
                    if newly_blocked {
                        push::wake(paths, WakeKind::Blocked, blocked_count(&map));
                    }
                }
                prev = map;
                seeded = true;
            }
            Err(error) => {
                eprintln!(
                    "luvia-host watch: herdr agent list failed: {}",
                    error.message
                );
            }
        }
        sleep_interruptible(interval);
    }
    Ok(())
}

fn herdr_agent_statuses(bin: &Path) -> Result<HashMap<String, String>> {
    let output = Command::new(bin)
        .args(["agent", "list"])
        .output()
        .map_err(|error| Error::new("backend_error", error.to_string()))?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        return Err(Error::new("backend_error", message.trim().to_string()));
    }
    let value: Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| Error::new("backend_error", "herdr returned non-JSON"))?;
    Ok(statuses_from_agents(&value))
}

fn unary(
    path: &Path,
    evidence: Evidence,
    token: &str,
    method: &str,
    params: Value,
) -> Result<Value> {
    let request = json!({
        "id": format!("luvia-watch-{method}"),
        "method": method,
        "params": params,
        "auth": token,
    });
    let payload = serde_json::to_vec(&request)?;
    let stream = uhp::open_request_stream(path, evidence, &payload)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(stream);
    let text = frames::read_text_frame(&mut reader, "response")?;
    let value = parse_unique_value(text.as_bytes())?;
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("UHP request failed");
        return Err(Error::new("backend_error", message));
    }
    Ok(value)
}

pub(crate) fn apply_status_event(statuses: &mut HashMap<String, String>, data: &Value) -> bool {
    let Some(pane) = pane_id_of(data) else {
        return false;
    };
    let Some(status) = status_of(data) else {
        return false;
    };
    let previous = statuses.insert(pane.to_string(), status.to_string());
    status == "blocked" && previous.as_deref() != Some("blocked")
}

pub(crate) fn blocked_count(statuses: &HashMap<String, String>) -> u32 {
    statuses
        .values()
        .filter(|status| status.as_str() == "blocked")
        .count() as u32
}

pub(crate) fn statuses_from_snapshot(value: &Value) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let root = value.get("result").unwrap_or(value);
    let Some(workspaces) = root.get("workspaces").and_then(Value::as_array) else {
        return map;
    };
    for workspace in workspaces {
        let Some(tabs) = workspace.get("tabs").and_then(Value::as_array) else {
            continue;
        };
        for tab in tabs {
            let Some(panes) = tab.get("panes").and_then(Value::as_array) else {
                continue;
            };
            for pane in panes {
                if let (Some(id), Some(status)) = (pane_id_of(pane), status_of(pane)) {
                    map.insert(id.to_string(), status.to_string());
                }
            }
        }
    }
    map
}

pub(crate) fn statuses_from_agents(value: &Value) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let root = value.get("result").unwrap_or(value);
    let Some(agents) = root
        .get("agents")
        .and_then(Value::as_array)
        .or_else(|| value.get("agents").and_then(Value::as_array))
    else {
        return map;
    };
    for agent in agents {
        if let (Some(id), Some(status)) = (pane_id_of(agent), status_of(agent)) {
            map.insert(id.to_string(), status.to_string());
        }
    }
    map
}

pub(crate) fn task_values(value: &Value) -> Vec<Value> {
    let root = value.get("result").unwrap_or(value);
    root.get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn all_tasks_done(tasks: Vec<Value>) -> Option<u32> {
    if tasks.is_empty() {
        return None;
    }
    if tasks
        .iter()
        .all(|task| task.get("status").and_then(Value::as_str) == Some("done"))
    {
        Some(tasks.len() as u32)
    } else {
        None
    }
}

/// Session token when the Host still requires admin for snapshot and
/// subscribe; otherwise the action token. Every other watch method stays on
/// the action token so a read+admin session secret is never spent there.
pub(crate) fn watch_method_secret<'a>(
    method: &str,
    session_secret: Option<&'a str>,
    action_secret: &'a str,
) -> &'a str {
    if matches!(method, "session.snapshot" | "events.subscribe") {
        session_secret.unwrap_or(action_secret)
    } else {
        action_secret
    }
}

pub(crate) fn subscribe_params(after_sequence: Option<u64>) -> Value {
    match after_sequence {
        Some(sequence) => json!({ "after_sequence": sequence }),
        None => json!({}),
    }
}

pub(crate) fn events_subscribe_request(auth: &str, after_sequence: Option<u64>) -> Value {
    json!({
        "id": "luvia-watch-subscribe",
        "method": "events.subscribe",
        "params": subscribe_params(after_sequence),
        "auth": auth,
    })
}

pub(crate) fn event_sequence_of(value: &Value) -> Option<u64> {
    let root = value.get("result").unwrap_or(value);
    root.get("event_sequence").and_then(Value::as_u64)
}

/// `events.subscribe` ack when `after_sequence` is below the retained floor.
pub(crate) fn is_replay_expired(error: &Value) -> bool {
    let code = error.get("code").and_then(Value::as_str).unwrap_or("");
    if code == "resync_required" {
        return true;
    }
    error
        .get("message")
        .and_then(Value::as_str)
        .is_some_and(|message| message.contains("no longer retained"))
}

/// Blocked panes that appeared since the previous observation.
///
/// The first snapshot (`had_prior` false) does not wake for agents that are
/// already blocked. Reconnect, token renewal, and replay expiry pass the last
/// statuses so a transition that landed inside the new snapshot — and will
/// not be replayed — still wakes.
pub(crate) fn reconcile_blocked(
    had_prior: bool,
    previous: &HashMap<String, String>,
    current: &HashMap<String, String>,
) -> Option<u32> {
    if !had_prior {
        return None;
    }
    let newly_blocked = current.iter().any(|(id, status)| {
        status == "blocked" && previous.get(id).map(String::as_str) != Some("blocked")
    });
    if newly_blocked {
        Some(blocked_count(current))
    } else {
        None
    }
}

fn pane_id_of(value: &Value) -> Option<&str> {
    value
        .get("pane")
        .and_then(Value::as_str)
        .or_else(|| value.get("pane_id").and_then(Value::as_str))
        .or_else(|| value.get("id").and_then(Value::as_str))
}

fn status_of(value: &Value) -> Option<&str> {
    value
        .get("status")
        .and_then(Value::as_str)
        .or_else(|| value.get("agent_status").and_then(Value::as_str))
}

fn luvus_session(paths: &Paths) -> Option<DiscoveredSession> {
    let sessions = discovery::discover_running(paths).ok()?;
    sessions
        .into_iter()
        .filter(|session| session.backend == Backend::Luvus)
        .find(|session| session.default)
        .or_else(|| {
            discovery::discover_running(paths)
                .ok()?
                .into_iter()
                .find(|session| session.backend == Backend::Luvus)
        })
}

fn capped_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(BACKOFF_MAX)
}

fn sleep_interruptible(total: Duration) {
    let slice = Duration::from_millis(200);
    let start = std::time::Instant::now();
    while start.elapsed() < total && !stopped() {
        let remaining = total.saturating_sub(start.elapsed());
        std::thread::sleep(remaining.min(slice));
    }
}

fn stopped() -> bool {
    STOP.load(Ordering::SeqCst)
}

fn install_stop_handlers() {
    extern "C" fn handle_stop(_: libc::c_int) {
        STOP.store(true, Ordering::SeqCst);
    }
    unsafe {
        libc::signal(libc::SIGINT, handle_stop as *const () as libc::sighandler_t);
        libc::signal(
            libc::SIGTERM,
            handle_stop as *const () as libc::sighandler_t,
        );
    }
}

fn strip_lf(frame: &[u8]) -> &[u8] {
    frame.strip_suffix(b"\n").unwrap_or(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_watch_counts_blocked_and_new_transitions() {
        let mut statuses = HashMap::new();
        statuses.insert("7".into(), "idle".into());
        statuses.insert("8".into(), "working".into());
        assert_eq!(blocked_count(&statuses), 0);
        assert!(apply_status_event(
            &mut statuses,
            &json!({ "pane": "7", "status": "blocked" })
        ));
        assert_eq!(blocked_count(&statuses), 1);
        assert!(!apply_status_event(
            &mut statuses,
            &json!({ "pane": "7", "status": "blocked" })
        ));
        assert!(apply_status_event(
            &mut statuses,
            &json!({ "pane": "8", "status": "blocked" })
        ));
        assert_eq!(blocked_count(&statuses), 2);
    }

    #[test]
    fn push_watch_seeds_from_snapshot_and_agent_list() {
        let snapshot = json!({
            "result": {
                "workspaces": [{
                    "tabs": [{
                        "panes": [
                            { "pane_id": "7", "agent_status": "blocked" },
                            { "pane_id": "8", "agent_status": "idle" }
                        ]
                    }]
                }]
            }
        });
        let map = statuses_from_snapshot(&snapshot);
        assert_eq!(blocked_count(&map), 1);
        let agents = json!({
            "result": {
                "type": "agent_list",
                "agents": [
                    { "pane": "w1:p1", "agent_status": "blocked" },
                    { "id": "w1:p2", "status": "idle" }
                ]
            }
        });
        let map = statuses_from_agents(&agents);
        assert_eq!(blocked_count(&map), 1);
        assert!(map.contains_key("w1:p1"));
    }

    #[test]
    fn push_watch_done_requires_nonempty_all_done_board() {
        assert_eq!(all_tasks_done(vec![]), None);
        assert_eq!(
            all_tasks_done(vec![json!({"id":"t1","status":"done"})]),
            Some(1)
        );
        assert_eq!(
            all_tasks_done(vec![
                json!({"id":"t1","status":"done"}),
                json!({"id":"t2","status":"running"})
            ]),
            None
        );
        let listed = json!({"result":{"type":"task_list","tasks":[{"id":"t1","status":"done"}]}});
        assert_eq!(all_tasks_done(task_values(&listed)), Some(1));
    }

    #[test]
    fn push_watch_backoff_caps_at_sixty_seconds() {
        assert_eq!(
            capped_backoff(Duration::from_secs(2)),
            Duration::from_secs(4)
        );
        assert_eq!(
            capped_backoff(Duration::from_secs(32)),
            Duration::from_secs(60)
        );
        assert_eq!(
            capped_backoff(Duration::from_secs(60)),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn push_watch_resumes_subscribe_from_snapshot_sequence() {
        let snapshot = json!({
            "result": {
                "type": "session_snapshot",
                "event_sequence": 41,
                "workspaces": [{
                    "tabs": [{
                        "panes": [
                            { "pane_id": "7", "agent_status": "working" }
                        ]
                    }]
                }]
            }
        });
        let sequence = event_sequence_of(&snapshot);
        assert_eq!(sequence, Some(41));
        let params = subscribe_params(sequence);
        assert_eq!(params, json!({ "after_sequence": 41 }));
        assert!(params.get("where").is_none());

        let mut statuses = statuses_from_snapshot(&snapshot);
        assert_eq!(blocked_count(&statuses), 0);
        // Sequence 42 is past the snapshot fence, so replay delivers it and
        // the gap between snapshot and subscribe still wakes.
        assert!(apply_status_event(
            &mut statuses,
            &json!({ "pane": "7", "status": "blocked" })
        ));
        assert_eq!(blocked_count(&statuses), 1);

        let unfenced = json!({ "result": { "workspaces": [] } });
        assert_eq!(event_sequence_of(&unfenced), None);
        assert_eq!(subscribe_params(None), json!({}));
    }

    #[test]
    fn push_watch_reconciles_blocked_missed_between_observations() {
        let previous = HashMap::from([
            ("7".into(), "working".into()),
            ("8".into(), "blocked".into()),
        ]);
        let current = HashMap::from([
            ("7".into(), "blocked".into()),
            ("8".into(), "blocked".into()),
            ("9".into(), "idle".into()),
        ]);
        // Startup has no previous observation. Already-blocked agents are not a missed wake.
        assert_eq!(reconcile_blocked(false, &HashMap::new(), &current), None);
        // Reconnect, token renewal, or a snapshot taken after replay expiry:
        // pane 7 became blocked inside the new fence and will not be replayed.
        assert_eq!(reconcile_blocked(true, &previous, &current), Some(2));
        assert_eq!(reconcile_blocked(true, &current, &current), None);
        let idle = HashMap::from([("7".into(), "idle".into()), ("8".into(), "idle".into())]);
        assert_eq!(reconcile_blocked(true, &current, &idle), None);

        // The snapshot state is applied before replay. A repeated blocked
        // event at the same pane does not wake a second time.
        let mut statuses = current;
        assert!(!apply_status_event(
            &mut statuses,
            &json!({ "pane": "7", "status": "blocked" })
        ));
    }

    #[test]
    fn push_watch_replay_expiry_is_not_a_fatal_subscribe_error() {
        let expired = json!({
            "code": "resync_required",
            "message": "requested event history is no longer retained",
            "sequence": 90
        });
        assert!(is_replay_expired(&expired));
        let message_only = json!({
            "message": "requested event history is no longer retained"
        });
        assert!(is_replay_expired(&message_only));
        let denied = json!({
            "code": "forbidden",
            "message": "auth token scope denied"
        });
        assert!(!is_replay_expired(&denied));
        let malformed = json!({
            "code": "invalid_params",
            "message": "runtime event subscription accepts only after_sequence"
        });
        assert!(!is_replay_expired(&malformed));
    }

    #[test]
    fn push_watch_preserves_session_and_action_token_paths() {
        let session = "luv_session";
        let action = "luv_action";
        // Pre-0.13.4 mints a read+admin session token for these two methods only.
        assert_eq!(
            watch_method_secret("session.snapshot", Some(session), action),
            session
        );
        assert_eq!(
            watch_method_secret("events.subscribe", Some(session), action),
            session
        );
        let legacy = events_subscribe_request(
            watch_method_secret("events.subscribe", Some(session), action),
            Some(41),
        );
        assert_eq!(legacy["method"], "events.subscribe");
        assert_eq!(legacy["auth"], session);
        assert_eq!(legacy["params"], json!({ "after_sequence": 41 }));

        // 0.13.4+ advertises both as scope=read, so the action token is enough.
        assert_eq!(
            watch_method_secret("session.snapshot", None, action),
            action
        );
        assert_eq!(
            watch_method_secret("events.subscribe", None, action),
            action
        );
        let current = events_subscribe_request(
            watch_method_secret("events.subscribe", None, action),
            Some(7),
        );
        assert_eq!(current["auth"], action);
        assert_eq!(current["params"]["after_sequence"], 7);

        // Role action scopes stay on agent.list / task.list even if a session token exists.
        assert_eq!(
            watch_method_secret("agent.list", Some(session), action),
            action
        );
        assert_eq!(
            watch_method_secret("task.list", Some(session), action),
            action
        );
        assert_eq!(watch_method_secret("agent.list", None, action), action);
    }
}
