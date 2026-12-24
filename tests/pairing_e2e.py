#!/usr/bin/env python3
"""Verify first-run pairing and compiled and explicit relay authentication on loopback."""

import argparse
import contextlib
import http.client
import json
from pathlib import Path
import secrets
import shutil
import socket
import ssl
import subprocess
import tempfile

from e2e import Process, Relay, client_args, fail_client, make_certificates, run, secret_file
from receive_e2e import eventually, read_status


def exercise(args, root, cleanup):
    ca, _, key = make_certificates(root)
    bins = args.binaries
    client = bins / "pulsar-transfer"
    state = root / "receiver"
    inbox = root / "inbox"
    empty_token = secret_file(root / "empty", "")
    invalid_token = secret_file(root / "invalid", "invalid token syntax")
    explicit_token = secret_file(root / "override", secrets.token_hex(32))
    missing_token = root / "absent"

    def start(*command):
        child = Process(*command, stdin=subprocess.DEVNULL)
        cleanup.callback(child.close)
        return child

    def start_relay(binaries=bins, token=None, directory=root, port=None):
        relay = Relay(binaries, directory, key, token, ca, port=port, fixture=root)
        cleanup.callback(relay.close)
        relay.ready()
        return relay

    def address(url):
        return ["--relay", url, "--ca-file", ca]

    def receive(url, location=state):
        return [client, "receive", "--auto-pair", *address(url), "--state-dir", location,
                "--receive-dir", inbox]

    def enrollment(location=state):
        path = location / "pairing.json"
        return json.loads(path.read_text()) if path.is_file() else {}

    def wait_online(location=state):
        eventually(lambda: read_status(location).get("phase") == "waiting", "receiver online")

    def send(relay, pairing, *content, executable=client, token=None):
        return [executable, "send", "--code-file", pairing, *address(relay.url),
                *(("--token-file", token) if token is not None else ()),
                "--peer-timeout", "2", *content]

    def create(relay, label="created", token=None, executable=client):
        output = root / label
        child = Process(executable, "create", "--code-file", output, *address(relay.url),
                        *(("--token-file", token) if token is not None else ()))
        cleanup.callback(child.close)
        child.expect("Enter a line")
        assert output.stat().st_mode & 0o077 == 0
        assert output.read_text().startswith("p1-")
        assert not any("code:" in line for line in child.lines)
        child.quit()
        return output

    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    url = f"wss://127.0.0.1:{port}/v1/ws"

    first = start(*receive(url))
    eventually(lambda: enrollment().get("registered") is False, "pending registration")
    initial = enrollment()
    old_share = initial["code"]
    assert len(old_share) == 99 and len(bytes.fromhex(old_share[3:])) == 48
    pair_id, raw_code = old_share[3:35], old_share[35:]
    fail_client(receive(url), "another receiver is using")
    first.close()

    # Model a relay commit followed by a lost acknowledgement at the original receiver.
    interrupted = root / "interrupted"
    interrupted.mkdir(mode=0o700)
    shutil.copy2(state / "pairing.json", interrupted)
    relay = start_relay(port=port)
    landing = start(*receive(url, interrupted))
    eventually(lambda: enrollment(interrupted).get("registered") is True, "registration committed")
    landing.close()
    receiver = start(*receive(url))
    wait_online()
    assert enrollment() == dict(initial, registered=True)
    assert len(list(relay.state.glob("*.pair"))) == 1
    print("PASS offline first start, concurrent state lock and idempotent registration")

    old_file = secret_file(root / "old-code", old_share)
    bad_code = secret_file(root / "wrong-code", f"p1-{pair_id}{secrets.token_hex(32)}")
    for path, message in ((empty_token, "valid Bearer token"), (invalid_token, "valid Bearer token"),
                          (missing_token, "read Relay access token file"), (root, "read Relay access token file"),
                          (explicit_token, "HTTP 401")):
        fail_client(send(relay, old_file, "--text", "auth probe", token=path), message)
    fail_client(send(relay, bad_code, "--text", "pairing probe"), "invalid pair ID or pairing code")

    probe = http.client.HTTPSConnection("127.0.0.1", relay.port,
                                        context=ssl.create_default_context(cafile=str(ca)))
    try:
        probe.request("GET", "/v1/ws", headers={
            "Connection": "Upgrade", "Upgrade": "websocket", "Sec-WebSocket-Version": "13",
            "Sec-WebSocket-Key": "AAAAAAAAAAAAAAAAAAAAAA==",
        })
        assert probe.getresponse().status == 401
    finally:
        probe.close()

    joined = start(client, "join", "--code-file", old_file, *address(relay.url))
    joined.expect("Peer online.")
    assert joined.child.wait(timeout=10) == 0
    source = root / "合成 文件.txt"
    source.write_bytes(b"test receipt payload")
    run(*send(relay, old_file, "--text", "单码文本"))
    sent = run(*send(relay, old_file, "--file", source), text=True)
    assert "Send complete" in sent.stdout
    assert (inbox / source.name).read_bytes() == source.read_bytes()
    logs = state / "receive.log"
    eventually(lambda: "单码文本" in logs.read_text(), "text receipt")
    create(relay)
    print("PASS default authentication, single-code create/join/send, text delivery and file receipt")

    relay.close()
    eventually(lambda: read_status(state).get("phase") == "reconnecting", "disconnect")
    relay = start_relay(port=port)
    wait_online()
    receiver.close()
    receiver = start(*receive(url))
    wait_online()
    assert enrollment()["code"] == old_share
    snapshot = run(bins / "pulsar-relay", "rotate-code", pair_id, "--share-code",
                   "--runtime-dir", relay.runtime, text=True).stdout
    new_share = snapshot.split("Share code: ", 1)[1].strip()
    assert new_share[:35] == old_share[:35] and new_share != old_share
    assert receiver.child.wait(timeout=10) != 0
    fail_client(send(relay, old_file, "--text", "old code"), "invalid pair ID or pairing code")
    shutil.copy2(state / "pairing.json", interrupted)
    (interrupted / "pairing.json").write_text(json.dumps(initial))
    fail_client(receive(url, interrupted), "invalid pair ID or pairing code")
    fail_client([*receive(url), "--code-file", bad_code], "invalid pair ID or pairing code")
    assert enrollment()["code"] == old_share

    new_file = secret_file(root / "new-code", new_share)
    receiver = start(*receive(url), "--code-file", new_file)
    wait_online()
    assert enrollment()["code"] == new_share
    receiver.close()
    receiver = start(*receive(url))
    wait_online()
    run(*send(relay, new_file, "--text", "after rotation"))
    for item in (old_share, new_share, raw_code, explicit_token.read_text().strip()):
        assert item not in logs.read_text()
        assert item not in (state / "status.json").read_text()
        assert not any(item in line for line in relay.lines)
    receiver.close()
    relay.close()
    relay = start_relay(port=port)
    fail_client(send(relay, old_file, "--text", "old code"), "invalid pair ID or pairing code")
    print("PASS restart persistence, refresh and import, rejection of old join and registration")

    if args.reconfigured:
        old_client = relay.binaries / "pulsar-transfer"
        new_client = args.reconfigured / "pulsar-transfer"
        fail_client(send(relay, new_file, "--text", "mixed builds", executable=new_client), "HTTP 401")
        relay.close()
        relay = start_relay(binaries=args.reconfigured, port=port)
        fail_client(send(relay, new_file, "--text", "mixed builds", executable=old_client), "HTTP 401")
        create(relay, "reconfigured", executable=new_client)
        print("PASS changing the compile-time default invalidates the earlier default in both directions")
    relay.close()

    bad_overrides = [empty_token, invalid_token, missing_token, root]
    for override in bad_overrides:
        fail_client([bins / "pulsar-relay", "serve", "--listen", f"127.0.0.1:{port}",
                     "--cert-file", root / "right.pem", "--key-file", key, "--token-file", override,
                     "--state-dir", root / "never-created", "--runtime-dir", root / "never-used"],
                    "read access token file")
    assert not (root / "never-created").exists()
    if args.explicit_binaries:
        without_default = args.explicit_binaries / "pulsar-relay"
        fail_client([without_default, "serve", "--cert-file", root / "right.pem", "--key-file", key],
                    "requires --token-file")
        fail_client(send(relay, new_file, "--text", "missing token",
                         executable=args.explicit_binaries / "pulsar-transfer"), "use --token-file")

    relay = start_relay(token=explicit_token, port=port)
    fail_client(send(relay, new_file, "--text", "unmatched override"), "HTTP 401")
    override_state = root / "receiver-override"
    start(client, "receive", "--code-file", new_file, *address(relay.url),
          "--token-file", explicit_token, "--state-dir", override_state, "--receive-dir", inbox)
    wait_online(override_state)
    run(*send(relay, new_file, "--text", "matched override", token=explicit_token))
    print("PASS matching overrides, rejection of missing, malformed and unreadable token files")

    if args.legacy_binaries:
        legacy_root = root / "legacy"
        legacy_root.mkdir()
        old_relay = start_relay(binaries=args.legacy_binaries, token=explicit_token, directory=legacy_root)
        creator = Process(*client_args(old_relay, explicit_token, inbox))
        cleanup.callback(creator.close)
        old_id = creator.expect("Pair ID: ").split("Pair ID: ", 1)[1]
        old_code = creator.expect("Pair code: ").split("Pair code: ", 1)[1]
        creator.quit()
        old_relay.close()
        migrated = start_relay(token=explicit_token, directory=legacy_root, port=old_relay.port)
        legacy_file = secret_file(root / "legacy-raw", old_code)
        legacy_peer = Process(args.legacy_binaries / "pulsar-transfer", "join", old_id,
                              "--code-file", legacy_file, "--token-file", explicit_token,
                              *address(migrated.url))
        cleanup.callback(legacy_peer.close)
        legacy_peer.expect("Peer offline.")
        converted = secret_file(root / "converted-share", f"p1-{old_id}{old_code}")
        run(*send(migrated, converted, "--text", "old database", token=explicit_token))
        legacy_peer.expect("old database")
        print("PASS old relay database and old client join work with a single-code sender")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, help="Linux binaries with a shared synthetic default token")
    parser.add_argument("--reconfigured", type=Path, help="Binaries rebuilt with a different default")
    parser.add_argument("--explicit-binaries", type=Path, help="Binaries built without a default")
    parser.add_argument("--legacy-binaries", type=Path, help="Linux binaries from the previous release")
    args = parser.parse_args()
    for name, path in vars(args).items():
        if path is not None:
            setattr(args, name, path.resolve())
    with tempfile.TemporaryDirectory(prefix="pulsar-pair-") as folder, contextlib.ExitStack() as cleanup:
        exercise(args, Path(folder), cleanup)


if __name__ == "__main__":
    main()
