#!/usr/bin/env python3
"""Check transfers and previews from two QUIC clients in one shared pane."""

import os
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def wait_for(probe, failure):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        if result := probe():
            return result
        time.sleep(0.05)
    raise AssertionError(failure())


def check(binary, root):
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("ZELLIJ", "TMUX", "ERHU_"))}
    env.update(TMPDIR=str(root), ZELLIJ_SOCKET_DIR=str(root / "socket"),
               XDG_CONFIG_HOME=str(root / "config"), XDG_CACHE_HOME=str(root / "cache"),
               XDG_DATA_HOME=str(root / "data"), SHELL="/bin/sh", TERM="xterm-256color",
               PATH=f"{root}:{env['PATH']}")

    def run(*args, check=True):
        return subprocess.run(args, cwd=root, env=env, capture_output=True,
                              text=True, timeout=20, check=check)

    def tmux(*args, check=True):
        return run("tmux", "-f", "/dev/null", "-S", str(root / "tmux"), *args, check=check).stdout

    def capture(client):
        return tmux("capture-pane", "-p", "-t", client, check=False)

    def shell(client, command):
        tmux("send-keys", "-t", client, "-l", command)
        tmux("send-keys", "-t", client, "Enter")

    (root / "token").write_text(os.urandom(32).hex())
    (root / "index.html").write_text("<p>Preview routing</p>")
    opener = root / ("open" if sys.platform == "darwin" else "xdg-open")
    opener.write_text('#!/bin/sh\nprintf "%s\\n" "$1" >> "$PREVIEW_LOG"\n')
    opener.chmod(0o700)
    run("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", "/CN=localhost", "-addext", "subjectAltName=IP:127.0.0.1",
        "-addext", "basicConstraints=critical,CA:FALSE", "-keyout", "key.pem", "-out", "ca.pem")

    service = subprocess.Popen([binary, "service", "--listen", "127.0.0.1:0",
                                "--cert", "ca.pem", "--key", "key.pem", "--token-file", "token"],
                               cwd=root, env=env, stderr=subprocess.PIPE, text=True)
    try:
        assert select.select([service.stderr], [], [], 15)[0], "service startup timed out"
        listening = service.stderr.readline().strip()
        assert listening.startswith("erhu service listening on 127.0.0.1:"), listening
        port = listening.rsplit(":", 1)[1]
        for client in ("desktop", "phone"):
            (root / client).mkdir()
            source = root / f"{client}.txt"
            source.write_text(client)
            tmux("new-session", "-d", "-x", "130", "-y", "36", "-s", client, "env",
                 f"PREVIEW_LOG={root / (client + '.url')}", binary,
                 "connect", "127.0.0.1", "main", "--port", port, "--ca", str(root / "ca.pem"),
                 "--token-file", str(root / "token"), "--name", client, "--open-preview",
                 "--receive-dir", str(root / client), "--upload", str(source))
            wait_for(lambda: "SPC" in capture(client), lambda: capture(client))

        for sender, other in (("desktop", "phone"), ("phone", "desktop")):
            shell(sender, f"erhu-put ./from-{sender}")
            uploaded = root / f"from-{sender}"
            wait_for(uploaded.is_file, lambda: capture(sender))
            assert uploaded.read_text() == sender
            shell(sender, f"erhu-get ./from-{sender}")
            received = root / sender / uploaded.name
            wait_for(received.is_file, lambda: capture(sender))
            assert received.read_text() == sender
            assert not (root / other / uploaded.name).exists()

        shell("phone", "erhu-get --to desktop ./phone.txt")
        wait_for((root / "desktop" / "phone.txt").is_file, lambda: capture("phone"))
        assert not (root / "phone" / "phone.txt").exists()

        def count(client):
            path = root / (client + ".url")
            return len(path.read_text().splitlines()) if path.exists() else 0

        def preview(sender, receiver, expected, args=""):
            shell(sender, f"erhu-wv ./index.html {args} &")
            wait_for(lambda: count(receiver) == expected,
                     lambda: f"{sender} did not send preview to {receiver}\n{capture(sender)}")

        preview("desktop", "desktop", 1)
        assert count("phone") == 0
        preview("phone", "phone", 1)
        assert count("desktop") == 1
        preview("phone", "desktop", 2, "--to desktop")
        assert count("phone") == 1

        shell("desktop", "(touch waiting-preview; while [ ! -e release-preview ]; "
              "do sleep .05; done; erhu-wv ./index.html) &")
        wait_for((root / "waiting-preview").is_file, lambda: capture("desktop"))
        shell("phone", "printf '%s%s\\n' SUBMITTED _FROM_PHONE")
        wait_for(lambda: "SUBMITTED_FROM_PHONE" in capture("phone"), lambda: capture("phone"))
        (root / "release-preview").touch()
        wait_for(lambda: "use --to to choose a client: desktop, phone" in capture("desktop"),
                 lambda: capture("desktop"))
        assert (count("desktop"), count("phone")) == (2, 1)
        print("Transfers and previews followed each sender, respected --to, and asked when submissions overlapped.")
    finally:
        tmux("kill-server", check=False)
        service.terminate()
        service.wait(timeout=10)
        for path in (root / "socket").rglob("*"):
            if not path.is_socket():
                continue
            try:
                with socket.socket(socket.AF_UNIX) as peer:
                    peer.connect(str(path))
                    if sys.platform == "darwin":
                        pid = peer.getsockopt(0, 2)  # SOL_LOCAL, LOCAL_PEERPID
                        if pid > 1:
                            os.kill(pid, signal.SIGTERM)
                        continue
                    pid, _, _ = struct.unpack("3i", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                with os.fdopen(os.pidfd_open(pid), "rb") as process:
                    os.kill(pid, signal.SIGTERM)
                    assert select.select([process], [], [], 10)[0], "session did not exit"
            except OSError:
                continue


if __name__ == "__main__":
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    with tempfile.TemporaryDirectory(prefix="erpv-", dir="/tmp") as directory:
        check(binary, Path(directory))
