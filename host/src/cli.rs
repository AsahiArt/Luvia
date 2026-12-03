use std::fs;
use std::io::{self, IsTerminal, Read, Write};

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::error::{Error, Result};
use crate::grant::{self, PublicGrant};
use crate::hostinfo::HostFacts;
use crate::paircode::{self, PairingPayload};
use crate::paths::Paths;
use crate::role::Role;
use crate::sshkey::parse_openssh_public_key;

/// Owner-local companion for Luvia on macOS and Linux.
///
/// Pair devices with one OpenSSH public key. sshd then runs
/// `luvia-host bridge` through a `restrict` forced command.
/// The bridge discovers running Luvus sessions and proxies one UHP connection
/// after minting a short-lived delegated token for the device's role.
///
/// Windows is not supported.
#[derive(Debug, Parser)]
#[command(
    name = "luvia-host",
    version,
    about = "Pair SSH devices and bridge Luvus UHP over a forced command (macOS and Linux only; Windows is not supported)"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Grant a device. With `--key` or a piped key, install that key now.
    /// On a terminal with no key, show a one-time invitation QR instead.
    Pair {
        /// Human-readable device name stored with the grant.
        /// Not used for an invitation; the phone sends its own name.
        #[arg(long)]
        name: Option<String>,
        /// Observer (read) or controller (read, workspace, agent, terminal, orchestration)
        #[arg(long, value_enum, default_value = "observer")]
        role: Role,
        /// OpenSSH public key. Omit it on a terminal to start an invitation QR.
        /// Omit it on a pipe to read the key from stdin.
        #[arg(long, value_name = "OPENSSH_PUBLIC_KEY")]
        key: Option<String>,
        /// Reachable host address, best-first. Repeatable. Overrides auto-detection.
        #[arg(long = "address", value_name = "ADDR")]
        addresses: Vec<String>,
        /// SSH port. Overrides sshd_config / default 22.
        #[arg(long)]
        port: Option<u16>,
        /// MagicDNS name, for example `yui.java-tiyanki.ts.net`. sing-box has no
        /// tailscale CLI, so this is the only way to put an FQDN in the pairing code.
        #[arg(long = "tailnet-name", value_name = "FQDN")]
        tailnet_name: Option<String>,
        /// Do not print the Unicode QR block
        #[arg(long)]
        no_qr: bool,
        /// Emit JSON `{"id","code","payload"}` instead of human output
        #[arg(long)]
        json: bool,
        /// Mint a one-time 6-digit LAN code and wait for the phone to redeem it
        #[arg(long = "short")]
        short_code: bool,
        /// Redeem window in seconds, from 60 to 120
        #[arg(long, default_value_t = crate::shortcode::DEFAULT_SHORT_TTL_SECS)]
        short_ttl: u64,
        /// Port for POST /pair/redeem
        #[arg(long, default_value_t = crate::shortcode::DEFAULT_SHORT_REDEEM_PORT)]
        short_port: u16,
        /// Host-first invitation, also the default on a terminal when `--key`
        /// is omitted. The QR carries only an address, port, and one-use
        /// secret. The phone submits a device key; this terminal confirms the
        /// fingerprint and the host-assigned role before any grant.
        #[arg(long)]
        invite: bool,
        /// Invitation lifetime in seconds, from 30 to 300
        #[arg(long, default_value_t = crate::invite::DEFAULT_INVITE_TTL_SECS)]
        invite_ttl: u64,
        /// Seconds to wait for the confirmation phrase, from 15 to 180
        #[arg(long, default_value_t = crate::invite::DEFAULT_CONFIRM_TTL_SECS)]
        confirm_ttl: u64,
        /// TCP port the phone uses to submit its device key
        #[arg(long, default_value_t = crate::invite::DEFAULT_REDEEM_PORT)]
        invite_port: u16,
    },
    /// Re-print the pairing QR and luvia2: payload for an existing grant
    PairCode {
        /// Device id printed by `pair`
        id: String,
        /// Reachable host address, best-first. Repeatable. Overrides auto-detection.
        #[arg(long = "address", value_name = "ADDR")]
        addresses: Vec<String>,
        /// SSH port. Overrides sshd_config / default 22.
        #[arg(long)]
        port: Option<u16>,
        /// MagicDNS name. Without it the code only carries 100.x and LAN hints.
        #[arg(long = "tailnet-name", value_name = "FQDN")]
        tailnet_name: Option<String>,
        /// Do not print the Unicode QR block
        #[arg(long)]
        no_qr: bool,
        /// Emit JSON `{"id","code","payload"}` instead of human output
        #[arg(long)]
        json: bool,
        /// Mint a one-time 6-digit LAN code and wait for the phone to redeem it
        #[arg(long = "short")]
        short_code: bool,
        /// Redeem window in seconds, from 60 to 120
        #[arg(long, default_value_t = crate::shortcode::DEFAULT_SHORT_TTL_SECS)]
        short_ttl: u64,
        /// Port for POST /pair/redeem
        #[arg(long, default_value_t = crate::shortcode::DEFAULT_SHORT_REDEEM_PORT)]
        short_port: u16,
    },
    /// List paired device grants without secrets
    Devices {
        /// Emit JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Remove a pairing grant and its managed authorized_keys line
    Revoke {
        /// Device id printed by `pair`
        id: String,
    },
    /// Forced-command UHP bridge. Invoked by sshd, not by the device client directly.
    /// The device id is proven inside the bridge; this command takes no `--device`.
    Bridge,
    /// Personal local-account bridge. A Tailscale SSH login should force this
    /// command. A device-key frame cannot select it.
    Account,
    /// Role served by `luvia-host account` for one local Unix user.
    AccountRole {
        /// Unix account name. The phone cannot choose this.
        user: String,
        /// Observer or controller
        #[arg(long, value_enum)]
        role: Role,
    },
    /// Subscribe to Luvus (or poll Herdr) and post content-free push wakes
    Watch {
        /// Herdr poll interval in seconds when Luvus is not running
        #[arg(long, default_value_t = 5)]
        interval_secs: u64,
    },
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let paths = Paths::from_env()?;
    match cli.command {
        Command::Pair {
            name,
            role,
            key,
            addresses,
            port,
            tailnet_name,
            no_qr,
            json,
            short_code,
            short_ttl,
            short_port,
            invite,
            invite_ttl,
            confirm_ttl,
            invite_port,
        } => {
            if !no_qr && !json {
                crate::termqr::require_qrencode()?;
            }
            if starts_invite(invite, &key, io::stdin().is_terminal()) {
                if !invite && name.is_some() {
                    return Err(Error::new(
                        "invalid_args",
                        "pair without --key on a terminal starts an invitation and takes the device name from the phone; pass --key to pair a key you already have",
                    ));
                }
                return run_invite(
                    &paths,
                    role,
                    name,
                    key,
                    &addresses,
                    port,
                    tailnet_name,
                    no_qr,
                    json,
                    short_code,
                    invite_ttl,
                    confirm_ttl,
                    invite_port,
                );
            }
            let name = name.ok_or_else(|| Error::new("invalid_args", "pair requires --name"))?;
            let short = short_opts(short_code, short_ttl, short_port)?;
            let key = parse_openssh_public_key(&read_public_key(key)?)?;
            let exe = host_executable()?;
            let grant = grant::pair_device(&paths, &name, role, &key, &exe)?;
            let _ = crate::audit::paired(&paths, &grant);
            let facts = prepared_facts(&paths, &exe, &addresses, port, tailnet_name)?;
            emit_pairing(&grant, &facts, no_qr, json, short)
        }
        Command::PairCode {
            id,
            addresses,
            port,
            tailnet_name,
            no_qr,
            json,
            short_code,
            short_ttl,
            short_port,
        } => {
            let short = short_opts(short_code, short_ttl, short_port)?;
            let grant = grant::load_grant(&paths, &id)?;
            let exe = host_executable()?;
            let facts = prepared_facts(&paths, &exe, &addresses, port, tailnet_name)?;
            emit_pairing(&grant, &facts, no_qr, json, short)
        }
        Command::Devices { json } => {
            let grants = grant::list_grants(&paths)?;
            let public: Vec<PublicGrant> = grants.iter().map(grant::Grant::to_public).collect();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({"devices": public}))?
                );
            } else if public.is_empty() {
                println!("no paired devices");
            } else {
                println!("{:<32} {:<16} {:<12} fingerprint", "id", "name", "role");
                for grant in public {
                    println!(
                        "{:<32} {:<16} {:<12} {}",
                        grant.id, grant.name, grant.role, grant.fingerprint
                    );
                }
            }
            Ok(())
        }
        Command::Revoke { id } => {
            let grant = grant::revoke_device(&paths, &id)?;
            let _ = crate::audit::revoked(&paths, &grant);
            println!("revoked {} {}", grant.id, grant.name);
            Ok(())
        }
        Command::Bridge => crate::bridge::run(&paths),
        Command::Account => crate::account::run(&paths),
        Command::AccountRole { user, role } => {
            crate::account::set_role(&paths, &user, role)?;
            println!("account role {user} {}", role.as_str());
            Ok(())
        }
        Command::Watch { interval_secs } => crate::watch::run(&paths, interval_secs),
    }
}

