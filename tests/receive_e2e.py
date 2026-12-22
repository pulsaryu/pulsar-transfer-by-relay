#!/usr/bin/env python3
"""Exercise the unattended receiver against an isolated, persistent WSS relay."""

import argparse
import contextlib
import json
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
import time

from e2e import Process, Relay, client_args, file_hash, make_certificates, secret_file


def eventually(check, label, seconds=20):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(0.05)
    raise AssertionError(f"Timed out waiting for {label}")


def exercise(client, sender, relay_binaries, root, stack):
    ca, wrong_ca, key = make_certificates(root)
    token = secret_file(root / "token", secrets.token_hex(32))
    wrong_token = secret_file(root / "wrong-token", secrets.token_hex(32))
    wrong_code = secret_file(root / "wrong-code", secrets.token_hex(32))
    relay = Relay(relay_binaries, root, key, token, ca)
    stack.callback(relay.close)
    relay.ready()
    creator = Process(sender, *client_args(relay, token, root / "unused")[1:])
    stack.callback(creator.close)
    pair_id = creator.expect("Pair ID: ").split("Pair ID: ", 1)[1]
    code = creator.expect("Pair code: ").split("Pair code: ", 1)[1]
    code_file = secret_file(root / "pair-code", code)
    mark = relay.mark()
    creator.quit()
    relay.expect("client disconnected", mark)

    state, receive = root / "receiver", root / "received"
    staging = receive / ".pulsar-incoming"

    def receive_args(state=state, receive=receive, access=token, trust=ca, url=relay.url,
                     pairing=code_file):
        return [
            client, "receive", pair_id, "--relay", url, "--ca-file", trust,
            "--token-file", access, "--code-file", pairing,
            "--receive-dir", receive, "--state-dir", state,
        ]

    def send_args(*options):
        return [
            sender, "send", pair_id, "--relay", relay.url, "--ca-file", ca,
            "--token-file", token, "--code-file", code_file, *options,
        ]

    def read_status(state):
        path = state / "status.json"
        return json.loads(path.read_text()) if path.exists() else {}

    def wait_status(phase, state=state, **fields):
        def matches():
            value = read_status(state)
            return value if value.get("phase") == phase and all(
                value.get(name) == expected for name, expected in fields.items()
            ) else None
        return eventually(matches, f"{state.name} status {phase}")

    def events(state=state):
        path = state / "receive.log"
        if not path.exists():
            return []
        return [json.loads(line) for line in path.read_text().split("\n")[:-1]]

    def texts():
        return [event["text"] for event in events() if event["event"] == "text_received"]

    def start(*args):
        process = Process(*args, stdin=subprocess.DEVNULL)
        stack.callback(process.close)
        return process

    def send(*args):
        return subprocess.run(send_args(*args), stdin=subprocess.DEVNULL, check=True,
                              capture_output=True, text=True, timeout=25)

    receiver = start(*receive_args())
    idle = wait_status("waiting", peer_online=False)
    assert idle["recent"] == [] and not idle["file"]
    assert receiver.child.poll() is None

    duplicate = start(*receive_args())
    duplicate.expect("another receiver is using")
    assert duplicate.child.wait(timeout=5) != 0
    assert not any(event["event"] == "receiver_fault" for event in events())

    body = "后台接收 UTF-8 正文 🛰\n第二行"
    assert "Text sent through the relay" in send("--text", body).stdout
    eventually(lambda: texts() == [body], "text stored exactly once")

    source = root / "连续 接收.bin"
    source.write_bytes(bytes(range(256)) * 8193)
    mark = relay.mark()
    assert "Send complete" in send("--file", source).stdout
    relay.expect("file receipt confirmed", mark)
    assert file_hash(receive / source.name) == file_hash(source)
    eventually(lambda: len(read_status(state).get("recent", [])) == 2, "recent receipt snapshot")
    current = wait_status("waiting", peer_online=False)
    assert current["recent"][0]["name"] == source.name
    assert current["recent"][0]["bytes"] == source.stat().st_size
    assert current["recent"][1]["name"] is None
    assert receiver.child.poll() is None
    print("PASS unattended receiver accepts consecutive text and file sends, confirms SHA-256 and stays online")

    send("--text", f"token={token.read_text().strip()} code={code}")
    eventually(lambda: texts()[-1] == "token=[redacted] code=[redacted]", "credential redaction")
    for name in ("status.json", "receive.log"):
        content = (state / name).read_text()
        assert token.read_text().strip() not in content and code not in content
    assert token.stat().st_mode & 0o777 == code_file.stat().st_mode & 0o777 == 0o600
    assert (state / "receive.log").stat().st_mode & 0o777 == 0o600
    print("PASS log redacts configured secrets and preserves credential file permissions")

    large = root / "interrupted.bin"
    with large.open("wb") as file:
        file.truncate(1024 * 1024 * 1024)
    transfer = start(*send_args("--file", large))
    eventually(lambda: any(staging.glob(".pulsar-*.part")), "an in-progress temporary file")
    transfer.child.kill()
    assert transfer.child.wait(timeout=10) != 0
    wait_status("waiting", peer_online=False)
    eventually(lambda: not any(staging.glob(".pulsar-*.part")), "partial file removal")
    assert not (receive / large.name).exists()
    assert any(event["event"] == "receive_failed" for event in events())
    print("PASS sender interruption removes the partial file and leaves the receiver ready")

    relay.close()
    wait_status("reconnecting")
    eventually(lambda: any(event.get("retry_seconds") == 2 for event in events()), "increased backoff")
    relay = Relay(relay_binaries, root, key, token, ca, port=relay.port)
    stack.callback(relay.close)
    relay.ready()
    wait_status("waiting", peer_online=False)
    send("--text", "reconnected to the same pair")
    eventually(lambda: texts()[-1] == "reconnected to the same pair", "text after reconnect")
    assert receiver.child.poll() is None
    print("PASS relay restart triggers bounded backoff and rejoins the same persisted pair")

    # A forced receiver termination leaves no opportunity for destructors.
    transfer = start(*send_args("--file", large))
    eventually(lambda: any(staging.glob(".pulsar-*.part")), "partial file before receiver kill")
    receiver.child.kill()
    receiver.child.wait(timeout=10)
    assert transfer.child.wait(timeout=10) != 0
    assert list(staging.glob(".pulsar-*.part"))
    receiver = start(*receive_args())
    eventually(lambda: any(event["event"] == "abandoned_files_removed" for event in events()), "startup cleanup")
    current = wait_status("waiting", peer_online=False)
    assert not list(staging.glob(".pulsar-*.part"))
    assert current["recent"]
    receiver.child.terminate()
    assert receiver.child.wait(timeout=10) == 0
    assert read_status(state)["phase"] == "stopped"
    print("PASS restart cleans crash remnants and retains recent receipts, SIGTERM records stopped")

    for label, kwargs, diagnostic in (
        ("auth", {"access": wrong_token}, "HTTP 401"),
        ("settings", {"url": "https://127.0.0.1/"}, "wss://IP"),
        ("missing-token", {"access": root / "nonexistent-token"}, "read Relay access token"),
        ("pairing", {"pairing": wrong_code}, "invalid pair ID or pairing code"),
        ("tls", {"trust": wrong_ca}, "UnknownIssuer"),
    ):
        state_path = root / label
        child = start(*receive_args(state=state_path, **kwargs))
        failed = wait_status("fault", state=state_path)
        assert diagnostic in failed["detail"]
        assert any(diagnostic in entry.get("error", "") for entry in events(state_path))
        if label == "tls":
            assert child.child.poll() is None
            child.child.terminate()
            assert child.child.wait(timeout=10) == 0
        else:
            assert child.child.wait(timeout=10) != 0
    print("PASS configuration, TLS and authentication failures are visible in local status and logs")

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(5)
        port = listener.getsockname()[1]
        state_path = root / "tls-interrupted"
        child = start(*receive_args(state=state_path, url=f"wss://127.0.0.1:{port}/v1/ws"))
        connection, _ = listener.accept()
        with connection:
            connection.settimeout(5)
            assert connection.recv(1)
        interrupted = wait_status("reconnecting", state=state_path)
        assert "relay transport interrupted during TLS handshake" in interrupted["detail"]
        child.child.terminate()
        assert child.child.wait(timeout=10) == 0
    print("PASS a TCP failure during TLS raises a reconnecting state")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, help="Directory containing the new Linux binaries")
    parser.add_argument("--relay", type=Path, help="Directory containing a previous pulsar-relay")
    parser.add_argument("--sender", type=Path, help="Path to a previous pulsar-transfer with send")
    args = parser.parse_args()
    binaries = args.binaries.resolve()
    relay = args.relay.resolve() if args.relay else binaries
    sender = args.sender.resolve() if args.sender else binaries / "pulsar-transfer"
    with tempfile.TemporaryDirectory(prefix="pulsar-receive-") as directory, contextlib.ExitStack() as stack:
        exercise(binaries / "pulsar-transfer", sender, relay, Path(directory), stack)


if __name__ == "__main__":
    main()
