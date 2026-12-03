//! Local-account bridge for a personal host.
//!
//! Tailscale SSH (auth method `none`) execs [`ACCOUNT_COMMAND`]. The role is
//! the one this host recorded for that Unix account, or [`DEFAULT_PERSONAL_ROLE`]
//! when nothing has been recorded. Installing the host and forcing this
//! command is enough; the phone does not choose the role and cannot select
//! this command from a device-key `luvia-host bridge` session.

use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::frames;
use crate::grant::Grant;
use crate::paths::{self, Paths};
use crate::prelude;
use crate::role::Role;

/// Remote command a personal Tailscale SSH session execs. Not the device-key
/// forced command.
pub const ACCOUNT_COMMAND: &str = "luvia-host account";

pub const LOCAL_ACCOUNT_KEY_TYPE: &str = "local-account";

const ROLES_FILE: &str = "account_roles.json";

/// Role used when `account_roles.json` has no entry for this Unix account.
/// The owner of the login is the person Tailscale SSH already authenticated.
pub const DEFAULT_PERSONAL_ROLE: Role = Role::Controller;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RolesFile {
    #[serde(default)]
    users: BTreeMap<String, Role>,
}

pub fn validate_account_user(user: &str) -> Result<()> {
    let bytes = user.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return Err(Error::new(
            "invalid_user",
            "local account name must be 1 to 32 bytes",
        ));
    }
    let [first, rest @ ..] = bytes else {
        return Err(Error::new("invalid_user", "local account name is empty"));
    };
    if !first.is_ascii_alphabetic() && *first != b'_' {
        return Err(Error::new(
            "invalid_user",
            "local account name must start with a letter or underscore",
        ));
    }
    if !rest
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(Error::new(
            "invalid_user",
            "local account name contains unsupported characters",
        ));
    }
    Ok(())
}

pub fn current_user() -> Result<String> {
    if let Ok(user) = std::env::var("USER") {
        if validate_account_user(&user).is_ok() {
            return Ok(user);
        }
    }
    let uid = paths::current_euid();
    unsafe {
        let passwd = libc::getpwuid(uid);
        if passwd.is_null() {
            return Err(Error::new("io", "cannot determine the current login user"));
        }
        let name = std::ffi::CStr::from_ptr((*passwd).pw_name)
            .to_str()
            .map_err(|_| Error::new("io", "login user is not valid UTF-8"))?;
        validate_account_user(name)?;
        Ok(name.to_string())
    }
}

fn roles_path(paths: &Paths) -> std::path::PathBuf {
    paths.config_dir.join(ROLES_FILE)
}

fn load_roles(paths: &Paths) -> Result<BTreeMap<String, Role>> {
    let path = roles_path(paths);
    paths::reject_symlink(&path, "account roles")?;
    let text = paths::read_nofollow_to_string(&path)?;
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let file: RolesFile = serde_json::from_str(&text)?;
    for user in file.users.keys() {
        validate_account_user(user)?;
    }
    Ok(file.users)
}

fn store_roles(paths: &Paths, users: &BTreeMap<String, Role>) -> Result<()> {
    paths.ensure_host_dirs()?;
    let file = RolesFile {
        users: users.clone(),
    };
    let encoded = serde_json::to_vec_pretty(&file)?;
    paths::write_atomic(&roles_path(paths), &encoded)
}

pub fn set_role(paths: &Paths, user: &str, role: Role) -> Result<()> {
    validate_account_user(user)?;
    paths.ensure_host_dirs()?;
    let _lock = paths::LockFile::exclusive(&paths.lock_path)?;
    let mut users = load_roles(paths)?;
    users.insert(user.to_string(), role);
    store_roles(paths, &users)
}

pub fn list_roles(paths: &Paths) -> Result<Vec<(String, Role)>> {
    paths.ensure_host_dirs()?;
    Ok(load_roles(paths)?.into_iter().collect())
}

pub fn role_for_user(paths: &Paths, user: &str) -> Result<Role> {
    validate_account_user(user)?;
    Ok(load_roles(paths)?
        .get(user)
        .copied()
        .unwrap_or(DEFAULT_PERSONAL_ROLE))
}

/// In-memory authority for this Unix account. Not written to `grants.json`
/// and not installable as a device key.
pub fn authority_for_user(paths: &Paths, user: &str) -> Result<Grant> {
    let role = role_for_user(paths, user)?;
    Ok(Grant {
        id: principal_id(user),
        name: user.to_string(),
        role,
        fingerprint: format!("local-account:{user}"),
        key_type: LOCAL_ACCOUNT_KEY_TYPE.to_string(),
        key: String::new(),
        comment: String::new(),
        created_at: 0,
        push: None,
    })
}

