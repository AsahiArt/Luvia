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

//! Phone flows against the host invite listener and a Tailscale-shaped SSH
//! server: `none` auth, the Tailscale SSH auth-banner check URL, and
//! `luvia-host account`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use luvia_host::grant::list_grants;
use luvia_host::hostinfo::HostFacts;
use luvia_host::invite::{confirmation_grants, start, Decision, InviteOptions, SubmittedDevice};
use luvia_host::paircode::PairingPayload;
use luvia_host::paths::Paths;
use luvia_host::role::Role;
use luvia_transport::{
    generate_device_key, observe_account_host_key, redeem_invite, AccountSession, CheckForwarder,
    TransportError, ACCOUNT_COMMAND,
};
use russh::keys::{HashAlg, PrivateKey};
use russh::server::{Auth, Handler, Msg, Session};
use russh::{server, Channel, ChannelId, MethodKind, MethodSet};

fn block_on<T>(fut: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(fut)
}

fn fingerprint(key: &PrivateKey) -> String {
    format!("{}", key.public_key().fingerprint(HashAlg::Sha256))
}

struct RecordedUrls {
    urls: Mutex<Vec<String>>,
}

impl CheckForwarder for RecordedUrls {
    fn forward_check_url(&self, url: String) {
        self.urls
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(url);
    }
}

struct AccountServer {
    banner: Option<String>,
    keyboard: bool,
    auth_delay: Duration,
    none_calls: Arc<AtomicUsize>,
    password_calls: Arc<AtomicUsize>,
    publickey_calls: Arc<AtomicUsize>,
    commands: Arc<Mutex<Vec<Vec<u8>>>>,
    pending: HashMap<ChannelId, Vec<u8>>,
}

impl Handler for AccountServer {
    type Error = russh::Error;

    async fn authentication_banner(&mut self) -> Result<Option<String>, Self::Error> {
        Ok(self.banner.clone())
    }

    async fn auth_none(&mut self, user: &str) -> Result<Auth, Self::Error> {
        self.none_calls.fetch_add(1, Ordering::SeqCst);
        if !self.auth_delay.is_zero() {
            tokio::time::sleep(self.auth_delay).await;
        }
        if user != "phone" {
            return Ok(Auth::reject());
        }
        if self.keyboard {
            let mut methods = MethodSet::empty();
            methods.push(MethodKind::KeyboardInteractive);
            return Ok(Auth::Reject {
                proceed_with_methods: Some(methods),
                partial_success: false,
            });
        }
        Ok(Auth::Accept)
    }

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        self.password_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Auth::reject())
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        _public_key: &russh::keys::PublicKey,
    ) -> Result<Auth, Self::Error> {
        self.publickey_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Auth::reject())
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        user: &str,
        _submethods: &str,
        response: Option<russh::server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        if user != "phone" {
            return Ok(Auth::reject());
        }
        let Some(response) = response else {
            return Ok(Auth::Partial {
                name: Cow::Borrowed("Tailscale SSH"),
                instructions: Cow::Borrowed(
                    "To authenticate, visit: https://login.tailscale.com/a/checkCODE\nhttps://evil.example/a/no",
                ),
                prompts: Cow::Borrowed(&CHECK_PROMPTS),
            });
        };
        let answers: Vec<_> = response.collect();
        if answers.iter().all(|answer| answer.is_empty()) {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.commands
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(data.to_vec());
        if data == ACCOUNT_COMMAND.as_bytes() {
            session.channel_success(channel)?;
        } else {
            session.channel_failure(channel)?;
        }
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let buf = self.pending.entry(channel).or_default();
        buf.extend_from_slice(data);
        let Some(pos) = buf.iter().position(|byte| *byte == b'\n') else {
            return Ok(());
        };
        let frame: Vec<u8> = buf.drain(..=pos).collect();
        let text = String::from_utf8_lossy(&frame);
        if text.contains("\"operation\":\"discover\"") && !text.contains("\"role\"") {
            session.data(channel, b"{\"version\":1,\"sessions\":[]}\n".to_vec())?;
        } else {
            session.data(
                channel,
                br#"{"version":1,"error":{"code":"invalid_prelude","message":"no"}}"#.to_vec(),
            )?;
            session.data(channel, b"\n".to_vec())?;
        }
        Ok(())
    }
}