fn starts_invite(invite: bool, key: &Option<String>, stdin_is_terminal: bool) -> bool {
    invite || (key.is_none() && stdin_is_terminal)
}

#[allow(clippy::too_many_arguments)]
fn run_invite(
    paths: &Paths,
    role: Role,
    name: Option<String>,
    key: Option<String>,
    addresses: &[String],
    port: Option<u16>,
    tailnet_name: Option<String>,
    no_qr: bool,
    json: bool,
    short_code: bool,
    invite_ttl: u64,
    confirm_ttl: u64,
    invite_port: u16,
) -> Result<()> {
    if short_code {
        return Err(Error::new(
            "invalid_args",
            "pair --invite does not mint a short code",
        ));
    }
    if name.is_some() || key.is_some() {
        return Err(Error::new(
            "invalid_args",
            "pair --invite takes the device name and key from the phone",
        ));
    }
    let exe = host_executable()?;
    let facts = prepared_facts(paths, &exe, addresses, port, tailnet_name)?;
    let running = crate::invite::start(
        paths,
        &exe,
        role,
        &facts,
        crate::invite::InviteOptions {
            ttl_secs: invite_ttl,
            confirm_secs: confirm_ttl,
            redeem_port: invite_port,
            bind: None,
        },
        Box::new(move |device, role| {
            confirm_from_terminal(device, role, std::time::Duration::from_secs(confirm_ttl))
        }),
    )?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "invite": true,
                "address": running.address,
                "port": running.redeem_port,
                "role": role.as_str(),
                "ttl_secs": invite_ttl,
                "code": running.code,
            })
        );
    } else {
        eprintln!(
            "Invite as {}. The QR is only the bootstrap (address, port, one-use secret).\n\
             The host-key pins and luvia2: profile are sent after you confirm the device.",
            role.as_str()
        );
        if !no_qr {
            print!("{}", paircode::render_qr(&running.code)?);
        }
        println!("{}", running.code);
        eprintln!(
            "When the phone connects, the name, fingerprint, and role are shown.\n\
             Compare the fingerprint with the phone if you want, then type yes once."
        );
    }
    let _ = io::stderr().flush();
    match running.wait()? {
        crate::invite::InviteEnd::Granted {
            id,
            fingerprint,
            role,
            ..
        } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "granted",
                        "id": id,
                        "fingerprint": fingerprint,
                        "role": role.as_str(),
                    })
                );
            } else {
                println!("granted {id} {role} {fingerprint}");
            }
            Ok(())
        }
        crate::invite::InviteEnd::Denied => Err(Error::new(
            "denied",
            "invitation denied; no grant was written",
        )),
        crate::invite::InviteEnd::TimedOut => Err(Error::new(
            "timeout",
            "confirmation timed out; no grant was written",
        )),
        crate::invite::InviteEnd::Expired => Err(Error::new(
            "expired",
            "invitation expired before a device submitted a key",
        )),
        crate::invite::InviteEnd::Rejected => Err(Error::new(
            "rejected",
            "invitation submission was rejected; no grant was written",
        )),
        crate::invite::InviteEnd::Failed { message } => Err(Error::new("invalid_invite", message)),
    }
}

