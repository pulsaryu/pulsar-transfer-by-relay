#!/usr/bin/env python3
"""Exercise the release binaries against disposable loopback WSS relays."""

import argparse
import contextlib
import hashlib
import http.client
from pathlib import Path
import re
import secrets
import signal
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time


CHUNK = 64 * 1024


def run(*args, **kwargs):
    return subprocess.run(args, check=True, capture_output=True, **kwargs)


def secret_file(path, value):
    path.write_text(value + "\n", encoding="ascii")
    path.chmod(0o600)
    return path


def make_certificates(directory, extra_ip=None):
    ca, other = directory / "ca.pem", directory / "other-ca.pem"
    for cert in (ca, other):
        run(
            "openssl", "req", "-new", "-x509", "-newkey", "ec",
            "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
            "-keyout", cert.with_suffix(".key"), "-out", cert,
            "-subj", f"/CN=Pulsar test {cert.stem}", "-days", "7", "-sha256",
            "-addext", "basicConstraints=critical,CA:TRUE,pathlen:0",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign",
        )
    key, csr = directory / "server.key", directory / "server.csr"
    run(
        "openssl", "req", "-new", "-newkey", "ec",
        "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
        "-keyout", key, "-out", csr, "-subj", "/CN=127.0.0.1",
    )
    for case in ("right", "wrong-ip", "expired"):
        cert = directory / f"{case}.pem"
        ips = "IP:127.0.0.1" + (f",IP:{extra_ip}" if extra_ip else "")
        if case == "wrong-ip":
            ips = "IP:127.0.0.2,DNS:127.0.0.1"
            if extra_ip:
                ips += f",DNS:{extra_ip}"
        conf = directory / f"{case}.conf"
        conf.write_text(
            f"""[ca]
default_ca = local_ca
[local_ca]
database = {directory / "index"}
new_certs_dir = {directory}
serial = {directory / "serial"}
certificate = {ca}
private_key = {ca.with_suffix(".key")}
default_md = sha256
policy = ca_policy
[ca_policy]
commonName = supplied
[server]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = serverAuth
subjectAltName = {ips}
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid
""",
            encoding="ascii",
        )
        if case == "expired":
            (directory / "index").touch()
            (directory / "serial").write_text("1000\n", encoding="ascii")
            run(
                "openssl", "ca", "-batch", "-notext", "-config", conf,
                "-extensions", "server", "-startdate", "20200101000000Z",
                "-enddate", "20200102000000Z", "-in", csr, "-out", cert,
            )
        else:
            run(
                "openssl", "x509", "-req", "-sha256", "-days", "3",
                "-CA", ca, "-CAkey", ca.with_suffix(".key"), "-CAcreateserial",
                "-extfile", conf, "-extensions", "server", "-in", csr, "-out", cert,
            )
    return ca, other, key


class Process:
    def __init__(self, *command, stdin=subprocess.PIPE):
        self.child = subprocess.Popen(
            command, stdin=stdin, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, encoding="utf-8", errors="replace",
        )
        self.lines = []
        self.condition = threading.Condition()
        self.closed = False
        self.reader = threading.Thread(target=self.read_output, daemon=True)
        self.reader.start()

    def read_output(self):
        with self.child.stdout as stdout:
            for line in stdout:
                with self.condition:
                    self.lines.append(line.rstrip("\n"))
                    self.condition.notify_all()
        with self.condition:
            self.closed = True
            self.condition.notify_all()

    def mark(self):
        with self.condition:
            return len(self.lines)

    def expect(self, text, start=0, seconds=15):
        end = time.monotonic() + seconds
        with self.condition:
            while True:
                for line in self.lines[start:]:
                    if text in line:
                        return line
                start = len(self.lines)
                remaining = end - time.monotonic()
                if self.closed or remaining <= 0:
                    output = re.sub(
                        r"((?:Pair|Share) code: )\S+", r"\1[redacted]", "\n".join(self.lines[-15:]),
                    )
                    raise AssertionError(f"Expected {text!r} in process output\n{output}")
                self.condition.wait(remaining)

    def send(self, line):
        self.child.stdin.write(line + "\n")
        self.child.stdin.flush()

    def quit(self):
        self.send("/quit")
        assert self.child.wait(timeout=10) == 0

    def close(self):
        if self.child.poll() is None:
            self.child.terminate()
            try:
                self.child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.child.wait(timeout=5)
        if self.child.stdin is not None:
            self.child.stdin.close()
        self.reader.join(timeout=5)