const CHECK_PROMPTS: [(Cow<'static, str>, bool); 1] = [(
    Cow::Borrowed("https://login.tailscale.com/admin/machines/node"),
    false,
)];

struct ServerHandles {
    port: u16,
    fingerprint: String,
    none_calls: Arc<AtomicUsize>,
    password_calls: Arc<AtomicUsize>,
    publickey_calls: Arc<AtomicUsize>,
    commands: Arc<Mutex<Vec<Vec<u8>>>>,
}

async fn start_account_server(
    keyboard: bool,
    auth_delay: Duration,
    banner: Option<String>,
) -> ServerHandles {
    let host = generate_device_key().unwrap();
    let host_key = PrivateKey::from_openssh(&host.private_key_openssh).unwrap();
    let fingerprint = fingerprint(&host_key);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let config = Arc::new(server::Config {
        auth_rejection_time: Duration::from_millis(1),
        auth_rejection_time_initial: Some(Duration::ZERO),
        inactivity_timeout: None,
        keys: vec![host_key],
        ..Default::default()
    });
    let none_calls = Arc::new(AtomicUsize::new(0));
    let password_calls = Arc::new(AtomicUsize::new(0));
    let publickey_calls = Arc::new(AtomicUsize::new(0));
    let commands = Arc::new(Mutex::new(Vec::new()));
    let none_calls_task = Arc::clone(&none_calls);
    let password_calls_task = Arc::clone(&password_calls);
    let publickey_calls_task = Arc::clone(&publickey_calls);
    let commands_task = Arc::clone(&commands);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let config = Arc::clone(&config);
            let handler = AccountServer {
                banner: banner.clone(),
                keyboard,
                auth_delay,
                none_calls: Arc::clone(&none_calls_task),
                password_calls: Arc::clone(&password_calls_task),
                publickey_calls: Arc::clone(&publickey_calls_task),
                commands: Arc::clone(&commands_task),
                pending: HashMap::new(),
            };
            tokio::spawn(async move {
                let _ = server::run_stream(config, stream, handler).await;
            });
        }
    });
    ServerHandles {
        port,
        fingerprint,
        none_calls,
        password_calls,
        publickey_calls,
        commands,
    }
}

