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

//! Pinned SSH transport for Luvia.
//!
//! Device grants exec `luvia-host bridge` with publickey auth and a Prove
//! signature. A personal Tailscale login execs `luvia-host account` with SSH
//! auth method `none`. Invite bootstrap (`luvia3:`) is a
//! `Noise_NNpsk0_25519_ChaChaPoly_SHA256` channel keyed by the QR secret.
//! The returned `luvia2:` profile carries host pins. There is no plaintext
//! invite transport.

uniffi::setup_scaffolding!("luvia_transport");

mod account;
mod auth;
mod channel;
mod checkurl;
mod connection;
mod error;
mod fingerprint;
mod invite;
mod jsonutil;
mod keys;
mod rng;
mod runtime;

pub use account::{
    account_command, account_connect_timeout_max_ms, account_observe_timeout_max_ms,
    account_probe_timeout_max_ms, account_resume_timeout_max_ms, observe_account_host_key,
    AccountSession, CheckForwarder, ACCOUNT_COMMAND, ACCOUNT_CONNECT_TIMEOUT_MAX_MS,
    ACCOUNT_OBSERVE_TIMEOUT_MAX_MS, ACCOUNT_PROBE_TIMEOUT_MAX_MS, ACCOUNT_RESUME_TIMEOUT_MAX_MS,
};
pub use channel::{BridgeChannel, ChannelRead, MAX_READ_BYTES};
pub use connection::SshConnection;
pub use error::TransportError;
pub use invite::{
    invite_redeem_timeout_max_ms, redeem_invite, InviteGrant, INVITE_REDEEM_TIMEOUT_MAX_MS,
};
pub use keys::{generate_device_key, import_device_key, DeviceKey, DevicePublicKey};

/// Exact forced-command executed on every session channel.
pub const BRIDGE_COMMAND: &str = "luvia-host bridge";

#[uniffi::export]
pub fn bridge_command() -> String {
    BRIDGE_COMMAND.to_string()
}

#[uniffi::export]
pub fn max_read_bytes() -> u32 {
    MAX_READ_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forced_command_is_exactly_luvia_host_bridge() {
        assert_eq!(BRIDGE_COMMAND, "luvia-host bridge");
        assert_eq!(bridge_command(), "luvia-host bridge");
        assert_eq!(BRIDGE_COMMAND.as_bytes(), b"luvia-host bridge");
    }

    #[test]
    fn read_bound_is_one_mib() {
        assert_eq!(MAX_READ_BYTES, 1024 * 1024);
        assert_eq!(max_read_bytes(), MAX_READ_BYTES);
    }

    #[test]
    fn account_command_is_not_the_device_bridge() {
        assert_eq!(ACCOUNT_COMMAND, "luvia-host account");
        assert_eq!(account_command(), ACCOUNT_COMMAND);
        assert_ne!(ACCOUNT_COMMAND, BRIDGE_COMMAND);
        assert_eq!(INVITE_REDEEM_TIMEOUT_MAX_MS, 240_000);
        assert_eq!(invite_redeem_timeout_max_ms(), INVITE_REDEEM_TIMEOUT_MAX_MS);
        assert_eq!(ACCOUNT_OBSERVE_TIMEOUT_MAX_MS, 10_000);
        assert_eq!(ACCOUNT_CONNECT_TIMEOUT_MAX_MS, 180_000);
        assert_eq!(ACCOUNT_PROBE_TIMEOUT_MAX_MS, 10_000);
        assert_eq!(ACCOUNT_RESUME_TIMEOUT_MAX_MS, 10_000);
        assert_eq!(
            account_observe_timeout_max_ms(),
            ACCOUNT_OBSERVE_TIMEOUT_MAX_MS
        );
        assert_eq!(
            account_connect_timeout_max_ms(),
            ACCOUNT_CONNECT_TIMEOUT_MAX_MS
        );
        assert_eq!(account_probe_timeout_max_ms(), ACCOUNT_PROBE_TIMEOUT_MAX_MS);
        assert_eq!(
            account_resume_timeout_max_ms(),
            ACCOUNT_RESUME_TIMEOUT_MAX_MS
        );
    }
}
