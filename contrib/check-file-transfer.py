#!/usr/bin/env python3
"""Exercise erhu/2 with a TLS service and two clients in an isolated tmux server."""

import http.cookiejar
import os
import re
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import HTTPCookieProcessor, Request, build_opener


def wait(get, timeout=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if result := get():
            return result
        time.sleep(0.05)
    raise AssertionError("timed out waiting for Erhu")


def smoke(binary, root):
    env = {key: value for key, value in os.environ.items()
           if key not in {"TMUX", "SSH_TTY", "ERHU_REMOTE_CLIPBOARD"} and not key.startswith("ZELLIJ")}
    env.update(ZELLIJ_SOCKET_DIR=str(root / "socket"), XDG_CACHE_HOME=str(root / "cache"),
               XDG_DATA_HOME=str(root / "data"), XDG_CONFIG_HOME=str(root / "config"),
               SHELL=os.environ.get("ERHU_TEST_SHELL", shutil.which("zsh") or "/bin/bash"),
               TERM="xterm-256color")

    def run(*args, check=True):
        return subprocess.run(args, cwd=root, env=env, text=True, capture_output=True,
                              check=check, timeout=25)

    def tmux(*args, check=True):
        return run("tmux", "-S", str(root / "tmux"), *args, check=check).stdout

    def shell(command, client="host"):
        tmux("send-keys", "-t", client, "-l", command)
        tmux("send-keys", "-t", client, "Enter")

    def capture(client):
        return tmux("capture-pane", "-pt", client, check=False)

    def shown(client, value):
        return wait(lambda: value in capture(client))

    run("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", "/CN=localhost", "-addext", "subjectAltName=IP:127.0.0.1",
        "-addext", "basicConstraints=critical,CA:FALSE",
        "-keyout", "key.pem", "-out", "cert.pem")
    (root / "token").write_text(os.urandom(32).hex())
    cfg = root / "config.kdl"
    cfg.write_text("")
    for name in ("receive", "other", "incoming", "site"):
        (root / name).mkdir()
    site = root / "site"
    (site / "assets").mkdir()
    (site / "index.html").write_text('<link rel="stylesheet" href="/assets/site.css">OK')
    (site / "assets" / "site.css").write_text("body { color: blue }")
    payload = b"\x00\xff" * 25000
    (site / "assets" / "data.bin").write_bytes(payload)
    (site / "escape").symlink_to(root / "token")
    upload = root / "source"
    upload.mkdir()
    (upload / ".dotfile").write_bytes(payload)
    openers = root / "openers"
    openers.mkdir()
    for executable in ("open", "xdg-open"):
        opener = openers / executable
        opener.write_text('#!/bin/sh\nprintf "%s\\n" "$1" > "$ERHU_TEST_PREVIEW_URL"\n')
        opener.chmod(0o700)

    def peer_pid(path):
        with socket.socket(socket.AF_UNIX) as peer:
            peer.connect(str(path))
            credentials = peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
            return struct.unpack("3i", credentials)[0]

    server = None
    main_socket = None
    created = None
    try:
        server = subprocess.Popen(
            [str(binary), "service", "--listen", "127.0.0.1:0", "--cert", "cert.pem",
             "--key", "key.pem", "--token-file", "token"],
            cwd=root, env={key: value for key, value in env.items() if key != "TERM"},
            stderr=subprocess.PIPE, text=True,
        )
        listening = server.stderr.readline()
        assert listening.startswith("erhu service listening on 127.0.0.1:"), listening
        port = listening.strip().rsplit(":", 1)[1]
        remote_args = ["--port", port, "--ca", str(root / "cert.pem")]

        def remote_sessions():
            return run(binary, "remote-ls", "127.0.0.1", *remote_args,
                       "--token-file", "token").stdout.splitlines()

        def find_main_socket(previous_pid=None):
            for entry in (root / "socket").rglob("*"):
                if entry.is_socket() and re.fullmatch(r"[0-9a-f]{12}", entry.name):
                    try:
                        if peer_pid(entry) != previous_pid:
                            return entry
                    except OSError:
                        continue
            return None

        assert remote_sessions() == ["main"]
        assert run(binary, "kill-session", "main", check=False).returncode != 0
        (root / "wrong-token").write_text(os.urandom(32).hex())
        rejected = run(binary, "remote-ls", "127.0.0.1", *remote_args,
                       "--token-file", "wrong-token", check=False)
        assert rejected.returncode != 0 and "session list rejected" in rejected.stderr
        main_socket = wait(find_main_socket)
        previous_pid = peer_pid(main_socket)
        os.kill(previous_pid, signal.SIGKILL)
        main_socket = wait(lambda: find_main_socket(previous_pid))
        wait(lambda: remote_sessions() == ["main"])

        def connect_with_hook(client):
            hook = root / f"{client}-ime"
            hook.write_text('#!/bin/sh\nprintf "%s %s\\n" "$1" "$2" >> "$0.events"\n')
            hook.chmod(0o700)
            tmux("new-session", "-d", "-x", "130", "-y", "36", "-s", client, str(binary),
                 "connect", "127.0.0.1", *remote_args, "--token-file", str(root / "token"),
                 "--input-method-hook", str(hook))
            wait(lambda: re.search(r"SPC\s+main\b", capture(client)))

        def ime_events(client):
            path = root / f"{client}-ime.events"
            return path.read_text().splitlines() if path.exists() else []

        connect_with_hook("default")
        connect_with_hook("observer")
        tmux("send-keys", "-t", "default", "C-d")
        shown("default", "Commands")
        first = wait(lambda: next(iter(ime_events("default")), None))
        assert first.startswith("ascii ") and ime_events("observer") == []
        tmux("send-keys", "-t", "observer", "C-d")
        shown("observer", "Commands")
        second = wait(lambda: next(iter(ime_events("observer")), None))
        assert second.startswith("ascii ") and first != second
        assert ime_events("default") == [first]
        tmux("send-keys", "-t", "default", "Escape")
        wait(lambda: ime_events("default") == [first, first.replace("ascii", "restore", 1)])
        assert ime_events("observer") == [second]
        tmux("send-keys", "-t", "observer", "-l", "\x1b[<0;2;2M\x1b[<0;2;2m")
        wait(lambda: ime_events("observer") == [second, second.replace("ascii", "restore", 1)])
        tmux("send-keys", "-t", "observer", "C-d")
        wait(lambda: len(ime_events("observer")) == 3)
        observer_pid = int(tmux("display-message", "-p", "-t", "observer", "#{pane_pid}"))
        os.kill(observer_pid, signal.SIGTERM)
        wait(lambda: len(ime_events("observer")) == 4)
        assert ime_events("observer")[-1] == ime_events("observer")[-2].replace("ascii", "restore", 1)

        wait(lambda: re.search(r"SPC\s+main\b", capture("default")))
        shell(r"""printf 'ERHU_TERM=%s\n' "$TERM" """, "default")
        reported_term = wait(lambda: re.search(r"^ERHU_TERM=(.*)$", capture("default"), re.MULTILINE))
        assert reported_term[1] == "xterm-256color", reported_term[0]
        # Simulate a TUI that only forwards copies when it detects a remote PTY.
        # The detached tmux server consumes OSC 52 in its private paste buffer.
        tmux("set-option", "-s", "set-clipboard", "on")
        shell(r"""[ "$SSH_TTY" = "$(tty)" ] && printf '\033]52;c;L3RtcC9hIGIucGRm\007'""", "default")
        wait(lambda: tmux("show-buffer", check=False) == "/tmp/a b.pdf")
        shell(r"clear && printf 'ERHU_CLEAR_OK\n'", "default")
        wait(lambda: re.search(r"^ERHU_CLEAR_OK$", capture("default"), re.MULTILINE))
        shell(r"""IFS= read -r text; printf 'ERHU_INPUT=%s\n' "$text" """, "default")
        tmux("send-keys", "-t", "default", "c", "l", "e", "a", "r", "Enter")
        reported_input = wait(lambda: re.search(r"^ERHU_INPUT=(.*)$", capture("default"), re.MULTILINE))
        assert reported_input[1] == "clear", reported_input[0]
        tmux("send-keys", "-t", "default", "C-d")
        shown("default", "Commands")
        tmux("send-keys", "-t", "default", "e", "m")
        shown("default", "Managed  ·  main")
        wait(lambda: len(ime_events("default")) == 3)
        tmux("send-keys", "-t", "default", "x")
        shown("default", "cannot be stopped")
        assert len(ime_events("default")) == 3
        tmux("send-keys", "-t", "default", "Escape")
        wait(lambda: "Manage sessions" not in capture("default"))
        wait(lambda: len(ime_events("default")) == 4)
        tmux("send-keys", "-t", "default", "C-d")
        shown("default", "Commands")
        tmux("send-keys", "-t", "default", "e", "n")
        created = wait(lambda: next((name for name in remote_sessions() if name != "main"), None))
        wait(lambda: len(ime_events("default")) == 6)
        assert ime_events("default")[-1] == ime_events("default")[-2].replace("ascii", "restore", 1)
        tmux("kill-session", "-t", "default")

        tmux("new-session", "-d", "-x", "130", "-y", "36", "-s", "host", str(binary),
             "--config", str(cfg), "attach", "--create", "files-smoke")
        shown("host", "Ctrl-D")
        shell(r"""[ -z "$SSH_TTY" ] && printf 'LOCAL_TTY_OK\n'""")
        wait(lambda: re.search(r"^LOCAL_TTY_OK$", capture("host"), re.MULTILINE))
        shell("command -v erhu-get")
        shown("host", "/erhu-get")
        tmux("send-keys", "-t", "host", "-l", "erhu-get site/ind")
        tmux("send-keys", "-t", "host", "Tab")
        shown("host", "erhu-get site/index.html")
        tmux("send-keys", "-t", "host", "C-u")
        outside = run(env["SHELL"], "-c", "command -v erhu-get", check=False)
        assert "/erhu-get" not in outside.stdout, outside.stdout
        def connect(name, destination, *flags):
            tmux("new-session", "-d", "-x", "130", "-y", "36", "-s", name, "env",
                 f"PATH={openers}:{env['PATH']}",
                 f"ERHU_TEST_PREVIEW_URL={root / (name + '.url')}", str(binary),
                 "connect", "127.0.0.1", "files-smoke", "--name", name, "--port", port,
                 "--ca", str(root / "cert.pem"), "--token-file", str(root / "token"),
                 "--receive-dir", str(root / destination), "--open-preview", *flags)
            shown(name, "Ctrl-D")

        connect("desktop", "receive", "--upload", str(upload))
        connect("phone", "other")
        shell("erhu-get site")
        shown("host", "use --to to choose a client")
        assert not (root / "receive" / "site").exists()
        shell("erhu-get --to desktop site")
        copied = root / "receive" / "site"
        wait(copied.is_dir)
        assert (copied / "assets" / "data.bin").read_bytes() == payload
        assert (copied / "escape").is_symlink()
        assert not (root / "other" / "site").exists()
        shell("erhu-get --to desktop site")
        shown("host", "already exists")
        assert (copied / "assets" / "data.bin").read_bytes() == payload
        shell("erhu-put --to desktop incoming")
        uploaded = root / "incoming" / "source"
        wait(uploaded.is_dir)
        assert (uploaded / ".dotfile").read_bytes() == payload
        shell("erhu-wv --to desktop site/index.html &")
        link = root / "desktop.url"
        url = wait(lambda: link.read_text().strip() if link.exists() else None)
        assert not (root / "phone.url").exists()
        origin = f"{urlsplit(url).scheme}://{urlsplit(url).netloc}"
        browser = build_opener(HTTPCookieProcessor(http.cookiejar.CookieJar()))
        with browser.open(url, timeout=8) as response:
            assert response.headers.get_content_type() == "text/html"
            assert response.read().endswith(b"OK")
        with browser.open(origin + "/assets/site.css", timeout=8) as response:
            assert response.read() == b"body { color: blue }"
        with browser.open(Request(origin + "/assets/data.bin", method="HEAD"), timeout=8) as response:
            assert int(response.headers["Content-Length"]) == len(payload)
        for path in ("/escape", "/%2e%2e/token"):
            try:
                browser.open(origin + path, timeout=8)
            except HTTPError as error:
                assert error.code == 404
            else:
                raise AssertionError(f"preview escaped its directory through {path}")
        try:
            build_opener().open(origin + "/index.html", timeout=8)
        except HTTPError as error:
            assert error.code == 403
        else:
            raise AssertionError("preview accepted a request without the preview grant")
        shell("kill %1")

        endpoint = urlsplit(origin)

        def preview_stopped():
            try:
                with socket.create_connection((endpoint.hostname, endpoint.port), timeout=1):
                    return False
            except ConnectionRefusedError:
                return True

        wait(preview_stopped)
        tmux("new-session", "-d", "-x", "130", "-y", "36", "-s", "second",
             str(binary), "--config", str(cfg), "attach", "--create", "files-other")
        shown("second", "files-other")
        # The SPC picker takes a snapshot of Zellij's published session metadata.
        wait(lambda: any('name "files-other"' in entry.read_text()
                         for entry in (root / "cache").rglob("session-metadata.kdl")))
        tmux("send-keys", "-t", "desktop", "C-d")
        shown("desktop", "Commands")
        tmux("send-keys", "-t", "desktop", "e", "s")
        selected = wait(lambda: re.search(r"\b([1-9])\s+files-other\b", capture("desktop")))
        tmux("send-keys", "-t", "desktop", selected[1])
        wait(lambda: "files-other" in capture("desktop").splitlines()[-1])
        shell("erhu-get --to desktop site")
        shown("host", "no client desktop attached to files-smoke")
        (root / "after-switch.txt").write_text("routed to switched session")
        shell("erhu-get --to desktop after-switch.txt", "second")
        downloaded = root / "receive" / "after-switch.txt"
        wait(downloaded.is_file)
        assert downloaded.read_text() == "routed to switched session"

        tmux("resize-window", "-t", "desktop", "-x", "34", "-y", "26")
        shell(r"""while [ "$(stty size | cut -d ' ' -f 2)" != 34 ]; do sleep .05; done; printf 'GEOMETRY=%s\n' "$(stty size)" """, "desktop")
        wait(lambda: re.search(r"^GEOMETRY=\d+ 34$", capture("desktop"), re.MULTILINE))
        shell("export ERHU_PROBE=ok; echo ERHU_PROBE_READY", "desktop")
        wait(lambda: re.search(r"^ERHU_PROBE_READY$", capture("second"), re.MULTILINE))
        tmux("kill-session", "-t", "second")
        tmux("new-session", "-d", "-x", "153", "-y", "44", "-s", "takeover", str(binary),
             "connect", "127.0.0.1", "files-other", "--takeover", *remote_args,
             "--token-file", str(root / "token"))
        wait(lambda: "desktop" not in tmux("list-sessions", "-F", "#{session_name}").splitlines())
        shown("takeover", "files-other")
        shell(r"""while [ "$(stty size | cut -d ' ' -f 2)" != 153 ]; do sleep .05; done; printf 'TAKEOVER=%s:%s\n' "$ERHU_PROBE" "$(stty size)" """, "takeover")
        wait(lambda: re.search(r"^TAKEOVER=ok:\d+ 153$", capture("takeover"), re.MULTILINE))
        assert "erhu takeover:" not in capture("takeover")
        shown("phone", "files-smoke")
        print("Input method, session recovery, file routing and takeover from 34 to 153 columns passed")
    except Exception:
        for client in ("default", "observer", "host", "desktop", "phone", "second", "takeover"):
            print(f"{client}:\n{capture(client)}", file=sys.stderr)
        if server is not None:
            server.terminate()
            _, errors = server.communicate(timeout=10)
            print(errors, file=sys.stderr)
        raise
    finally:
        if server is not None:
            server.terminate()
            server.wait(timeout=10)
        # kill-session requests termination asynchronously. Wait for each live
        # session server to finish writing its snapshot before removing root.
        session_fds = []
        for path in (root / "socket").rglob("*"):
            if path.is_socket():
                try:
                    session_fds.append(os.pidfd_open(peer_pid(path)))
                except OSError:
                    pass
        if main_socket is not None:
            try:
                os.kill(peer_pid(main_socket), signal.SIGTERM)
            except OSError:
                pass
        if created is not None:
            run(binary, "kill-session", created, check=False)
        run(binary, "kill-session", "files-smoke", check=False)
        run(binary, "kill-session", "files-other", check=False)
        tmux("kill-server", check=False)
        try:
            for fd in session_fds:
                assert select.select([fd], [], [], 10)[0], "session server did not exit"
        finally:
            for fd in session_fds:
                os.close(fd)


if __name__ == "__main__":
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/erhu").resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="erhu-files-") as directory:
        smoke(binary, Path(directory))