#[test]
fn observe_does_not_authenticate_and_connect_requires_the_pin() {
    block_on(async {
        let server = start_account_server(
            false,
            Duration::ZERO,
            Some(
                "visit https://login.tailscale.com/a/bannerCODE\nhttp://login.tailscale.com/a/no"
                    .into(),
            ),
        )
        .await;
        let seen = observe_account_host_key("127.0.0.1".into(), server.port, 5_000)
            .await
            .unwrap();
        assert_eq!(seen, server.fingerprint);
        assert_eq!(server.none_calls.load(Ordering::SeqCst), 0);

        let empty = AccountSession::connect(
            "127.0.0.1".into(),
            server.port,
            "phone".into(),
            String::new(),
            Box::new(RecordedUrls {
                urls: Mutex::new(Vec::new()),
            }),
            5_000,
        )
        .await
        .unwrap_err();
        assert!(matches!(empty, TransportError::HostKeyPinRequired));
        assert_eq!(server.none_calls.load(Ordering::SeqCst), 0);

        let wrong = AccountSession::connect(
            "127.0.0.1".into(),
            server.port,
            "phone".into(),
            "SHA256:ypeBEsobvcr6wjGzmiPcTaeG7/gUfE5yuYB3ha/uSLs".into(),
            Box::new(RecordedUrls {
                urls: Mutex::new(Vec::new()),
            }),
            5_000,
        )
        .await
        .unwrap_err();
        assert!(matches!(wrong, TransportError::HostKeyMismatch { .. }));
        assert_eq!(server.none_calls.load(Ordering::SeqCst), 0);

        let urls = Arc::new(RecordedUrls {
            urls: Mutex::new(Vec::new()),
        });
        let session = AccountSession::connect(
            "127.0.0.1".into(),
            server.port,
            "phone".into(),
            seen,
            Box::new(SharedUrls(Arc::clone(&urls))),
            5_000,
        )
        .await
        .unwrap();
        assert_eq!(session.host_key_fingerprint(), server.fingerprint);
        assert_eq!(server.none_calls.load(Ordering::SeqCst), 1);
        assert_eq!(server.password_calls.load(Ordering::SeqCst), 0);
        assert_eq!(server.publickey_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            urls.urls.lock().unwrap().as_slice(),
            ["https://login.tailscale.com/a/bannerCODE"]
        );
        session.probe(5_000).await.unwrap();
        let channel = session.resume(5_000).await.unwrap();
        channel
            .write(b"{\"version\":1,\"operation\":\"discover\"}\n".to_vec())
            .await
            .unwrap();
        let read = channel.read(1024).await.unwrap();
        let text = String::from_utf8(read.data).unwrap();
        assert!(text.contains("\"sessions\""));
        channel.shutdown().await.unwrap();
        let commands = server.commands.lock().unwrap().clone();
        assert!(commands
            .iter()
            .all(|command| command == ACCOUNT_COMMAND.as_bytes()));
        assert!(commands.len() >= 2);
        session.shutdown().await.unwrap();
    });
}

struct SharedUrls(Arc<RecordedUrls>);

impl CheckForwarder for SharedUrls {
    fn forward_check_url(&self, url: String) {
        self.0.forward_check_url(url);
    }
}

#[test]
fn keyboard_check_url_is_forwarded_and_auth_stays_none() {
    block_on(async {
        let server = start_account_server(true, Duration::ZERO, None).await;
        let urls = Arc::new(RecordedUrls {
            urls: Mutex::new(Vec::new()),
        });
        let session = AccountSession::connect(
            "127.0.0.1".into(),
            server.port,
            "phone".into(),
            server.fingerprint.clone(),
            Box::new(SharedUrls(Arc::clone(&urls))),
            5_000,
        )
        .await
        .unwrap();
        let forwarded = urls.urls.lock().unwrap().clone();
        assert!(forwarded.contains(&"https://login.tailscale.com/a/checkCODE".to_string()));
        assert!(forwarded.contains(&"https://login.tailscale.com/admin/machines/node".to_string()));
        assert!(forwarded
            .iter()
            .all(|url| url.starts_with("https://login.tailscale.com/")));
        assert_eq!(server.password_calls.load(Ordering::SeqCst), 0);
        assert_eq!(server.publickey_calls.load(Ordering::SeqCst), 0);
        session.probe(5_000).await.unwrap();
        session.shutdown().await.unwrap();
    });
}

#[test]
fn account_connect_timeout_is_bounded_and_drop_cancels() {
    block_on(async {
        let server = start_account_server(false, Duration::from_secs(2), None).await;
        let started = std::time::Instant::now();
        let err = AccountSession::connect(
            "127.0.0.1".into(),
            server.port,
            "phone".into(),
            server.fingerprint.clone(),
            Box::new(RecordedUrls {
                urls: Mutex::new(Vec::new()),
            }),
            400,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, TransportError::Io { ref reason } if reason == "account timeout"),
            "{err:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));

        let hanging = start_account_server(true, Duration::from_secs(30), None).await;
        let task = tokio::spawn(AccountSession::connect(
            "127.0.0.1".into(),
            hanging.port,
            "phone".into(),
            hanging.fingerprint.clone(),
            Box::new(RecordedUrls {
                urls: Mutex::new(Vec::new()),
            }),
            30_000,
        ));
        tokio::time::sleep(Duration::from_millis(150)).await;
        task.abort();
        let _ = task.await;
        let seen = observe_account_host_key("127.0.0.1".into(), hanging.port, 5_000)
            .await
            .unwrap();
        assert_eq!(seen, hanging.fingerprint);
    });
}