fn confirm_from_terminal(
    device: &crate::invite::SubmittedDevice,
    role: Role,
    timeout: std::time::Duration,
) -> crate::invite::Decision {
    if !crate::invite::confirmation_grants("yes", &device.fingerprint, role) {
        return crate::invite::Decision::Deny;
    }
    eprintln!(
        "\nName: {}\nFingerprint: {}\nRole: {}\n\
         Compare the fingerprint with the phone if you want.\n\
         Type `yes` to grant this name, fingerprint, and role. Anything else denies. Waiting {}s.",
        device.name,
        device.fingerprint,
        role.as_str(),
        timeout.as_secs()
    );
    let _ = io::stderr().flush();
    let line = read_stdin_line(timeout);
    let decision = crate::invite::decision_from_line(line.as_deref(), &device.fingerprint, role);
    match decision {
        crate::invite::Decision::Grant => eprintln!("granting {}", device.fingerprint),
        crate::invite::Decision::Deny => eprintln!("denied; no grant written"),
        crate::invite::Decision::Timeout => eprintln!("timed out; no grant written"),
    }
    decision
}

fn read_stdin_line(timeout: std::time::Duration) -> Option<String> {
    let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    let ready = unsafe {
        let mut pfd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        libc::poll(&mut pfd, 1, millis)
    };
    if ready <= 0 {
        return None;
    }
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => Some(String::new()),
        Ok(_) => Some(line),
    }
}