class Relay(Process):
    def __init__(self, binaries, directory, key, token, ca, case="right", port=None, fixture=None):
        fixture = fixture or directory
        self.runtime = directory / "run"
        self.state = directory / "state"
        self.ca = ca
        self.binaries = binaries
        if port is None:
            with socket.socket() as sock:
                sock.bind(("127.0.0.1", 0))
                port = sock.getsockname()[1]
        self.port = port
        self.url = f"wss://127.0.0.1:{port}/v1/ws"
        super().__init__(
            binaries / "pulsar-relay", "serve", "--listen", f"127.0.0.1:{port}",
            "--cert-file", fixture / f"{case}.pem", "--key-file", key,
            *(("--token-file", token) if token is not None else ()),
            "--state-dir", self.state, "--runtime-dir", self.runtime,
        )

    def ready(self, check_tls=True):
        self.expect("relay starting")
        context = ssl.create_default_context(cafile=str(self.ca)) if check_tls else None
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            try:
                if context is None:
                    with socket.create_connection(("127.0.0.1", self.port), timeout=1):
                        return
                conn = http.client.HTTPSConnection("127.0.0.1", self.port, timeout=1, context=context)
                try:
                    conn.request("GET", "/healthz")
                    reply = conn.getresponse()
                    assert (reply.status, reply.read()) == (200, b"ok\n")
                    return
                finally:
                    conn.close()
            except ConnectionRefusedError:
                time.sleep(0.05)
        raise AssertionError("Relay did not start")

    def rotate(self, pair_id):
        result = run(
            self.binaries / "pulsar-relay", "rotate-code", pair_id,
            "--runtime-dir", self.runtime, text=True,
        )
        return result.stdout.split("Pair code: ", 1)[1].strip()


def client_args(relay, token, receive, pair=None, ca=None):
    command = ["create"] if pair is None else ["join", pair[0], "--code-file", pair[1]]
    return [
        relay.binaries / "pulsar-transfer", *command, "--relay", relay.url,
        "--ca-file", ca or relay.ca, "--token-file", token, "--receive-dir", receive,
    ]


def fail_client(args, text):
    result = subprocess.run(args, stdin=subprocess.DEVNULL, capture_output=True, encoding="utf-8", timeout=15)
    assert result.returncode != 0 and text in result.stderr, result.stderr
    assert "Send complete" not in result.stdout and "Text sent through the relay" not in result.stdout