pub fn principal_id(user: &str) -> String {
    let digest = Sha256::digest(format!("luvia-account-v1\n{user}").as_bytes());
    digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn is_local_account(grant: &Grant) -> bool {
    grant.key_type == LOCAL_ACCOUNT_KEY_TYPE
}

/// `luvia-host account`. Rejects a terminal. The role is the host's record
/// for the current user, or [`DEFAULT_PERSONAL_ROLE`]. Frames are not consulted.
pub fn run(paths: &Paths) -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    if stdin.is_terminal() || stdout.is_terminal() {
        return Err(Error::new(
            "tty_refused",
            "luvia-host account speaks a machine protocol and cannot run on a terminal; a personal session connects with a non-interactive channel",
        ));
    }
    let user = current_user()?;
    let stdin_fd = std::os::unix::io::AsRawFd::as_raw_fd(&stdin);
    let mut input = std::io::BufReader::new(crate::bridge::IdleTimeout::new(
        stdin,
        stdin_fd,
        crate::bridge::IDLE_TIMEOUT,
    ));
    let mut output = stdout;
    serve_for_user(paths, &user, &mut input, &mut output)
}

pub fn serve_for_user(
    paths: &Paths,
    user: &str,
    input: &mut (impl BufRead + Send),
    output: &mut (impl Write + Send),
) -> Result<()> {
    let grant = match authority_for_user(paths, user) {
        Ok(grant) => grant,
        Err(error) => {
            let _ = frames::write_json_frame(
                output,
                &prelude::prelude_error(error.code, &error.message),
            );
            return Err(error);
        }
    };
    crate::bridge::serve(&grant, paths, input, output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn paths() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_parts(
            dir.path().join("host"),
            dir.path().join("ssh").join("authorized_keys"),
            dir.path().join("luvus"),
        );
        (dir, paths)
    }

    #[test]
    fn unset_role_defaults_to_personal_controller_and_writes_no_grant() {
        let (_dir, paths) = paths();
        assert!(list_roles(&paths).unwrap().is_empty());
        let authority = authority_for_user(&paths, "phone").unwrap();
        assert_eq!(authority.role, DEFAULT_PERSONAL_ROLE);
        assert_eq!(authority.role, Role::Controller);
        assert_eq!(authority.key_type, LOCAL_ACCOUNT_KEY_TYPE);
        let mut input = Cursor::new(br#"{"version":1,"operation":"discover"}"#.to_vec());
        input.get_mut().push(b'\n');
        let mut output = Vec::new();
        serve_for_user(&paths, "phone", &mut input, &mut output).unwrap();
        let text = std::str::from_utf8(&output).unwrap();
        assert!(text.contains("\"sessions\""));
        assert!(text.contains("\"role\":\"controller\""));
        assert!(crate::grant::list_grants(&paths).unwrap().is_empty());
    }

    #[test]
    fn configured_role_is_host_determined_and_discover_does_not_pair() {
        let (_dir, paths) = paths();
        set_role(&paths, "phone", Role::Observer).unwrap();
        let authority = authority_for_user(&paths, "phone").unwrap();
        assert_eq!(authority.role, Role::Observer);
        assert_eq!(authority.key_type, LOCAL_ACCOUNT_KEY_TYPE);
        assert!(authority.key.is_empty());
        let mut input = Cursor::new(br#"{"version":1,"operation":"discover"}"#.to_vec());
        input.get_mut().push(b'\n');
        let mut output = Vec::new();
        serve_for_user(&paths, "phone", &mut input, &mut output).unwrap();
        let text = std::str::from_utf8(&output).unwrap();
        assert!(text.contains("\"sessions\""));
        assert!(text.contains("\"role\":\"observer\""));
        assert!(!text.contains("\"role\":\"controller\""));
        assert!(crate::grant::list_grants(&paths).unwrap().is_empty());
        let other = authority_for_user(&paths, "other").unwrap();
        assert_eq!(other.role, DEFAULT_PERSONAL_ROLE);
        assert_ne!(other.id, authority.id);
    }

    #[test]
    fn account_prelude_cannot_ask_for_a_different_role() {
        let (_dir, paths) = paths();
        set_role(&paths, "phone", Role::Observer).unwrap();
        let mut input = Cursor::new(
            br#"{"version":1,"operation":"discover","role":"controller","mode":"account"}"#
                .to_vec(),
        );
        input.get_mut().push(b'\n');
        let mut output = Vec::new();
        let err = serve_for_user(&paths, "phone", &mut input, &mut output).unwrap_err();
        assert_eq!(err.code, "invalid_prelude");
        assert_eq!(
            authority_for_user(&paths, "phone").unwrap().role,
            Role::Observer
        );
    }

    #[test]
    fn principal_id_is_stable_and_device_shaped() {
        let id = principal_id("phone");
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_eq!(id, principal_id("phone"));
        assert_ne!(id, principal_id("other"));
        crate::grant::validate_device_id(&id).unwrap();
    }
}