fn read_public_key(key: Option<String>) -> Result<String> {
    if let Some(key) = key {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(Error::new("invalid_key", "public key flag is empty"));
        }
        return Ok(key);
    }
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    Ok(input)
}

struct ShortOpts {
    ttl_secs: u64,
    port: u16,
}

fn short_opts(enabled: bool, ttl_secs: u64, port: u16) -> Result<Option<ShortOpts>> {
    if !enabled {
        return Ok(None);
    }
    crate::shortcode::validate_ttl_secs(ttl_secs)?;
    if port == 0 {
        return Err(Error::new(
            "invalid_port",
            "short code port must be non-zero",
        ));
    }
    Ok(Some(ShortOpts { ttl_secs, port }))
}

fn emit_pairing(
    grant: &grant::Grant,
    facts: &HostFacts,
    no_qr: bool,
    json: bool,
    short: Option<ShortOpts>,
) -> Result<()> {
    let payload = PairingPayload::from_grant(grant, facts)?;
    let code = payload.encode()?;
    let running = if let Some(opts) = short {
        match crate::shortcode::start_short(grant, facts, opts.ttl_secs, opts.port) {
            Ok(running) => Some(running),
            Err(error) => {
                print_pairing(grant, facts, &payload, &code, no_qr, json, None)?;
                return Err(error);
            }
        }
    } else {
        None
    };
    print_pairing(grant, facts, &payload, &code, no_qr, json, running.as_ref())?;
    if let Some(running) = running {
        let _ = std::io::stdout().flush();
        let end = running.wait();
        if json {
            println!("{}", serde_json::json!({"short_status": end.as_str()}));
        } else {
            println!("{}", end.message());
        }
    }
    Ok(())
}