#[test]
fn redeem_invite_returns_a_pinned_profile_from_the_host() {
    block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let pin = "SHA256:ypeBEsobvcr6wjGzmiPcTaeG7/gUfE5yuYB3ha/uSLs".to_string();
        let facts = HostFacts {
            name: "studio".into(),
            user: "misaka".into(),
            port: 22,
            hints: vec!["127.0.0.1".into()],
            hk: vec![pin.clone()],
            fqdn: None,
            bridge: "/usr/local/bin/luvia-host".into(),
            host_id: "ab".repeat(16),
        };
        let device = generate_device_key().unwrap();
        let running = start(
            &paths,
            Path::new("/usr/local/bin/luvia-host"),
            Role::Observer,
            &facts,
            InviteOptions {
                ttl_secs: 30,
                confirm_secs: 15,
                redeem_port: 0,
                bind: Some("127.0.0.1:0".parse().unwrap()),
            },
            Box::new(|device: &SubmittedDevice, role| {
                assert_eq!(role, Role::Observer);
                assert!(confirmation_grants("yes", &device.fingerprint, role));
                assert!(!confirmation_grants("", &device.fingerprint, role));
                Decision::Grant
            }),
        )
        .unwrap();
        let uri = running.code.clone();
        assert!(uri.starts_with("luvia3:"));
        assert!(!uri.contains("SHA256"));
        let grant = redeem_invite(
            uri.clone(),
            "phone".into(),
            device.public_key.authorized_keys.clone(),
            10_000,
        )
        .await
        .unwrap();
        assert!(grant.profile.starts_with("luvia2:"));
        assert!(!grant.profile.contains(&uri["luvia3:".len()..]));
        assert_eq!(grant.role, "observer");
        assert_eq!(grant.fingerprint, device.public_key.fingerprint);
        let decoded = PairingPayload::decode(&grant.profile).unwrap();
        assert_eq!(decoded.hk, vec![pin]);
        assert_eq!(decoded.device_id, grant.device_id);
        assert_eq!(decoded.role, Role::Observer);
        assert_eq!(list_grants(&paths).unwrap().len(), 1);
        let end = running.wait().unwrap();
        assert!(matches!(
            end,
            luvia_host::invite::InviteEnd::Granted {
                role: Role::Observer,
                ..
            }
        ));

        let denied = start(
            &paths,
            Path::new("/usr/local/bin/luvia-host"),
            Role::Controller,
            &facts,
            InviteOptions {
                ttl_secs: 30,
                confirm_secs: 15,
                redeem_port: 0,
                bind: Some("127.0.0.1:0".parse().unwrap()),
            },
            Box::new(|_device, role| {
                assert_eq!(role, Role::Controller);
                Decision::Deny
            }),
        )
        .unwrap();
        let other = generate_device_key().unwrap();
        let err = redeem_invite(
            denied.code.clone(),
            "other-phone".into(),
            other.public_key.authorized_keys,
            10_000,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, TransportError::InviteFailed { ref code } if code == "denied"),
            "{err:?}"
        );
        let shown = format!("{err}{err:?}");
        assert!(!shown.contains(&denied.code));
        assert!(matches!(
            denied.wait().unwrap(),
            luvia_host::invite::InviteEnd::Denied
        ));
        assert_eq!(list_grants(&paths).unwrap().len(), 1);
    });
}

fn paths_in(dir: &Path) -> Paths {
    std::fs::create_dir_all(dir.join("ssh")).unwrap();
    Paths::from_parts(
        dir.join("host"),
        dir.join("ssh").join("authorized_keys"),
        dir.join("luvus"),
    )
}
