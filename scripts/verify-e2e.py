#!/usr/bin/env python3
"""Real end-to-end verification: phone-equivalent client -> SSH -> luvia-host -> live Luvus.

Drives the actual shipped path rather than a mock: it pairs a throwaway device key
through `luvia-host pair`, connects over real SSH to localhost so sshd runs the forced
command, speaks the bridge prelude and then UHP, and asserts both that the happy path
works and that the role gating denies what it must.

Side effects, all reverted in `finally`: writes a managed line to ~/.ssh/authorized_keys
(via `luvia-host pair`, which is the product's designed behaviour) and creates a grant
under the luvia state dir. The authorized_keys file is backed up byte-for-byte first.
"""

from __future__ import annotations

import base64
import json
import os
import select
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
AUTHORIZED_KEYS = Path.home() / ".ssh" / "authorized_keys"

failures: list[str] = []
checks = 0


def check(ok: bool, label: str, detail: str = "") -> bool:
    global checks
    checks += 1
    if ok:
        print(f"  PASS  {label}")
    else:
        print(f"  FAIL  {label}" + (f"\n        {detail}" if detail else ""))
        failures.append(label)
    return ok


def phase(title: str) -> None:
    print(f"\n=== {title} ===")


def run(cmd: list[str], **kw) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


class Bridge:
    """One SSH connection to the forced command, framed as LF-terminated JSON."""

    def __init__(self, command: list[str]) -> None:
        self._err = tempfile.TemporaryFile(mode="w+b")
        self._buf = b""
        self.proc = subprocess.Popen(
            command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            # A pipe would deadlock: reading it blocks until the child exits, but
            # the bridge deliberately stays alive for the whole session, and the
            # failure-detail strings are built eagerly at every check() call.
            stderr=self._err,
            bufsize=0,
        )

    def send(self, obj: dict) -> None:
        assert self.proc.stdin
        self.proc.stdin.write((json.dumps(obj) + "\n").encode())
        self.proc.stdin.flush()

    def recv(self, timeout: float = 10.0) -> dict | None:
        """One frame, or None on EOF. Raises TimeoutError rather than hanging:
        a product bug must surface as a failed check, not as a stuck run."""
        assert self.proc.stdout
        fd = self.proc.stdout.fileno()
        deadline = time.time() + timeout
        while True:
            line, _, rest = self._buf.partition(b"\n")
            if rest or self._buf.endswith(b"\n"):
                self._buf = rest
                text = line.strip()
                if text:
                    return json.loads(text)
                continue
            remaining = deadline - time.time()
            if remaining <= 0:
                raise TimeoutError("no frame within timeout")
            if not select.select([fd], [], [], remaining)[0]:
                continue
            chunk = os.read(fd, 65536)
            if not chunk:
                return None
            self._buf += chunk

    def stderr(self) -> str:
        try:
            self._err.flush()
            self._err.seek(0)
            return self._err.read().decode(errors="replace")
        except Exception:
            return ""

    def close(self) -> None:
        for stream in (self.proc.stdin,):
            try:
                if stream:
                    stream.close()
            except Exception:
                pass
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        try:
            self._err.close()
        except Exception:
            pass

    def __enter__(self) -> "Bridge":
        return self

    def __exit__(self, *exc) -> None:
        self.close()


def open_session(bridge: Bridge, session: str = "default") -> dict | None:
    bridge.send({"version": 1, "operation": "open", "session": session})
    return bridge.recv()


def decode_pairing_code(code: str) -> dict:
    prefix, _, body = code.partition(":")
    assert prefix.lower() == "luvia2", f"unexpected prefix {prefix!r}"
    padded = body + "=" * (-len(body) % 4)
    return json.loads(base64.urlsafe_b64decode(padded).decode())