fn print_pairing(
    grant: &grant::Grant,
    facts: &HostFacts,
    payload: &PairingPayload,
    code: &str,
    no_qr: bool,
    json: bool,
    short: Option<&crate::shortcode::RunningShort>,
) -> Result<()> {
    if json {
        let mut value: serde_json::Value =
            serde_json::from_str(&paircode::json_output(grant, code, payload)?)?;
        if let Some(short) = short {
            value["short"] = serde_json::json!({
                "code": short.code(),
                "port": short.port(),
                "ttl_secs": short.ttl_secs(),
                "targets": short.targets(),
            });
        }
        println!("{value}");
        return Ok(());
    }
    println!(
        "paired {} {} {} {}",
        grant.id, grant.name, grant.role, grant.fingerprint
    );
    println!(
        "host {} user {} port {} fqdn {} hints {}",
        facts.name,
        facts.user,
        facts.port,
        facts.fqdn.as_deref().unwrap_or("-"),
        facts.hints.join(",")
    );
    if let Some(short) = short {
        println!("{}", short.banner());
    }
    if !no_qr {
        println!("Scan this QR code in the Luvia app.");
        print!("{}", paircode::render_qr(code)?);
    }
    println!("{code}");
    Ok(())
}

fn prepared_facts(
    paths: &Paths,
    exe: &std::path::Path,
    addresses: &[String],
    port: Option<u16>,
    tailnet_name: Option<String>,
) -> Result<HostFacts> {
    let mut facts = HostFacts::collect(addresses, port, tailnet_name)?;
    facts.bridge = exe.display().to_string();
    facts.host_id = crate::auth::load_host_id(paths)?;
    Ok(facts)
}

