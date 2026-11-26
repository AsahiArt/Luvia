use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::authkeys::{self, ManagedKeyLine};
use crate::error::{Error, Result};
use crate::paths::{self, LockFile, Paths};
use crate::role::Role;
use crate::sshkey::{self, PublicKey};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub fingerprint: String,
    pub key_type: String,
    pub key: String,
    #[serde(default)]
    pub comment: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<PushRegistration>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PushRegistration {
    pub kind: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct PublicGrant {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub fingerprint: String,
    pub created_at: u64,
}

impl Grant {
    pub fn to_public(&self) -> PublicGrant {
        PublicGrant {
            id: self.id.clone(),
            name: self.name.clone(),
            role: self.role,
            fingerprint: self.fingerprint.clone(),
            created_at: self.created_at,
        }
    }

    pub fn public_key(&self) -> PublicKey {
        PublicKey {
            key_type: self.key_type.clone(),
            blob: self.key.clone(),
            comment: self.comment.clone(),
        }
    }

    pub fn pubkey_line(&self) -> String {
        if self.comment.is_empty() {
            format!("{} {}", self.key_type, self.key)
        } else {
            format!("{} {} {}", self.key_type, self.key, self.comment)
        }
    }
}

#[derive(Serialize, Deserialize)]
struct GrantsFile {
    #[serde(default)]
    devices: Vec<WireGrant>,
}

#[derive(Serialize, Deserialize)]
struct WireGrant {
    device_id: String,
    name: String,
    pubkey: String,
    role: Role,
    created: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    push: Option<PushRegistration>,
}

impl Grant {
    fn to_wire(&self) -> WireGrant {
        WireGrant {
            device_id: self.id.clone(),
            name: self.name.clone(),
            pubkey: self.pubkey_line(),
            role: self.role,
            created: self.created_at,
            push: self.push.clone(),
        }
    }

    fn from_wire(wire: WireGrant) -> Result<Self> {
        validate_device_id(&wire.device_id)?;
        let key = require_raw_pubkey(&wire.pubkey)?;
        let fingerprint = key.fingerprint()?;
        Ok(Self {
            id: wire.device_id,
            name: wire.name,
            role: wire.role,
            fingerprint,
            key_type: key.key_type,
            key: key.blob,
            comment: key.comment,
            created_at: wire.created,
            push: wire.push,
        })
    }
}

pub fn validate_device_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        return Err(Error::new(
            "invalid_name",
            "device name must be 1 to 64 bytes",
        ));
    }
    if name
        .chars()
        .any(|ch| ch.is_control() || ch == '\n' || ch == '\r')
    {
        return Err(Error::new(
            "invalid_name",
            "device name must not contain control characters",
        ));
    }
    Ok(())
}

pub fn validate_device_id(id: &str) -> Result<()> {
    if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Error::new(
            "invalid_device",
            "device id must be 32 lowercase hex characters",
        ));
    }
    if !id
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(Error::new(
            "invalid_device",
            "device id must be 32 lowercase hex characters",
        ));
    }
    Ok(())
}