def file_hash(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def make_large_file(path, mib):
    pattern = bytes(range(256)) * 4096
    with path.open("wb") as file:
        for index in range(mib):
            file.write(struct.pack(">I", index))
            file.write(pattern[4:])


def peak_rss(process):
    status = Path(f"/proc/{process.child.pid}/status").read_text()
    return int(re.search(r"^VmHWM:\s+(\d+)", status, re.MULTILINE)[1])


def wait_for_partial(directory):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if any(directory.glob(".pulsar-*.part")):
            return
        time.sleep(0.005)
    raise AssertionError("Transfer never created a temporary file")


def exercise_send(binaries, relay, token, wrong_token, wrong_ca, directory,
                  large, expected_hash, interrupted, manage):
    receive = directory / "received"
    receiver = manage(Process(*client_args(relay, token, receive)))
    pair_id = receiver.expect("Pair ID: ").split("Pair ID: ", 1)[1]
    code = receiver.expect("Pair code: ").split("Pair code: ", 1)[1]
    code_file = secret_file(directory / "pair-code", code)
    pair = pair_id, code_file
    mark = relay.mark()
    receiver.quit()
    relay.expect("client disconnected", mark)

    def send_args(*options, pairing=pair, access=token, ca=relay.ca, url=relay.url):
        return [binaries / "pulsar-transfer", "send", pairing[0], "--relay", url,
                "--ca-file", ca, "--token-file", access, "--code-file", pairing[1], *options]

    body = "一次性正文 🛰\n第二行"
    fail_client(send_args(), "required arguments were not provided")
    fail_client(send_args("--text", body, "--file", large), "cannot be used with")
    fail_client(send_args("--text", body, "--peer-timeout", "0"), "invalid value")
    fail_client(send_args("--text", "界" * 2731), "text exceeds 8192 UTF-8 bytes")
    fail_client(send_args("--file", directory / "missing.file"), "open source file")
    for credential in ("--token-file", "--code-file"):
        missing = send_args("--text", body)
        index = missing.index(credential)
        del missing[index:index + 2]
        fail_client(missing, credential)
    fail_client(send_args("--text", body, pairing=("bad-id", code_file)), "invalid pair ID")
    fail_client(send_args("--text", body, pairing=(secrets.token_hex(16), code_file)), "invalid pair ID or pairing code")
    wrong_code = secret_file(directory / "wrong-code", secrets.token_hex(32))
    fail_client(send_args("--text", body, pairing=(pair_id, wrong_code)), "invalid pair ID or pairing code")
    fail_client(send_args("--text", body, access=wrong_token), "HTTP 401")
    fail_client(send_args("--text", body, ca=wrong_ca), "UnknownIssuer")
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        url = f"wss://127.0.0.1:{listener.getsockname()[1]}/v1/ws"
        fail_client(send_args("--text", body, "--connect-timeout", "1", url=url), "TLS handshake timed out")
    fail_client(send_args("--text", body, "--peer-timeout", "1"), "timed out waiting for peer to join")
    print("PASS send CLI validation, credentials, TLS, connect deadline, missing source and offline timeout", flush=True)

    sender = manage(Process(*send_args("--text", body), stdin=subprocess.DEVNULL))
    sender.expect("Peer offline.")
    receiver = manage(Process(*client_args(relay, token, receive, pair)))
    receiver.expect("Peer online.")
    receiver.expect("Peer: 一次性正文 🛰\\n第二行")
    sender.expect("Text sent through the relay.")
    assert sender.child.wait(timeout=10) == 0
    receiver.expect("Peer offline.")
    assert [line for line in receiver.lines if line.startswith("Peer: ")] == ["Peer: 一次性正文 🛰\\n第二行"]
    print("PASS send waits for peer, delivers exactly one UTF-8 text body and closes", flush=True)

    empty = directory / "空 文件.txt"
    empty.touch()
    for source, size in ((empty, 0), (large, large.stat().st_size)):
        mark = relay.mark()
        peer_mark = receiver.mark()
        sender = manage(Process(*send_args("--file", source), stdin=subprocess.DEVNULL))
        sender.expect(f"Send complete ({size} bytes): {source.name}", seconds=180)
        assert sender.child.wait(timeout=10) == 0
        relay.expect("file receipt confirmed", mark)
        receiver.expect("Peer offline.", peer_mark)
    assert (receive / empty.name).read_bytes() == b""
    assert file_hash(receive / large.name) == expected_hash
    assert sorted(path.name for path in receive.iterdir()) == sorted([empty.name, large.name])
    print(f"PASS send waits for receipt and exits, empty and {large.stat().st_size} byte file verified by receiver hash", flush=True)

    peer_mark = receiver.mark()
    receiver.child.send_signal(signal.SIGSTOP)
    try:
        fail_client(send_args("--file", large, "--idle-timeout", "1"), "timed out waiting for the receiver to accept the file")
    finally:
        receiver.child.send_signal(signal.SIGCONT)
    receiver.expect("Peer offline.", peer_mark)
    assert not list(receive.glob(".pulsar-*.part"))
    sender = manage(Process(*send_args("--file", interrupted), stdin=subprocess.DEVNULL))
    wait_for_partial(receive)
    receiver.close()
    sender.expect("file send failed before receipt")
    sender.expect("peer disconnected")
    assert sender.child.wait(timeout=10) != 0
    assert not any("Send complete" in line for line in sender.lines)

    unusable_dir = directory / "ordinary-file"
    unusable_dir.touch()
    receiver = manage(Process(*client_args(relay, token, unusable_dir, pair)))
    receiver.expect("Peer offline.")
    fail_client(send_args("--file", empty), "receiver could not write or publish the file")
    receiver.quit()
    print("PASS send exits nonzero on receiver stall, rejection and disconnect before receipt", flush=True)


def exercise(binaries, directory, mib, cleanup, compat_binaries=None):
    ca, wrong_ca, key = make_certificates(directory)
    access_token = secrets.token_hex(32)
    token = secret_file(directory / "token", access_token)
    wrong_token = secret_file(directory / "other-token", secrets.token_hex(32))
    recv_a, recv_b = directory / "recv-a", directory / "recv-b"

    def manage(process):
        cleanup.callback(process.close)
        return process

    relay = manage(Relay(binaries, directory, key, token, ca))
    relay.ready()
    output = run(
        "openssl", "s_client", "-connect", f"127.0.0.1:{relay.port}", "-tls1_2",
        "-cipher", "ECDHE-ECDSA-AES128-GCM-SHA256", "-CAfile", ca,
        "-verify_ip", "127.0.0.1", "-verify_return_error", "-brief",
        input="", text=True, timeout=10,
    )
    assert "TLSv1.2" in output.stderr and "ECDHE-ECDSA-AES128-GCM-SHA256" in output.stderr
    old_tls = subprocess.run(
        ["openssl", "s_client", "-connect", f"127.0.0.1:{relay.port}", "-tls1_1",
         "-cipher", "ECDHE-ECDSA-AES128-SHA:@SECLEVEL=0", "-brief"],
        input="", capture_output=True, text=True, timeout=10,
    )
    assert old_tls.returncode != 0 and "alert" in old_tls.stderr, old_tls.stderr
    fail_client(client_args(relay, wrong_token, recv_a), "HTTP 401")
    default_trust = client_args(relay, token, recv_a)
    ca_index = default_trust.index("--ca-file")
    del default_trust[ca_index:ca_index + 2]
    fail_client(default_trust, "UnknownIssuer")
    fail_client(client_args(relay, token, recv_a, ca=directory / "missing-ca.pem"), "open relay CA file")
    fail_client(client_args(relay, token, recv_a, ca=wrong_ca), "UnknownIssuer")
    for case, error in (("wrong-ip", "certificate not valid for name"), ("expired", "expired")):
        disk = directory / case
        disk.mkdir()
        other = manage(Relay(binaries, disk, key, token, ca, case, fixture=directory))
        other.ready(check_tls=False)
        fail_client(client_args(other, token, recv_a), error)
        other.close()
    print("PASS HTTPS /healthz, TLS 1.2 ECDSA GCM, TLS 1.1 rejected, Bearer auth, default and explicit CA selection, rejects wrong CA/IP and expired certificate", flush=True)

    a = manage(Process(*client_args(relay, token, recv_a)))
    pair_id = a.expect("Pair ID: ").split("Pair ID: ", 1)[1]
    old_code = a.expect("Pair code: ").split("Pair code: ", 1)[1]
    pair = pair_id, secret_file(directory / "pair-code", old_code)
    b = manage(Process(*client_args(relay, token, recv_b, pair)))
    b.expect("Peer online.")
    a.expect("Peer online.")
    fail_client(client_args(relay, token, recv_b, pair), "pair already has two online clients")
    assert relay.state.stat().st_mode & 0o777 == 0o700
    assert relay.runtime.stat().st_mode & 0o777 == 0o700
    assert (relay.runtime / "admin.sock").stat().st_mode & 0o777 == 0o600
    record = relay.state / f"{pair_id}.pair"
    assert record.stat().st_mode & 0o777 == 0o600 and old_code not in record.read_text()
    a.send("你好，来自甲端 🛰")
    b.send("收到，乙端回信")
    b.expect("Peer: 你好，来自甲端 🛰")
    a.expect("Peer: 收到，乙端回信")
    print("PASS reusable pair, third client refused, private state and administration, bidirectional Chinese text", flush=True)

    source_a, source_b = directory / "from-a", directory / "from-b"
    source_a.mkdir()
    source_b.mkdir()
    empty = source_a / "空 文件.txt"
    empty.touch()
    returning = source_b / "回程 文件.bin"
    returning.write_bytes(secrets.token_bytes(CHUNK * 2 + 17))
    a.send(f'/send "{empty}"')
    b.send(f"/send {returning}")
    a.expect("Send complete (0 bytes)")
    b.expect("Send complete (131089 bytes)")
    assert (recv_b / empty.name).read_bytes() == b""
    assert (recv_a / returning.name).read_bytes() == returning.read_bytes()
    empty.write_bytes(b"keep original")
    mark = a.mark()
    a.send(f"/send {empty}")
    a.expect("Send complete (13 bytes)", mark)
    assert (recv_b / empty.name).read_bytes() == b""
    assert (recv_b / "空 文件 (1).txt").read_bytes() == b"keep original"
    print("PASS concurrent transfers in both directions, empty file, Chinese/spaced filename, collision preserves original", flush=True)

    large = source_a / "大 文件.bin"
    make_large_file(large, mib)
    a.send(f"/send {large}")
    transfer_size = mib * 1024 * 1024
    a.expect(f"Send complete ({transfer_size} bytes)", seconds=180)
    expected_hash = file_hash(large)
    assert file_hash(recv_b / large.name) == expected_hash
    peaks = (peak_rss(relay), peak_rss(a), peak_rss(b))
    assert all(value < 96 * 1024 for value in peaks), peaks
    print(f"PASS {mib} MiB SHA-256 {expected_hash}. Peak RSS KiB relay/sender/receiver {peaks}", flush=True)
    (recv_b / large.name).unlink()

    mark = a.mark()
    b.quit()
    a.expect("Peer offline.", mark)
    # Keep the client alive while the OS rejects a write beyond the limit.
    wrapper = (
        "import os,resource,signal,sys;"
        "signal.signal(signal.SIGXFSZ, signal.SIG_IGN);"
        "resource.setrlimit(resource.RLIMIT_FSIZE,(65536,65536));"
        "os.execv(sys.argv[1],sys.argv[1:])"
    )
    limit_dir = directory / "limited-receiver"
    b = manage(Process(sys.executable, "-c", wrapper, *client_args(relay, token, limit_dir, pair)))
    b.expect("Peer online.")
    a.expect("Peer online.", mark)
    mark = a.mark()
    a.send(f"/send {large}")
    b.expect("File too large")
    a.expect("receiver could not write or publish the file", mark)
    assert not list(limit_dir.iterdir())
    assert not any("Send complete" in line for line in a.lines[mark:])
    mark = a.mark()
    b.quit()
    a.expect("Peer offline.", mark)
    b = manage(Process(*client_args(relay, token, recv_b, pair)))
    b.expect("Peer online.")
    a.expect("Peer online.", mark)
    print("PASS drop and repeated code reuse; actual write failure reported on both ends with temporary file removed", flush=True)

    interrupted = source_a / "interrupt.bin"
    with interrupted.open("wb") as file:
        file.truncate(1024 * 1024 * 1024)
    a.send(f"/send {interrupted}")
    wait_for_partial(recv_b)
    a.close()
    b.expect("Receive stopped after")
    b.expect("Peer offline.")
    assert not list(recv_b.glob(".pulsar-*.part")) and not (recv_b / interrupted.name).exists()
    print("PASS sender interruption removes incomplete file and reports peer offline", flush=True)

    relay.close()
    b.expect("Relay disconnected.")
    original_log = "\n".join(relay.lines)
    relay = manage(Relay(binaries, directory, key, token, ca, port=relay.port))
    relay.ready()
    a = manage(Process(*client_args(relay, token, recv_a, pair)))
    a.expect("Peer offline.")
    b = manage(Process(*client_args(relay, token, recv_b, pair)))
    a.expect("Peer online.")
    b.expect("Peer online.")
    a.send(f"/send {interrupted}")
    wait_for_partial(recv_b)
    new_code = relay.rotate(pair_id)
    a.expect("pairing code rotated")
    b.expect("pairing code rotated")
    b.expect("Receive stopped after")
    assert not list(recv_b.glob(".pulsar-*.part")) and not (recv_b / interrupted.name).exists()
    assert new_code != old_code and new_code not in record.read_text()
    fail_client(client_args(relay, token, recv_b, pair), "invalid pair ID or pairing code")
    new_pair = pair_id, secret_file(directory / "rotated-code", new_code)
    a = manage(Process(*client_args(relay, token, recv_a, new_pair)))
    a.expect("Peer offline.")
    rotated_log = "\n".join(relay.lines)
    relay.close()
    a.expect("Relay disconnected.")
    relay = manage(Relay(binaries, directory, key, token, ca, port=relay.port))
    relay.ready()
    fail_client(client_args(relay, token, recv_b, pair), "invalid pair ID or pairing code")
    a = manage(Process(*client_args(relay, token, recv_a, new_pair)))
    b = manage(Process(*client_args(relay, token, recv_b, new_pair)))
    a.expect("Peer online.")
    b.expect("Peer online.")
    a.send("重启和刷新后重新配对")
    b.expect("Peer: 重启和刷新后重新配对")
    a.quit()
    b.quit()
    logs = "\n".join((original_log, rotated_log, *relay.lines))
    for private in (access_token, old_code, new_code, "你好，来自甲端", empty.name, large.name):
        assert private not in logs, "Relay log leaked credentials or content"
    print("PASS restart and code reuse, rotation disconnects both and cleans active receive, old code rejected immediately and after restart, new code persists, relay logs exclude credentials and content", flush=True)
    send_dir = directory / "one-shot"
    send_dir.mkdir()
    if compat_binaries is not None:
        relay = manage(Relay(compat_binaries, send_dir, key, token, ca, fixture=directory))
        relay.ready()
    exercise_send(binaries, relay, token, wrong_token, wrong_ca, send_dir, large, expected_hash, interrupted, manage)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, help="Directory containing both Linux binaries")
    parser.add_argument("--mib", type=int, default=1024, help="Large-file fixture size (default 1024 MiB)")
    parser.add_argument("--compat-binaries", type=Path, help="Directory for the earlier relay and receiving client used by the send tests")
    args = parser.parse_args()
    if args.mib < 1:
        parser.error("--mib must be positive")
    compat_binaries = args.compat_binaries.resolve() if args.compat_binaries else None
    with tempfile.TemporaryDirectory(prefix="pulsar-e2e-") as directory, contextlib.ExitStack() as cleanup:
        exercise(args.binaries.resolve(), Path(directory), args.mib, cleanup, compat_binaries)


if __name__ == "__main__":
    main()
