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

/// Transport failures visible across UniFFI.
///
/// Messages never include private-key material, passphrases, or raw
/// OpenSSH PEM. Host-key mismatch carries only SHA-256 fingerprints.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum TransportError {
    #[error("invalid device key: {reason}")]
    InvalidKey { reason: String },
    #[error("invalid host-key fingerprint: {reason}")]
    InvalidFingerprint { reason: String },
    #[error("host key mismatch: expected {expected}, actual {actual}")]
    HostKeyMismatch { expected: String, actual: String },
    #[error("public-key authentication failed")]
    AuthenticationFailed,
    /// SSH host key matched, then the server rejected publickey.
    /// Not a bridge [`TransportError::ProveRejected`] and not a timeout.
    /// [reason] is non-empty so logs can tell sshd rejection from Prove.
    #[error("AuthRejected: {reason}")]
    AuthRejected { reason: String },
    #[error("host id mismatch")]
    HostIdMismatch,
    #[error("refusing to sign before host-key verification")]
    HostKeyUnverified,
    /// Host answered Prove with an error frame. [reason] is the host's message.
    /// Not a successful proof.
    #[error("{reason}")]
    ProveRejected { code: String, reason: String },
    /// TCP connected, then the peer closed before an SSH identification banner.
    /// Not a session disconnect, not a connect timeout, and not a later handshake failure.
    #[error("closed before banner")]
    ClosedBeforeBanner,
    /// A banner was received, or the failure is not a clean close before that line
    /// (invalid version, key exchange, or generic transport IO).
    #[error("handshake failed: {reason}")]
    HandshakeFailed { reason: String },
    #[error("disconnected: {reason}")]
    Disconnected { reason: String },
    #[error("channel closed")]
    ChannelClosed,
    #[error("invalid read bound {max_bytes}")]
    InvalidReadBound { max_bytes: u32 },
    #[error("ssh transport failure: {reason}")]
    Io { reason: String },
    #[error("invalid invite: {reason}")]
    InvalidInvite { reason: String },
    /// Invite channel finished without a profile. [code] is a fixed token
    /// (`unauthorized`, `expired`, `used`, `denied`, `timeout`, `rejected`,
    /// `duplicate_key`, `duplicate_name`, `failed`), never the response body.
    #[error("invite failed: {code}")]
    InviteFailed { code: String },
    /// Account connect was asked to run without a stored host-key pin.
    /// Observation is a different call and does not authorize this one.
    #[error("persisted host-key pin is required")]
    HostKeyPinRequired,
    /// `luvia-host account` answered the discover probe with an error frame.
    #[error("account bridge rejected: {code}")]
    AccountRejected { code: String, reason: String },
}

impl TransportError {
    pub(crate) fn invalid_key() -> Self {
        Self::InvalidKey {
            reason: "unreadable or unsupported openssh private key".into(),
        }
    }

    pub(crate) fn invalid_fingerprint(reason: impl Into<String>) -> Self {
        Self::InvalidFingerprint {
            reason: reason.into(),
        }
    }

    pub(crate) fn disconnected(reason: impl Into<String>) -> Self {
        Self::Disconnected {
            reason: reason.into(),
        }
    }

    pub(crate) fn io(reason: impl Into<String>) -> Self {
        Self::Io {
            reason: reason.into(),
        }
    }

    pub(crate) fn from_connect_io(err: std::io::Error) -> Self {
        match err.kind() {
            std::io::ErrorKind::TimedOut => Self::io("connect timeout"),
            std::io::ErrorKind::HostUnreachable
            | std::io::ErrorKind::NetworkUnreachable
            | std::io::ErrorKind::AddrNotAvailable => Self::io("no route"),
            _ => Self::io("ssh transport failure"),
        }
    }
}

impl From<russh::Error> for TransportError {
    fn from(err: russh::Error) -> Self {
        // Never format the russh error payload: IO/key variants can carry
        // path or key-adjacent text.
        match err {
            russh::Error::CouldNotReadKey | russh::Error::Keys(_) | russh::Error::SshKey(_) => {
                Self::invalid_key()
            }
            russh::Error::UnknownKey | russh::Error::KeyChanged { .. } => Self::HostKeyMismatch {
                expected: String::new(),
                actual: String::new(),
            },
            russh::Error::NotAuthenticated
            | russh::Error::NoAuthMethod
            | russh::Error::UnsupportedAuthMethod => Self::AuthenticationFailed,
            russh::Error::Disconnect
            | russh::Error::HUP
            | russh::Error::ConnectionTimeout
            | russh::Error::KeepaliveTimeout
            | russh::Error::InactivityTimeout => Self::disconnected("disconnected"),
            russh::Error::RecvError | russh::Error::WrongChannel => Self::ChannelClosed,
            russh::Error::SendError | russh::Error::Pending => Self::disconnected("session closed"),
            russh::Error::Version => Self::HandshakeFailed {
                reason: "invalid version".into(),
            },
            russh::Error::Kex | russh::Error::KexInit => Self::HandshakeFailed {
                reason: "key exchange failed".into(),
            },
            russh::Error::NoCommonAlgo { .. } | russh::Error::UnknownAlgo => {
                Self::HandshakeFailed {
                    reason: "no common algorithm".into(),
                }
            }
            russh::Error::PacketAuth
            | russh::Error::DecryptionError
            | russh::Error::WrongServerSig
            | russh::Error::Inconsistent
            | russh::Error::PacketSize(_)
            | russh::Error::StrictKeyExchangeViolation { .. } => Self::HandshakeFailed {
                reason: "ssh handshake failed".into(),
            },
            // `Error::IO` still carries a std::io::Error, but the kind does not
            // say whether read_ssh_id or a later packet read failed. Callers
            // that know they are inside the identification handshake decide.
            _ => Self::io("ssh transport failure"),
        }
    }
}

impl From<russh::keys::Error> for TransportError {
    fn from(_err: russh::keys::Error) -> Self {
        Self::invalid_key()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_display_omit_pem_and_secrets() {
        let pem = "-----BEGIN OPENSSH PRIVATE KEY-----\nSECRETMATERIAL\n-----END OPENSSH PRIVATE KEY-----";
        let errors = [
            TransportError::invalid_key(),
            TransportError::AuthenticationFailed,
            TransportError::HostKeyMismatch {
                expected: "SHA256:abc".into(),
                actual: "SHA256:xyz".into(),
            },
            TransportError::io("ssh transport failure"),
        ];
        for err in errors {
            let shown = format!("{err:?}{err}");
            assert!(!shown.contains(pem), "{shown}");
            assert!(!shown.contains("SECRETMATERIAL"), "{shown}");
            assert!(!shown.contains("BEGIN OPENSSH"), "{shown}");
        }
    }

    #[test]
    fn russh_error_mapping_does_not_echo_source() {
        let err = TransportError::from(russh::Error::CouldNotReadKey);
        let shown = format!("{err:?}{err}");
        assert!(!shown.contains("BEGIN"));
        assert!(matches!(err, TransportError::InvalidKey { .. }));
    }
}
