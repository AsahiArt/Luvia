# Luvia

A Kotlin Multiplatform client for the [Luvus](https://github.com/RizRiyz/luvus) Universal Harness Protocol (UHP). Native UIs: SwiftUI on iOS, Jetpack Compose on Android.

Luvia does not talk to Luvus directly. The phone opens a pinned SSH session to a machine you control. `luvia-host` is the only command sshd is allowed to run for that key. It mints a short-lived scoped token and proxies NDJSON UHP over a Unix socket to a local Luvus endpoint. The Kotlin client never sends an `auth` field; `luvia-host` refuses client-supplied credentials.

```
phone  --SSH (pinned host keys)-->  luvia-host  --Unix socket-->  Luvus UHP
```

## Prerequisites

- Rust 1.98.0 (see `rust-toolchain.toml`)
- JDK 21 and Android SDK / NDK `29.0.14206865` for the Android app
- Xcode 16+ on macOS for the iOS app (deployment target 17.0)
- A Unix host running Luvus, with `sshd` and a writable `authorized_keys`

Windows is not a `luvia-host` target.

## Install `luvia-host`

On macOS, the Homebrew formula installs `qrencode` with the host:

```sh
brew install AsahiArt/tap/luvia-host
```

For a standalone installation, install `qrencode` with your system package manager (`brew install qrencode` or `apt install qrencode` on Debian/Ubuntu), then run:

```sh
curl -fsSL https://raw.githubusercontent.com/AsahiArt/Luvia/main/scripts/install-host.sh | sh
```

Or from a checkout:

```sh
./scripts/install-host.sh          # latest GitHub release
./scripts/install-host.sh v0.1.0   # pinned tag
```

The installer downloads the archive for your OS/arch, verifies the SHA-256 in `SHA256SUMS.txt`, and only then copies `luvia-host` into `$PREFIX/bin` (`/usr/local` if writable, otherwise `~/.local`). It exits non-zero if the checksum is missing or does not match. It will not install an unverified binary.

To build from source instead:

```sh
cargo build --release -p luvia-host
```

## Pairing

The phone has two ways to reach a computer. Neither screen sends a role, a host-key pin, or a device private key. Errors from the shared layer are shown as returned.

### Personal login (Tailscale SSH)

This is one Unix user on a computer you already trust with Tailscale SSH. The phone dials SSH `none` and runs `luvia-host account`. There is no device key. Reconnect uses the fingerprint you accepted.

On the computer:

1. Install `luvia-host` so Tailscale SSH can execute `luvia-host account` (the client sends that command, not an absolute path). `/usr/local/bin` is the usual place.
2. Turn on Tailscale SSH for that node. Check mode is what shows a browser URL. Tailscale SSH puts that text in an SSH auth banner while the server fetches `HoldAndDelegate` itself (`ssh/tailssh/tailssh.go`, `clientAuth`). A banner cannot be sent after auth, and the check URL is not written to the session stderr. The phone forwards only `https://login.tailscale.com/a/…` and `/admin/…` from that banner (or from a keyboard-interactive prompt if a server offers one). It returns immediately and does not open any other URL.
3. Optional: `luvia-host account-role "$USER" --role observer` narrows that Unix user. With no row, the host default is controller. The phone stores observer until discover and the ready frame report that role. It does not assume controller.

On the phone, open pairing and choose **个人登录**:

1. Enter `user@host`, such as `misaka@mac-mini` or `misaka@100.64.0.8`. The SSH port defaults to 22.
2. The app reads the SSH host key and disconnects before user-auth. It shows the full `SHA256:` fingerprint and does not save it. That key is the one Tailscale SSH presented. Tailscale uses a readable system OpenSSH host key when it can, and otherwise its own `ssh_host_ed25519_key` under the Tailscale state directory (`ssh/tailssh/hostkeys.go`). Do not compare it with `/etc/ssh` unless you know tailscaled reused that key. `ssh-keygen -lf` on the Tailscale state key is the check.
3. Accept that exact string only if it is this computer. A different string saves nothing. Rejecting, or leaving the screen, drops the observation and writes nothing.
4. After you accept, Tailscale may open its check page from the auth banner. Approve it in the browser. The computer is then saved and connecting, and the app opens that host. Leaving while this is in flight does not keep the row.
5. Later, **重新连接** dials the last good address, then the confirmed name, then the first hint. Editing the address in settings replaces that name, including when it is a hostname. Account rows are labeled 个人登录. A missing check-URL opener does not dial. A changed host key is a different computer: log in again and accept the new fingerprint. The old row stays until you unpair it.

### Invite (host-created QR)

On the computer, in a terminal, with no device key:

```sh
luvia-host pair
```

The default role is `observer`. Run `luvia-host pair --role controller` to grant control. The terminal shows the role you will confirm; the phone cannot choose it. The command uses `qrencode` on `PATH` to draw the compact `luvia3:` QR. Use `--no-qr` to print the invitation for pasting. The payload is an address, a port, and a one-use secret. It does not contain host-key pins. The usual address is MagicDNS, then a `100.x` hint, then the first hint. Pass `--tailnet-name` when MagicDNS must be explicit, or `--address` to override hints. Set `LUVIA_NO_TAILSCALE=1` to skip Tailscale detection.

On the phone, choose **扫描邀请**:

1. Device name, then prepare a key. The screen shows only `deviceKeyFingerprint`. The private key stays in that draft and is not displayed.
2. Scan the QR or paste the raw `luvia3:` text.
3. On the computer, the terminal shows the phone's name, the full fingerprint, and the role from `--role`. Compare the fingerprint with the phone if you want, then type `yes` once. Anything else declines. Decline, timeout, expiry, and a disconnect before that confirmation write no grant. The grant is still this device key at that role. The phone keeps the draft so you can scan again. Leaving the screen cancels a pending request. After the host confirms a grant, it stays on the host until revoked.
4. A grant comes back as a `luvia2:` profile with the host pins and the role you confirmed. The app opens that host. Device rows still prove the device key. Revoke with `luvia-host revoke <id>`.

`luvia-host pair --name … --role … --key 'ssh-ed25519 …'` still installs a key you already have. The phone UI does not use that path.

The one-use secret is a Noise `NNpsk0` pre-shared key (`25519`, `ChaChaPoly`, `SHA256`) with a fresh ephemeral key on each attempt. The device key and the `luvia2:` profile travel only inside those transport records. There is no plaintext HTTP submission and no downgrade. If the phone loses the confirmation reply, the same device key can recover that grant; a different key cannot, and recovery does not create a second grant.

### Check without installing on a phone

```sh
./gradlew :shared:jvmTest :androidApp:testDebugUnitTest :androidApp:compileDebugKotlin
make ios-build          # unsigned Simulator app; does not install
```

`make android` and `make ios` install on physical phones. Do not use those to verify this change.

## Herdr

`luvia-host` can front a running [Herdr](https://herdr.dev) server in addition to Luvus. Discovery lists a `herdr` session (and `herdr-<name>` for other Herdr sessions) next to Luvus. Opening one skips Luvus token minting, shells out to the installed `herdr` CLI, and answers the UHP subset the phone already renders — agents, panes, workspaces, snapshot, and live status — without exposing Herdr's socket. Methods Herdr has no equivalent for are omitted from `uhp.capabilities`. See [`docs/herdr-backend.md`](docs/herdr-backend.md).

## Build

From the repository root. Prefer `make`; CI runs the same targets. `make android` / `make ios` / `make mobile` install and launch on **every connected physical phone** (USB or wireless). They do not start an emulator or Simulator. Use `make android-emulator` or `make ios-sim` for that.

```sh
make help
make mobile           # iOS then Android on every connected phone
make android          # every physical phone; fails if none
make ios              # every USB/wireless iPhone; fails if none
make ios-device       # also try paired phones CoreDevice cannot see
make ios-sim          # Simulator only
make android-emulator # x86_64 ABI and an AVD
make host             # release luvia-host
make test             # Rust workspace + Kotlin JVM tests
```

**Shared Kotlin + Rust transport**

```sh
make shared-test      # ./gradlew :shared:jvmTest
```

**Android**

```sh
make android-build    # ./gradlew :androidApp:assembleDebug
make test-android     # debug assemble + unit tests (CI)
make android-release  # R8
```

Release (`assembleRelease`) enables R8. Signing is optional: set `LUVIA_STORE_FILE`, `LUVIA_STORE_PASSWORD`, `LUVIA_KEY_ALIAS`, and `LUVIA_KEY_PASSWORD`, or a gitignored `keystore.properties` with the same keys. An unconfigured checkout still builds `debug`.

Pin a device with `ANDROID_SERIAL=…`. The debug APK is `arm64-v8a` only unless `LUVIA_ANDROID_EMULATOR=1` (or `-Pluvia.androidEmulator=true`). `make android-emulator` sets that and launches an AVD.

**iOS**

```sh
make ios-compile      # commonMain metadata + iosArm64
make ios-framework    # linkDebugFrameworkIosSimulatorArm64
make ios-build        # unsigned Simulator app (CI)
make ios-open         # open iosApp/iosApp.xcodeproj
```

Xcode runs `:shared:embedAndSignAppleFrameworkForXcode` in a Run Script phase. Physical-device runs use Automatic signing (`DEVELOPMENT_TEAM` in the Xcode project). Override with `TEAM_ID` in `iosApp/Configuration/Config.xcconfig` if needed. Pin a phone or simulator with `IOS_UDID=…`.

**Host**

```sh
make host-test        # cargo test -p luvia-host
make host             # cargo build --release -p luvia-host
```

## ABI and platform support

Android ships **64-bit only**:

| ABI        | Why |
|------------|-----|
| `arm64-v8a` | Physical devices. This is the only ABI in a default build. |
| `x86_64`    | Android emulator. Opt in with `make android-emulator` or `LUVIA_ANDROID_EMULATOR=1`. CI sets the env var so the emulator slice still compiles. |

`armeabi-v7a` and `x86` are omitted. 32-bit JNI/UniFFI slices would double native size for hardware that is not a support target.

iOS: default builds are `iosArm64` (device) only. `iosSimulatorArm64` (Apple Silicon simulator) is built by `make ios-sim`, `make ios-build`, and `make ios-framework`. There is no `iosX64` target.

`luvia-host` releases: macOS universal (`arm64` + `x86_64`) and Linux (`x86_64`, `aarch64`).

## Compose Material3 version

`org.jetbrains.compose.material3` is pinned at **1.11.0-alpha07** in `gradle/libs.versions.toml`. That is the Material3 artifact published alongside Compose Multiplatform 1.11.1. The latest *stable* Material3 on Maven Central is 1.9.0, which is a different generation than Compose 1.11.x. The app only uses ordinary Material3 widgets (`Scaffold`, `PrimaryTabRow`, `CenterAlignedTopAppBar`, buttons, fields); those exist on 1.9.0, but dropping to 1.9.0 would desynchronize the Compose catalog. The alpha is therefore a deliberate alignment choice, not an accident.

## Notification surfaces

Luvia has two separate notification paths: in-app status, which the running app draws itself, and an optional push wake through `luvia-relay`.

**In-app status** updates only while the app has execution time. These surfaces do not add a credential beyond the device SSH key — the phone still speaks only to your host over pinned SSH.

| Surface | Shows | Alerts |
|---------|-------|--------|
| iOS Live Activity (Lock Screen, Dynamic Island) | Link state and agent counts | Banner and sound when the blocked-agent count rises |
| Android ongoing notification | Same counts plus link freshness | None; the channel is `IMPORTANCE_LOW` and the notification is `setOnlyAlertOnce` |

Treat both as a **status glance, not a pager**. For Beta that means:

- iOS publishes a 30-second `staleDate`. Once the app is suspended and events stop arriving, the activity falls back to its stale presentation and stays there. No further in-app alert is delivered until you foreground the app.
- The Android notification is posted from the composition and dismissed when it leaves. If the process is killed, the notification goes with it.
- The in-app surfaces themselves do not wake a fully suspended app.

Each in-app surface is confined to one class per platform (`LiveActivityController`, `StatusNotificationController`).

**Push wakes** are optional and off unless the host has `relay.json`. `luvia-host watch` and the bridge can POST a content-free wake through `luvia-relay` to APNs, UnifiedPush, or FCM. That path is described in [Push wakes](#push-wakes) below. The relay never sees terminal text — only a token, a wake kind, a count, and an 8-hex host hash.

## ACP agents

Besides Luvus panes, Luvia can launch any [Agent Client Protocol](https://agentclientprotocol.com) agent (Codex, Claude Code, Gemini CLI, Antigravity via `agy acp`, Pi via `pi-acp`, …) directly on the host. Recoverable ACP sessions show in the same session list as panes; opening one resumes it with replay. `luvia-host bridge` acts as the ACP client: it spawns the agent as a child process, speaks JSON-RPC to it over stdio, and exposes the session to the phone as the `luvia.acp.*` UHP methods — streamed messages, tool calls, plan, and permission prompts you answer from the phone. Agents never see the SSH or Luvus credentials. Built-in agents are auto-detected on `PATH`; add or override entries in `~/.config/luvia/host/acp-agents.json` (`[{"id","name","command","args"}]`). Controller role required. The wire contract is in [`docs/acp-contract.md`](docs/acp-contract.md).

## Push wakes

SSH dies when the phone sleeps, so `luvia-host watch` (and the bridge, for ACP permission prompts) POSTs a content-free wake through a relay to APNs / UnifiedPush / FCM. The relay never sees terminal text — only a token, a wake kind, a count, and an 8-hex host hash.

Point the host at a relay with `~/.config/luvia/host/relay.json`: `{ "url": "https://relay.example.com", "key": "<bearer>" }`. Then run `luvia-host watch` next to Luvus (it polls Herdr if Luvus is down).

launchd: `ProgramArguments = ["/usr/local/bin/luvia-host", "watch"]`, `KeepAlive = true`. systemd --user: `ExecStart=/usr/local/bin/luvia-host watch` and `Restart=always`.

Self-host `luvia-relay` (same binary as hosted) with `LUVIA_RELAY_KEYS` and optional APNs/FCM env; the contract is [`docs/push-relay.md`](docs/push-relay.md).

APNs provisioning requires a paid Apple Developer team. Personal teams reject the entitlement, so the default signing file does not request it and the app reports the registration failure in host settings. After enabling Push Notifications for the App ID, set `LUVIA_APP_ENTITLEMENTS=iosApp/Luvia.push.entitlements` in `iosApp/Configuration/Config.xcconfig`.


## Security model

**Trusted**

- The host you SSH into, `luvia-host` on that host, and the local Luvus process behind the Unix socket.
- The phone OS keystore/keychain that wraps the device SSH private key.

**Not trusted**

- The network path. Host keys are pinned; a connection is accepted only if the presented key fingerprint is in the pairing-code `hk` set (any match). An empty pin set is a configuration error, never “accept anything”.
- The Kotlin client for authorization. `luvia-host` mints delegated tokens and **refuses client-supplied `auth`**.

**Pinned**

- SSH host public keys (`SHA256:` + unpadded standard base64 of the SHA-256 of the key blob, OpenSSH form).
- Personal login stores that fingerprint only after the phone shows it and the user accepts the same string. Reconnect does not observe again.
- The device public key fingerprint in a granted `luvia2:` profile, so an invite cannot be swapped onto a different phone key.

**Where private keys live**

- Device SSH private key (OpenSSH PEM): wrapped at rest.
  - Android: AES-GCM key in AndroidKeyStore (non-exportable) wrapping the PEM; ciphertext + IV in SharedPreferences.
  - iOS: Keychain generic password, `AfterFirstUnlockThisDeviceOnly`, not synchronizable.
  - JVM/tests: file with mode `0600`.
- The PEM itself cannot be a non-exportable Keystore key because `russh` must consume the raw key.
- Host SSH host keys stay on the host; the phone stores only fingerprints.
- Grant files and `authorized_keys` live on the host under `luvia-host`’s paths.

## Layout

| Path | Role |
|------|------|
| `host/` | `luvia-host` (Rust) |
| `transport/` | Pinned SSH via `russh`, UniFFI to Kotlin |
| `shared/` | KMP client (JVM, Android, iOS) |
| `androidApp/` | Compose app |
| `iosApp/` | SwiftUI app |

## License

Apache-2.0. See `LICENSE` and `NOTICE`.