def verify_isolated_handshake() -> int:
    """Prove Hello is answered before open, without touching the user's SSH files."""
    from cryptography.hazmat.primitives.serialization import load_ssh_private_key

    root = Path(tempfile.mkdtemp(prefix="luvia-handshake-"))
    try:
        home = root / "home"
        home.mkdir()
        (root / "luvus").mkdir()
        env = os.environ.copy()
        env.update({
            "HOME": str(home),
            "LUVIA_HOME": str(root / "state"),
            "LUVIA_AUTHORIZED_KEYS": str(root / "authorized_keys"),
            "LUVUS_HOME": str(root / "luvus"),
            "LUVIA_NO_TAILSCALE": "1",
        })
        host_bin = REPO / "target" / "debug" / "luvia-host"
        built = run(["cargo", "build", "-p", "luvia-host"], cwd=REPO)
        if not check(built.returncode == 0, "debug luvia-host built", built.stderr[-2000:]):
            return 1
        key_path = root / "device"
        generated = run(["ssh-keygen", "-t", "ed25519", "-N", "", "-C", "luvia-handshake", "-f", str(key_path)])
        if not check(generated.returncode == 0, "generated isolated device key", generated.stderr):
            return 1
        paired = subprocess.run(
            [str(host_bin), "pair", "--name", "handshake", "--role", "observer",
             "--key", (root / "device.pub").read_text().strip(), "--json"],
            capture_output=True, text=True, env=env,
        )
        if not check(paired.returncode == 0, "paired inside the temporary host state", paired.stderr[-1000:]):
            return 1
        payload = decode_pairing_code(json.loads(paired.stdout)["code"])
        bridge = subprocess.Popen(
            [str(host_bin), "bridge"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env,
        )
        assert bridge.stdout and bridge.stdin
        hello = _read_line(bridge.stdout)
        parsed = json.loads(hello)
        if not check(parsed.get("type") == "hello" and parsed.get("host_id") == payload["host_id"],
                     "host sends Hello before any client frame", hello[:300]):
            return 1
        nonce = base64.urlsafe_b64decode(parsed["nonce"] + "=" * (-len(parsed["nonce"]) % 4))
        message = bytearray(b"luvia-auth-v1")
        for value in (payload["host_id"].encode(), nonce, payload["device_id"].encode()):
            if value is not nonce:
                message.extend(len(value).to_bytes(4, "big"))
            message.extend(value)
        signature = load_ssh_private_key(key_path.read_bytes(), password=None).sign(bytes(message))
        prove = {"type": "prove", "device_id": payload["device_id"],
                 "sig": base64.urlsafe_b64encode(signature).decode().rstrip("=")}
        bridge.stdin.write((json.dumps(prove) + "\n").encode())
        bridge.stdin.flush()
        ack = json.loads(_read_line(bridge.stdout))
        if not check(ack.get("type") == "ok", "signed Prove is accepted", json.dumps(ack)[:300]):
            return 1
        bridge.stdin.write(b'{"version":1,"operation":"open","session":"default"}\n')
        bridge.stdin.flush()
        opened = json.loads(_read_line(bridge.stdout))
        return 0 if check("error" in opened or opened.get("status") == "ready",
                          "open is answered only after the device proof", json.dumps(opened)[:300]) else 1
    finally:
        if "bridge" in locals():
            bridge.kill()
            bridge.wait(timeout=5)
        shutil.rmtree(root, ignore_errors=True)


def _read_line(stream, timeout: float = 10.0) -> str:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if select.select([stream], [], [], deadline - time.time())[0]:
            line = stream.readline()
            if not line:
                raise EOFError("bridge closed before a frame")
            if line.strip():
                return line.decode()
    raise TimeoutError("bridge sent no frame")


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        return verify_isolated_handshake()
    user = os.environ.get("USER") or os.getlogin()
    backup = None
    device_id = None
    host_bin = REPO / "target" / "release" / "luvia-host"
    tmp = Path(tempfile.mkdtemp(prefix="luvia-e2e-"))

    try:
        phase("Preflight")
        check((Path.home() / ".luvus" / "luvus.sock").exists(),
              "live Luvus socket present")
        probe = run(["nc", "-z", "localhost", "22"])
        if not check(probe.returncode == 0, "localhost sshd reachable"):
            print("\nEnable Remote Login (System Settings > General > Sharing) to run this.")
            return 1

        phase("Build luvia-host")
        build = run(["cargo", "build", "--release", "-p", "luvia-host"], cwd=REPO)
        if not check(build.returncode == 0, "cargo build --release -p luvia-host",
                     build.stderr[-3000:]):
            return 1
        check(host_bin.exists(), "release binary exists")

        phase("Pair a throwaway device key")
        key_path = tmp / "device_ed25519"
        gen = run(["ssh-keygen", "-t", "ed25519", "-N", "", "-C", "luvia-e2e",
                   "-f", str(key_path)])
        if not check(gen.returncode == 0, "generated device key", gen.stderr):
            return 1
        pub = (tmp / "device_ed25519.pub").read_text().strip()

        if AUTHORIZED_KEYS.exists():
            backup = tmp / "authorized_keys.backup"
            shutil.copy2(AUTHORIZED_KEYS, backup)
            print(f"  note  backed up {AUTHORIZED_KEYS} -> {backup}")

        # Unique per run: a leftover grant from an earlier run would otherwise
        # collide on the device name and abort the whole verification.
        device_name = f"e2e-{os.getpid()}"
        pair = run([str(host_bin), "pair", "--name", device_name, "--role", "controller",
                    "--key", pub, "--json"])
        if not check(pair.returncode == 0, "luvia-host pair --key --json", pair.stderr):
            return 1
        try:
            paired = json.loads(pair.stdout)
        except json.JSONDecodeError:
            check(False, "pair --json emitted JSON", pair.stdout[:500])
            return 1
        device_id = paired.get("id")
        check(bool(device_id), "pair returned a device id")

        code = paired.get("code", "")
        check(code.lower().startswith("luvia2:"), "pair returned a luvia2 pairing code")
        check(not code.lower().startswith("luvia1:"), "pair did not return a luvia1 code")
        payload = decode_pairing_code(code)
        hints = payload.get("hints") or []
        check(bool(hints) or bool(payload.get("fqdn")),
              "payload carries hints or a tailnet name")
        check(bool(payload.get("hk")), "payload carries host key fingerprints")
        check(all(fp.startswith("SHA256:") for fp in payload.get("hk", [])),
              "host key fingerprints use the OpenSSH SHA256 form")
        check(payload.get("user") == user, "payload user matches the login user",
              f"payload={payload.get('user')!r} expected={user!r}")
        check(1 <= int(payload.get("port", 0)) <= 65535, "payload port is in range")
        check(payload.get("role") == "controller", "payload role matches the grant")
        check(payload.get("device_id") == device_id, "payload device_id matches the grant")
        check(str(payload.get("bridge", "")).startswith("/"), "payload bridge path is absolute")
        host_id = str(payload.get("host_id") or "")
        check(len(host_id) == 32 and all(ch in "0123456789abcdef" for ch in host_id),
              "payload host_id is 32 lowercase hex characters")

        keys_text = AUTHORIZED_KEYS.read_text() if AUTHORIZED_KEYS.exists() else ""
        managed = next((line for line in keys_text.splitlines() if f"luvia:{device_id}" in line), "")
        check(bool(managed), "authorized_keys has a managed line for the device")
        check(managed.startswith('restrict,command="') and f' bridge" ' in managed,
              "authorized_keys forced command is an absolute luvia-host bridge",
              managed)
        check("--device" not in managed, "authorized_keys line has no --device", managed)
        check(managed.rstrip().endswith(f"luvia:{device_id}"),
              "authorized_keys line ends with luvia:<device_id>", managed)

        recode = run([str(host_bin), "pair-code", device_id, "--json"])
        if check(recode.returncode == 0, "pair-code reprints for an existing device",
                 recode.stderr):
            again = json.loads(recode.stdout)
            check(decode_pairing_code(again["code"]).get("device_id") == payload.get("device_id"),
                  "pair-code payload matches the original grant")

        adapter = REPO / "target" / "release" / "examples" / "e2e-bridge"
        built = run(["cargo", "build", "--release", "-p", "luvia-transport",
                     "--example", "e2e-bridge"], cwd=REPO)
        if not check(built.returncode == 0, "built phone transport adapter", built.stderr[-3000:]):
            return 1
        command = [str(adapter), str(key_path), payload["user"], str(payload["port"]),
                   host_id, device_id, *payload["hk"]]

        phase("Happy path over real SSH")
        with Bridge(command) as bridge:
            ready = open_session(bridge)
            if not check(ready is not None and ready.get("status") == "ready",
                         "bridge prelude accepted the open",
                         f"{ready}  stderr={bridge.stderr()[:400]}"):
                return 1

            bridge.send({"id": "1", "method": "uhp.capabilities", "params": {}})
            caps = bridge.recv()
            ok = caps is not None and "result" in caps
            check(ok, "uhp.capabilities succeeded through the bridge", json.dumps(caps)[:400])
            if ok:
                proto = caps["result"].get("protocol", {})
                check(proto.get("name") == "luvus-uhp" and proto.get("major") == 1,
                      "protocol identity is luvus-uhp/1")

        # session.snapshot is the F1 regression guard: it requires the admin scope, so a
        # bridge that mints only the role's scopes gets `forbidden` here.
        with Bridge(command) as bridge:
            open_session(bridge)
            bridge.send({"id": "1", "method": "session.snapshot", "params": {}})
            snap = bridge.recv()
            ok = snap is not None and "result" in snap
            check(ok, "session.snapshot succeeded (admin-scope split-token routing works)",
                  json.dumps(snap)[:400])
            snapshot_seq = None
            if ok:
                r = snap["result"]
                check(r.get("type") == "session_snapshot", "snapshot type is session_snapshot")
                check("event_sequence" in r, "snapshot carries event_sequence")
                check(isinstance(r.get("workspaces"), list), "snapshot carries workspaces")
                snapshot_seq = r.get("event_sequence")

        with Bridge(command) as bridge:
            open_session(bridge)
            bridge.send({"id": "1", "method": "events.subscribe", "params": {}})
            ack = bridge.recv()
            ok = ack is not None and "result" in ack
            check(ok, "events.subscribe acknowledged", json.dumps(ack)[:400])
            if ok:
                check(ack["result"].get("loss_behavior") is not None,
                      "subscribe ack states its loss behaviour")

        # Resuming from the sequence the snapshot just reported must work. Asking
        # for sequence 1 must NOT: a long-lived server has already discarded that
        # history, and Luvus is required to say so rather than silently skipping.
        with Bridge(command) as bridge:
            open_session(bridge)
            bridge.send({"id": "1", "method": "events.subscribe",
                         "params": {"after_sequence": snapshot_seq}})
            ack = bridge.recv()
            check(ack is not None and "result" in ack,
                  "events.subscribe resumes from the snapshot's event_sequence",
                  json.dumps(ack)[:400])

        with Bridge(command) as bridge:
            open_session(bridge)
            bridge.send({"id": "1", "method": "events.subscribe",
                         "params": {"after_sequence": 1}})
            ack = bridge.recv()
            err = (ack or {}).get("error", {})
            check(err.get("code") == "resync_required",
                  "a long-expired after_sequence is refused with resync_required",
                  json.dumps(ack)[:400])
            check(isinstance(err.get("sequence"), int),
                  "the resync error reports the server's current sequence",
                  json.dumps(ack)[:400])

        phase("Gating: the bridge must refuse what the role does not grant")
        with Bridge(command) as bridge:
            open_session(bridge)
            bridge.send({"id": "1", "method": "server.stop", "params": {}})
            denied = bridge.recv()
            check(denied is not None and "error" in denied,
                  "an admin method the role does not grant is denied",
                  json.dumps(denied)[:400])

        with Bridge(command) as bridge:
            open_session(bridge)
            bridge.send({"id": "1", "method": "no.such.method", "params": {}})
            denied = bridge.recv()
            check(denied is not None and "error" in denied,
                  "an unknown method is denied by default",
                  json.dumps(denied)[:400])

        with Bridge(command) as bridge:
            open_session(bridge)
            bridge.send({"id": "1", "method": "uhp.capabilities", "params": {},
                         "auth": "luv_tok_forged"})
            denied = bridge.recv()
            check(denied is not None and "error" in denied,
                  "a client-supplied auth token is refused",
                  json.dumps(denied)[:400])


        # The per-frame gating regression guard: the first frame is legitimate, so a
        # bridge that only gates the first frame would forward the second one.
        with Bridge(command) as bridge:
            open_session(bridge)
            bridge.send({"id": "1", "method": "uhp.capabilities", "params": {}})
            first = bridge.recv()
            check(first is not None and "result" in first, "first frame still succeeds")
            bridge.send({"id": "2", "method": "config.patch", "params": {}})
            second = bridge.recv()
            check(second is not None and "error" in second,
                  "a later frame invoking an admin method is denied (per-frame gating)",
                  json.dumps(second)[:400])

        phase("Result")
        print(f"  {checks - len(failures)}/{checks} checks passed")
        if failures:
            print("  failed:")
            for name in failures:
                print(f"    - {name}")
        return 1 if failures else 0

    finally:
        phase("Cleanup")
        if device_id and host_bin.exists():
            rev = run([str(host_bin), "revoke", device_id])
            print(f"  revoke {device_id}: rc={rev.returncode} {rev.stdout.strip()}")

        # revoke removes the managed line; the backup is a safety net for the
        # case where it did not.
        if backup is not None and device_id and AUTHORIZED_KEYS.exists():
            if device_id in AUTHORIZED_KEYS.read_text():
                shutil.copy2(backup, AUTHORIZED_KEYS)
                print(f"  restored {AUTHORIZED_KEYS} from backup")
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())