fn host_executable() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let canonical = fs::canonicalize(&exe)?;
    if !canonical.is_absolute() {
        return Err(Error::new(
            "unsafe_path",
            "luvia-host executable path is not absolute",
        ));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn pair_accepts_app_generated_command() {
        let cli = Cli::try_parse_from([
            "luvia-host",
            "pair",
            "--name",
            "iPhone",
            "--role",
            "controller",
            "--key",
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJustATestKeyNotReal========== comment",
        ])
        .expect("app-generated pair command must parse");
        match cli.command {
            Command::Pair {
                name, role, key, ..
            } => {
                assert_eq!(name.as_deref(), Some("iPhone"));
                assert_eq!(role, Role::Controller);
                assert_eq!(
                    key.as_deref(),
                    Some("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJustATestKeyNotReal========== comment")
                );
            }
            other => panic!("expected pair, got {other:?}"),
        }
    }

    #[test]
    fn pair_short_defaults_ttl_and_port() {
        let cli = Cli::try_parse_from([
            "luvia-host",
            "pair",
            "--name",
            "phone",
            "--role",
            "observer",
            "--key",
            "ssh-ed25519 AAAA",
            "--short",
        ])
        .expect("pair --short must parse");
        match cli.command {
            Command::Pair {
                short_code,
                short_ttl,
                short_port,
                ..
            } => {
                assert!(short_code);
                assert_eq!(short_ttl, crate::shortcode::DEFAULT_SHORT_TTL_SECS);
                assert_eq!(short_port, crate::shortcode::DEFAULT_SHORT_REDEEM_PORT);
                assert_eq!(short_ttl, 90);
            }
            other => panic!("expected pair, got {other:?}"),
        }
    }

    #[test]
    fn watch_parses_interval_secs() {
        let cli = Cli::try_parse_from(["luvia-host", "watch", "--interval-secs", "5"])
            .expect("watch must parse");
        match cli.command {
            Command::Watch { interval_secs } => assert_eq!(interval_secs, 5),
            other => panic!("expected watch, got {other:?}"),
        }
    }

    #[test]
    fn pair_accepts_tailnet_name_and_address() {
        let cli = Cli::try_parse_from([
            "luvia-host",
            "pair",
            "--name",
            "phone",
            "--role",
            "observer",
            "--key",
            "ssh-ed25519 AAAA",
            "--address",
            "100.64.0.8",
            "--tailnet-name",
            "yui.java-tiyanki.ts.net",
        ])
        .expect("pair --tailnet-name must parse");
        match cli.command {
            Command::Pair {
                tailnet_name,
                addresses,
                ..
            } => {
                assert_eq!(tailnet_name.as_deref(), Some("yui.java-tiyanki.ts.net"));
                assert_eq!(addresses, ["100.64.0.8"]);
            }
            other => panic!("expected pair, got {other:?}"),
        }
    }

    #[test]
    fn bridge_does_not_accept_a_device_argument() {
        Cli::try_parse_from(["luvia-host", "bridge"]).expect("bridge takes no device id");
        assert!(Cli::try_parse_from(["luvia-host", "bridge", "--device", "abcd"]).is_err());
    }

    #[test]
    fn pair_invite_does_not_require_a_device_name() {
        let cli = Cli::try_parse_from([
            "luvia-host",
            "pair",
            "--invite",
            "--role",
            "observer",
            "--address",
            "100.64.0.8",
        ])
        .expect("pair --invite must parse");
        match cli.command {
            Command::Pair {
                invite,
                name,
                key,
                role,
                invite_ttl,
                confirm_ttl,
                invite_port,
                ..
            } => {
                assert!(invite);
                assert!(name.is_none());
                assert!(key.is_none());
                assert_eq!(role, Role::Observer);
                assert_eq!(invite_ttl, crate::invite::DEFAULT_INVITE_TTL_SECS);
                assert_eq!(confirm_ttl, crate::invite::DEFAULT_CONFIRM_TTL_SECS);
                assert_eq!(invite_port, crate::invite::DEFAULT_REDEEM_PORT);
            }
            other => panic!("expected pair, got {other:?}"),
        }
    }

    #[test]
    fn account_command_takes_no_mode_flag() {
        Cli::try_parse_from(["luvia-host", "account"]).expect("account");
        assert!(Cli::try_parse_from(["luvia-host", "account", "--role", "controller"]).is_err());
        let cli = Cli::try_parse_from([
            "luvia-host",
            "account-role",
            "misaka",
            "--role",
            "controller",
        ])
        .expect("account-role");
        match cli.command {
            Command::AccountRole { user, role } => {
                assert_eq!(user, "misaka");
                assert_eq!(role, Role::Controller);
            }
            other => panic!("expected account-role, got {other:?}"),
        }
    }

    #[test]
    fn pair_without_a_key_on_a_terminal_starts_an_invitation() {
        let cli = Cli::try_parse_from(["luvia-host", "pair"]).expect("bare pair must parse");
        match cli.command {
            Command::Pair {
                name,
                key,
                role,
                invite,
                ..
            } => {
                assert!(name.is_none());
                assert!(key.is_none());
                assert!(!invite);
                assert_eq!(role, Role::Observer);
                assert!(starts_invite(invite, &key, true));
                assert!(!starts_invite(invite, &key, false));
            }
            other => panic!("expected pair, got {other:?}"),
        }
        assert!(starts_invite(true, &Some("ssh-ed25519 AAAA".into()), false));
        assert!(!starts_invite(
            false,
            &Some("ssh-ed25519 AAAA".into()),
            true
        ));
    }

    #[test]
    fn help_states_macos_linux_only() {
        let mut cmd = Cli::command();
        let mut buf = Vec::new();
        cmd.write_help(&mut buf).unwrap();
        let help = String::from_utf8(buf).unwrap();
        assert!(help.contains("macOS and Linux only"));
        assert!(help.contains("Windows is not supported"));
    }
}