fn new_device_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| Error::new("io", "secure random is unavailable"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn require_raw_pubkey(line: &str) -> Result<PublicKey> {
    let key = sshkey::parse_openssh_public_key(line)?;
    if key.blob.is_empty() || key.key_type.is_empty() {
        return Err(Error::new(
            "invalid_key",
            "grant is missing a raw public key",
        ));
    }
    let _ = key.fingerprint()?;
    Ok(key)
}

fn grants_path(paths: &Paths) -> PathBuf {
    paths.config_dir.join("grants.json")
}

fn read_grants(paths: &Paths) -> Result<Vec<Grant>> {
    let path = grants_path(paths);
    paths::reject_symlink(&path, "grants")?;
    let text = paths::read_nofollow_to_string(&path)?;
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let file: GrantsFile = serde_json::from_str(&text)?;
    file.devices.into_iter().map(Grant::from_wire).collect()
}

fn write_grants(paths: &Paths, grants: &[Grant]) -> Result<()> {
    paths.ensure_host_dirs()?;
    let file = GrantsFile {
        devices: grants.iter().map(Grant::to_wire).collect(),
    };
    let encoded = serde_json::to_vec_pretty(&file)?;
    paths::write_atomic(&grants_path(paths), &encoded)
}

pub fn load_grant(paths: &Paths, id: &str) -> Result<Grant> {
    validate_device_id(id)?;
    read_grants(paths)?
        .into_iter()
        .find(|grant| grant.id == id)
        .ok_or_else(|| Error::new("unknown_device", format!("no pairing grant for {id}")))
}

pub fn list_grants(paths: &Paths) -> Result<Vec<Grant>> {
    paths.ensure_host_dirs()?;
    let mut grants = read_grants(paths)?;
    grants.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    Ok(grants)
}

pub fn pair_device(
    paths: &Paths,
    name: &str,
    role: Role,
    key: &PublicKey,
    exe: &Path,
) -> Result<Grant> {
    validate_device_name(name)?;
    paths.ensure_host_dirs()?;
    let _lock = LockFile::exclusive(&paths.lock_path)?;
    crate::auth::require_ed25519(key)?;
    let fingerprint = key.fingerprint()?;
    let mut grants = list_grants(paths)?;
    for grant in &grants {
        if grant.fingerprint == fingerprint {
            return Err(Error::new(
                "duplicate_key",
                format!(
                    "public key is already paired as device {} ({}); run `luvia-host pair-code {}` to reprint the QR, or pick another --name",
                    grant.id, grant.name, grant.id
                ),
            ));
        }
        if grant.name == name {
            return Err(Error::new(
                "duplicate_name",
                format!(
                    "device name {name} is already paired as {}; run `luvia-host pair-code {}` to reprint the QR, or pick another --name",
                    grant.id, grant.id
                ),
            ));
        }
    }

    let id = new_device_id()?;
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let grant = Grant {
        id: id.clone(),
        name: name.to_string(),
        role,
        fingerprint,
        key_type: key.key_type.clone(),
        key: key.blob.clone(),
        comment: key.comment.clone(),
        created_at,
        push: None,
    };
    let line = ManagedKeyLine::from_grant(&grant, exe)?;
    authkeys::assert_key_not_present(paths, &line)?;
    grants.push(grant.clone());
    write_grants(paths, &grants)?;
    if let Err(error) = authkeys::install_line(paths, &line) {
        grants.pop();
        let _ = write_grants(paths, &grants);
        return Err(error);
    }
    Ok(grant)
}

pub fn save_grant(paths: &Paths, grant: &Grant) -> Result<()> {
    validate_device_id(&grant.id)?;
    require_raw_pubkey(&grant.pubkey_line())?;
    paths.ensure_host_dirs()?;
    let _lock = LockFile::exclusive(&paths.lock_path)?;
    let mut grants = read_grants(paths)?;
    if let Some(slot) = grants.iter_mut().find(|item| item.id == grant.id) {
        *slot = grant.clone();
    } else {
        grants.push(grant.clone());
    }
    write_grants(paths, &grants)
}

/// Set `push` for `grant_id` while the grants lock is held.
/// An existing record keeps every field except `push`. If the grant was
/// already revoked/deleted, this is a no-op so a live session cannot resurrect
/// a revoked device record.
pub fn update_push_registration(
    paths: &Paths,
    grant_id: &str,
    push: Option<PushRegistration>,
) -> Result<()> {
    validate_device_id(grant_id)?;
    paths.ensure_host_dirs()?;
    let _lock = LockFile::exclusive(&paths.lock_path)?;
    let mut grants = read_grants(paths)?;
    let Some(slot) = grants.iter_mut().find(|item| item.id == grant_id) else {
        return Ok(());
    };
    if slot.push != push {
        slot.push = push;
        write_grants(paths, &grants)?;
    }
    Ok(())
}

/// Drop every push registration whose token is in `gone`, in one locked write.
pub fn clear_gone_push_tokens(paths: &Paths, gone: &HashSet<String>) -> Result<()> {
    if gone.is_empty() {
        return Ok(());
    }
    paths.ensure_host_dirs()?;
    let _lock = LockFile::exclusive(&paths.lock_path)?;
    let mut grants = read_grants(paths)?;
    let mut changed = false;
    for grant in &mut grants {
        let matches = grant
            .push
            .as_ref()
            .is_some_and(|registration| gone.contains(&registration.token));
        if matches {
            grant.push = None;
            changed = true;
        }
    }
    if changed {
        write_grants(paths, &grants)?;
    }
    Ok(())
}

/// Drop a grant record and leave `authorized_keys` untouched.
/// The bridge rejects the device as soon as the record is gone.
pub fn remove_grant(paths: &Paths, id: &str) -> Result<Grant> {
    validate_device_id(id)?;
    paths.ensure_host_dirs()?;
    let _lock = LockFile::exclusive(&paths.lock_path)?;
    let mut grants = read_grants(paths)?;
    let Some(index) = grants.iter().position(|grant| grant.id == id) else {
        return Err(Error::new(
            "unknown_device",
            format!("no pairing grant for {id}"),
        ));
    };
    let grant = grants.remove(index);
    write_grants(paths, &grants)?;
    Ok(grant)
}

pub fn revoke_device(paths: &Paths, id: &str) -> Result<Grant> {
    let grant = remove_grant(paths, id)?;
    authkeys::remove_device(paths, id)?;
    Ok(grant)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sshkey::parse_openssh_public_key;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    use std::fs;

    fn sample_key(comment: &str) -> PublicKey {
        sample_key_fill(comment, 7)
    }

    fn sample_key_fill(comment: &str, fill: u8) -> PublicKey {
        let mut body = Vec::new();
        let algo = b"ssh-ed25519";
        body.extend_from_slice(&(algo.len() as u32).to_be_bytes());
        body.extend_from_slice(algo);
        body.extend_from_slice(&32u32.to_be_bytes());
        body.extend_from_slice(&[fill; 32]);
        parse_openssh_public_key(&format!("ssh-ed25519 {} {comment}", STANDARD.encode(body)))
            .unwrap()
    }
    #[test]
    fn duplicate_key_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("ssh")).unwrap();
        let paths = test_paths(dir.path());
        let exe = Path::new("/usr/local/bin/luvia-host");
        pair_device(&paths, "one", Role::Observer, &sample_key("one"), exe).unwrap();
        let err = pair_device(&paths, "two", Role::Observer, &sample_key("two"), exe).unwrap_err();
        assert_eq!(err.code, "duplicate_key");
        assert!(err.message.contains("pair-code"));
    }

    #[test]
    fn duplicate_name_points_at_pair_code() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("ssh")).unwrap();
        let paths = test_paths(dir.path());
        let exe = Path::new("/usr/local/bin/luvia-host");
        let grant = pair_device(
            &paths,
            "iPhone",
            Role::Controller,
            &sample_key_fill("one", 1),
            exe,
        )
        .unwrap();
        let err = pair_device(
            &paths,
            "iPhone",
            Role::Controller,
            &sample_key_fill("two", 2),
            exe,
        )
        .unwrap_err();
        assert_eq!(err.code, "duplicate_name");
        assert!(err.message.contains(&grant.id));
        assert!(err.message.contains("pair-code"));
        assert!(err.message.contains("pick another --name"));
    }

    fn test_paths(root: &Path) -> Paths {
        Paths::from_parts(
            root.join("host"),
            root.join("ssh").join("authorized_keys"),
            root.join("luvus"),
        )
    }

    #[test]
    fn pair_lists_and_revokes() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("ssh")).unwrap();
        let paths = test_paths(dir.path());
        let exe = Path::new("/usr/local/bin/luvia-host");
        let grant =
            pair_device(&paths, "phone", Role::Controller, &sample_key("phone"), exe).unwrap();
        let listed = list_grants(&paths).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, grant.id);
        let keys = paths::read_nofollow_to_string(&paths.authorized_keys).unwrap();
        assert!(keys.contains(&format!("luvia:{}", grant.id)));
        assert!(keys.contains("restrict,command="));
        assert!(!keys.contains("--device"));
        revoke_device(&paths, &grant.id).unwrap();
        assert!(list_grants(&paths).unwrap().is_empty());
        let keys = paths::read_nofollow_to_string(&paths.authorized_keys).unwrap();
        assert!(!keys.contains(&grant.id));
    }

    #[test]
    fn save_grant_round_trips_push_registration() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("ssh")).unwrap();
        let paths = test_paths(dir.path());
        let exe = Path::new("/usr/local/bin/luvia-host");
        let mut grant =
            pair_device(&paths, "phone", Role::Controller, &sample_key("phone"), exe).unwrap();
        grant.push = Some(PushRegistration {
            kind: "apns".into(),
            token: "abc123".into(),
            environment: Some("sandbox".into()),
            updated_at: 42,
        });
        save_grant(&paths, &grant).unwrap();
        let loaded = load_grant(&paths, &grant.id).unwrap();
        assert_eq!(loaded.push, grant.push);
        let public = serde_json::to_value(grant.to_public()).unwrap();
        assert!(public.get("push").is_none());
    }

    #[test]
    fn missing_push_field_defaults_to_none() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("ssh")).unwrap();
        let paths = test_paths(dir.path());
        paths.ensure_host_dirs().unwrap();
        let id = "ab".repeat(16);
        fs::write(
            paths.config_dir.join("grants.json"),
            r#"{
                "devices": [{
                    "device_id": "abababababababababababababababab",
                    "name": "phone",
                    "pubkey": "ssh-ed25519 AAAA",
                    "role": "observer",
                    "created": 1
                }]
            }"#,
        )
        .unwrap();
        let grant = load_grant(&paths, &id).unwrap();
        assert!(grant.push.is_none());
    }

    #[test]
    fn grant_without_raw_key_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("ssh")).unwrap();
        let paths = test_paths(dir.path());
        let exe = Path::new("/usr/local/bin/luvia-host");
        let mut grant =
            pair_device(&paths, "phone", Role::Controller, &sample_key("phone"), exe).unwrap();
        grant.key.clear();
        grant.key_type.clear();
        let err = save_grant(&paths, &grant).unwrap_err();
        assert_eq!(err.code, "invalid_key");

        let id = "ab".repeat(16);
        fs::write(
            paths.config_dir.join("grants.json"),
            format!(
                r#"{{"devices":[{{
                    "device_id": "{id}",
                    "name": "phone",
                    "fingerprint": "SHA256:not-a-stored-key",
                    "role": "observer",
                    "created": 1
                }}]}}"#
            ),
        )
        .unwrap();
        let err = load_grant(&paths, &id).unwrap_err();
        assert_eq!(err.code, "invalid_json");
    }

    #[test]
    fn fingerprint_is_computed_from_the_raw_key_and_not_stored() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("ssh")).unwrap();
        let paths = test_paths(dir.path());
        paths.ensure_host_dirs().unwrap();
        let key = sample_key("phone");
        let id = "cd".repeat(16);
        let line = if key.comment.is_empty() {
            format!("{} {}", key.key_type, key.blob)
        } else {
            format!("{} {} {}", key.key_type, key.blob, key.comment)
        };
        fs::write(
            paths.config_dir.join("grants.json"),
            format!(
                r#"{{"devices":[{{
                    "device_id": "{id}",
                    "name": "phone",
                    "pubkey": "{line}",
                    "fingerprint": "SHA256:wrong",
                    "role": "controller",
                    "created": 1
                }}]}}"#
            ),
        )
        .unwrap();
        let loaded = load_grant(&paths, &id).unwrap();
        assert_eq!(loaded.fingerprint, key.fingerprint().unwrap());
        assert_ne!(loaded.fingerprint, "SHA256:wrong");
        save_grant(&paths, &loaded).unwrap();
        let text = fs::read_to_string(paths.config_dir.join("grants.json")).unwrap();
        assert!(text.contains("ssh-ed25519"));
        assert!(!text.contains("\"fingerprint\""));
    }
}
