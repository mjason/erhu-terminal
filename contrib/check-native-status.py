#!/usr/bin/env python3
"""Linux mixed-client QUIC smoke test. Requires aioquic, pyte and openssl."""
import asyncio
import contextlib
import fcntl
import json
import os
import re
from pathlib import Path
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time

from aioquic.asyncio import connect
from aioquic.quic.configuration import QuicConfiguration
import pyte


class TestScreen(pyte.Screen):
    def report_device_status(self, mode, **kwargs):
        if not kwargs.get("private"):
            super().report_device_status(mode)


def frame(writer, kind, payload):
    writer.write(struct.pack(">BI", kind, len(payload)) + payload)


async def receive(reader):
    kind, length = struct.unpack(">BI", await reader.readexactly(5))
    assert length <= 16384
    return kind, await reader.readexactly(length)


@contextlib.asynccontextmanager
async def attach(root, port, token, mask, cols, rows, session="main", accepted=None):
    cfg = QuicConfiguration(is_client=True, alpn_protocols=["erhu/2"])
    cfg.load_verify_locations(str(root / "cert.pem"))
    incoming = asyncio.Queue()
    async with connect("127.0.0.1", port, configuration=cfg,
                       stream_handler=lambda r, w: incoming.put_nowait((r, w))) as client:
        terminal, writer = await client.create_stream()
        body = token + struct.pack(">HH", cols, rows) + session.encode()
        if mask is None:
            frame(writer, 1, body)
        else:
            frame(writer, 27, struct.pack(">I", mask) + body)
        kind, reply = await receive(terminal)
        if mask is None:
            assert kind == 2, (kind, reply)
        else:
            assert kind == 28 and int.from_bytes(reply[:4], "big") == (mask & 3 if accepted is None else accepted), (kind, reply)
        screen = TestScreen(cols, rows)
        vt = pyte.ByteStream(screen)

        async def draw():
            while True:
                kind, payload = await receive(terminal)
                if kind == 4:
                    vt.feed(payload)

        task = asyncio.create_task(draw())
        try:
            yield screen, writer, incoming
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)


async def until(predicate):
    async with asyncio.timeout(8):
        while not predicate():
            await asyncio.sleep(0.05)


async def check_monitor(root, port, token):
    metrics = root / f"erhu-{os.getuid()}" / "metrics" / "snapshot"
    sample = dict(cpu=45, cores=[[0, 60], [1, None]], memory=dict(used=10, total=20),
                  unified_memory=False, gpus=[
                      dict(name="GB10", utilization=89, memory=None, unified_memory=True),
                      dict(name="GPU 1", utilization=32, memory=dict(used=3, total=8), unified_memory=False)])
    def write(timestamp, cpu):
        tmp = metrics.with_suffix(".pending")
        tmp.write_text(f"{timestamp}\nCPU {cpu}%\n" + json.dumps(sample))
        tmp.replace(metrics)

    async with attach(root, port, token, 0x11, 110, 30, accepted=0x11) as (_, _, streams):
        reader, control = await streams.get()
        assert (await receive(reader))[0] == 29
        async def next_sample(subscription):
            while True:
                kind, data = await receive(reader)
                if kind == 29:
                    continue
                assert kind == 36 and data[:4] == struct.pack(">I", subscription)
                return data[4:]
        write(int(time.time()), 45)
        frame(control, 35, struct.pack(">I", 5))
        detail = json.loads(await next_sample(5))
        assert detail["cores"] == sample["cores"] and detail["gpus"] == sample["gpus"]
        write(0, 5)
        while await next_sample(5):
            pass
        frame(control, 35, bytes(4))
        await asyncio.sleep(0.3)
        write(int(time.time()), 66)
        while True:
            kind, data = await receive(reader)
            assert kind == 29, "unexpected detail after unsubscribe"
            if json.loads(data).get("metrics") == "CPU 66%":
                break
        frame(control, 35, struct.pack(">I", 6))
        assert json.loads(await next_sample(6))["memory"] == sample["memory"]
        print("Monitor subscription, multiple GPUs, stale samples, unsubscribe and resubscribe passed.")


async def check_external(root, port, token):
    async with attach(root, port, token, 0x21, 100, 24, accepted=0x21) as (screen, keys, streams):
        reader, control = await streams.get()
        kind, body = await receive(reader)
        view = json.loads(body)
        assert kind == 29 and view["barRow"] is None and view["tabs"], view
        # Prove that the last VT row remains addressable and is not cleared.
        frame(keys, 3, b"printf '\\033[24;1HLAST_ROW'; sleep .4\r")
        await until(lambda: screen.display[23].startswith("LAST_ROW"))
        async def check_size(rows, cols):
            # Window changes are delivered asynchronously via SIGWINCH.
            for _ in range(16):
                frame(keys, 3, b"stty size\r")
                await asyncio.sleep(.25)
                if any(line.strip() == f"{rows} {cols}" for line in screen.display):
                    return
            raise AssertionError((rows, cols, screen.display))

        screen.resize(lines=22, columns=100)
        frame(keys, 5, struct.pack(">HH", 100, 22))
        await check_size(22, 100)
        async with attach(root, port, token, None, 90, 20) as (legacy, _, _):
            await until(lambda: "SPC" in legacy.display[19])
            await check_size(19, 90)
        screen.resize(lines=24, columns=100)
        frame(keys, 5, struct.pack(">HH", 100, 24))
        await check_size(24, 100)
        print("External status, last VT row, resize and mixed client geometry passed.")


async def check_spc(root, port, token):
    async with attach(root, port, token, 0xb, 120, 36, accepted=0xb) as (screen, keys, streams):
        reader, control = await streams.get()
        view = {}

        async def event():
            nonlocal view
            kind, body = await receive(reader)
            data = json.loads(body)
            if kind == 29 and data["part"] == 0:
                view = data
            return kind, data

        async def wait_for(predicate):
            async with asyncio.timeout(8):
                while not predicate(view):
                    await event()

        async def action(path, expected="ok", epoch=None, pane=None):
            payload = struct.pack(">IQQI", 60, epoch or int(view["epoch"]), int(view["activeTabId"]),
                                  view["spcPane"] if pane is None else pane)
            frame(control, 34, payload + path.encode())
            while True:
                kind, result = await event()
                if kind == 31:
                    assert result == {"requestId": 60, "status": expected}, result
                    return

        await wait_for(lambda v: "wmh" in v.get("spc", []))
        await action("c", "stale_session", epoch=999)
        await action("wx", "failed", pane=0xffffffff)
        first = view["activeTabId"]
        await action("n")
        await wait_for(lambda v: len(v["tabs"]) == 2 and v["activeTabId"] != first and "spcPane" in v)
        await action("t")
        await until(lambda: "Switch tab" in "".join(screen.display))
        await wait_for(lambda v: "spcPane" not in v)
        frame(keys, 3, b"\x1b")
        await wait_for(lambda v: "spcPane" in v)
        await action("c")
        await wait_for(lambda v: len(v["tabs"]) == 1 and "spcPane" in v)
        old_pane = view["spcPane"]
        await action("v")
        await wait_for(lambda v: v.get("spcPane", old_pane) != old_pane)
        right = view["spcPane"]
        await action("wmh")
        await wait_for(lambda v: v.get("spcPane") == old_pane)
        await action("wml")
        await wait_for(lambda v: v.get("spcPane") == right)
        await action("wx")
        await wait_for(lambda v: v.get("spcPane") == old_pane)
        await action("/")
        await wait_for(lambda v: "spcPane" not in v)
        frame(keys, 3, b"\x04")
        await wait_for(lambda v: "spcPane" in v)
        for cmd, title in [("p", "Switch pane"), ("es", "Switch session"), ("em", "Manage sessions"), (None, "Commands")]:
            if cmd:
                await action(cmd)
            else:
                frame(keys, 3, b"\x04")
            await until(lambda: title in "".join(screen.display))
            await wait_for(lambda v: "spcPane" not in v)
            frame(keys, 3, b"\x1b")
            await wait_for(lambda v: "spcPane" in v)
        print("Native SPC, stale target rejection, panel routing and tab commands passed.")


async def check(binary, env, root, port, token):
    async with attach(root, port, token, None, 100, 24) as (legacy, _, _):
        await until(lambda: "SPC" in legacy.display[-1])
        async with attach(root, port, token, 0x80000003, 120, 32) as (native, keys, streams):
            reader, control = await streams.get()
            async def next_view(predicate):
                while True:
                    kind, data = await receive(reader)
                    assert kind == 29, (kind, data)
                    view = json.loads(data)
                    if predicate(view):
                        return view
            first = await next_view(lambda v: v["barRow"] == 23)
            assert "spc" not in first and "spcPane" not in first
            assert first["session"] == "main" and len(first["tabs"]) == 1
            metrics_file = root / f"erhu-{os.getuid()}" / "metrics" / "snapshot"
            for summary in ("CPU 17% · RAM 4/16G · GPU 9%", "CPU 21% · RAM 5/16G · GPU 13%"):
                pending_sample = metrics_file.with_suffix(".next")
                pending_sample.write_text(f"{int(time.time())}\n{summary}\n")
                pending_sample.replace(metrics_file)
                async with asyncio.timeout(5):
                    updated = await next_view(lambda value: value.get("metrics") == summary)
                assert updated["activeTabId"] == first["activeTabId"]
            print("Live native host metrics passed.")
            frame(keys, 3, b"echo ERHU_NATIVE_LIVE; stty size\r")
            await until(lambda: any(re.fullmatch(r"\s*\d+ 100\s*", line) for line in native.display)
                        and not native.display[23].strip())
            assert "SPC" in legacy.display[23]
            subprocess.run([binary, "-s", "main", "action", "new-tab", "--no-focus", "--name", "logs"],
                           env=env, check=True, timeout=10, capture_output=True)
            view = await next_view(lambda v: len(v["tabs"]) == 2)
            target = next(t for t in view["tabs"] if t["id"] != view["activeTabId"])
            epoch = int(view["epoch"])
            # Produce bounded PTY traffic while the control stream switches tabs.
            frame(keys, 3, b"i=0; while [ $i -lt 30 ]; do echo STATUS_OUTPUT_$i; i=$((i+1)); sleep .05; done\r")
            await until(lambda: any(line.strip() == "STATUS_OUTPUT_0" for line in native.display))
            frame(control, 30, struct.pack(">IQQ", 42, epoch, int(target["id"])))
            selected = acknowledged = False
            while not (selected and acknowledged):
                kind, body = await receive(reader)
                message = json.loads(body)
                if kind == 31:
                    assert message == {"requestId": 42, "status": "ok"}
                    acknowledged = True
                elif kind == 29:
                    selected = message["activeTabId"] == target["id"]
            frame(keys, 3, b"cd /tmp && pwd\r")
            async with asyncio.timeout(8):
                changed = await next_view(lambda view: any(
                    tab["id"] == target["id"] and tab.get("cwd") == "/tmp"
                    for tab in view["tabs"]))
            assert all(tab.get("cwd") for tab in changed["tabs"]), changed
            assert next(tab for tab in changed["tabs"] if tab["id"] == target["id"])["title"] == target["title"]
            print("Native initial directory and cd passed.")
            frame(keys, 3, b"/bin/sleep 4\r")
            async with asyncio.timeout(8):
                running = await next_view(lambda view: any(
                    tab["id"] == target["id"] and tab.get("processName") == "sleep"
                    for tab in view["tabs"]
                ))
                assert next(tab for tab in running["tabs"] if tab["id"] == target["id"])["title"] == target["title"]
                await next_view(lambda view: any(
                    tab["id"] == target["id"] and tab.get("processName") != "sleep"
                    for tab in view["tabs"]
                ))
            print("Foreground process appeared and cleared with the tab title preserved.")

            def target_activity(snapshot):
                return next((tab.get("activity") for tab in snapshot["tabs"]
                             if tab["id"] == target["id"]), None)

            for state, suffix in (
                ("working", ":progress=45"),
                ("blocked", ":kind=question"),
                ("done", ""),
                ("error", ""),
            ):
                command = f"printf '\\033]7501;state={state}:app=codex{suffix}\\007'\r"
                frame(keys, 3, command.encode())
                updated = await next_view(lambda value: (target_activity(value) or {}).get("state") == state)
                activity = target_activity(updated)
                assert activity["app"] == "codex", activity
                if state == "working":
                    assert activity["progress"] == 45, activity
                assert all("activity" not in tab for tab in updated["tabs"] if tab["id"] != target["id"])
            frame(keys, 3, b"printf '\\033]7501;state=clear\\007'\r")
            await next_view(lambda value: target_activity(value) is None)
            print("Per-tab program activity, progress and state clearing passed.")
            for request_id, generation, tab_id, expected in (
                (43, epoch - 1, 0, "stale_session"),
                (44, epoch, 2**64 - 1, "tab_not_found"),
            ):
                frame(control, 30, struct.pack(">IQQ", request_id, generation, tab_id))
                while True:
                    kind, body = await receive(reader)
                    if kind == 31:
                        assert json.loads(body) == {"requestId": request_id, "status": expected}
                        break
            assert "SPC" in legacy.display[23]
            # Follow the same SPC session picker as a real client.
            subprocess.run([binary, "attach", "--create-background", "status-other"],
                           env=env, check=True, timeout=10, capture_output=True)
            await until(lambda: any('name "status-other"' in path.read_text()
                                    for path in (root / "cache").rglob("session-metadata.kdl")))
            frame(keys, 3, b"\x04")
            await until(lambda: any("Commands" in line for line in native.display))
            # Force a fresh snapshot while the menu is open.
            summary = "CPU 22% · RAM 5/16G · GPU 13%"
            pending_sample.write_text(f"{int(time.time())}\n{summary}\n")
            pending_sample.replace(metrics_file)
            async with asyncio.timeout(5):
                popup_view = await next_view(lambda v: v.get("metrics") == summary)
            assert popup_view["barRow"] == 31, popup_view
            assert not native.display[31].strip(), native.display[31]
            assert "SPC" in legacy.display[23]
            frame(keys, 3, b"e")
            frame(keys, 3, b"s")
            def choice():
                return re.search(r"\b([1-9])\s+status-other\b", "\n".join(native.display))
            await until(choice)
            frame(keys, 3, choice()[1].encode())
            switched = await next_view(lambda v: v["session"] == "status-other" and v["barRow"] is not None)
            assert int(switched["epoch"]) > epoch
            frame(control, 30, struct.pack(">IQQ", 45, epoch, int(switched["activeTabId"])))
            while True:
                kind, body = await receive(reader)
                if kind == 31:
                    assert json.loads(body) == {"requestId": 45, "status": "stale_session"}
                    break
            assert "main" in legacy.display[23]
            control.write_eof()
            await until(lambda: reader.at_eof())
            assert "SPC" in legacy.display[23]
            print("SPC popup, session switch and cross-session stale selection passed.")
            print("Mixed 100×24 / 120×32, reserved row, tab selection and stale requests passed.")


    layout = root / "bare.kdl"
    layout.write_text("layout { pane; }")
    subprocess.run([binary, "--layout", str(layout), "attach", "--create-background", "bare"],
                   env=env, check=True, timeout=10, capture_output=True)
    async with attach(root, port, token, 3, 100, 24, session="bare", accepted=3) as (screen, keys, streams):
        frame(keys, 3, b"echo ERHU_BARE_OK\r")
        await until(lambda: any(line.strip() == "ERHU_BARE_OK" for line in screen.display))
        # The reserved row belongs to the screen, even for a plain terminal layout.
        async with asyncio.timeout(5):
            reader, _ = await streams.get()
            kind, data = await receive(reader)
            assert kind == 29 and json.loads(data)["barRow"] == 23, (kind, data)
        assert not screen.display[23].strip()
        print("Plugin-free custom layout negotiated native status and IME.")


async def check_resume(root, port, token, ca="cert.pem"):
    cfg = QuicConfiguration(is_client=True, alpn_protocols=["erhu/2"])
    cfg.load_verify_locations(str(root / ca))

    @contextlib.asynccontextmanager
    async def attempt(ticket=None, session=b"main", credential=token):
        async with connect("127.0.0.1", port, configuration=cfg) as client:
            reader, writer = await client.create_stream()
            body = credential + struct.pack(">HH", 85, 22) + session
            frame(writer, 27 if ticket is None else 33, struct.pack(">I", 4) + (ticket or b"") + body)
            kind, reply = await receive(reader)
            if kind == 8:
                yield reply, None, None
            else:
                assert kind == 28 and reply[:4] == struct.pack(">I", 4) and len(reply) > 20
                yield reply[4:20], reader, writer

    async with attempt() as (first, stale, writer):
        assert writer is not None
        async with attempt() as (second, _, other):
            assert other is not None and second != first  # Explicit joins remain allowed.
            async with attempt(first) as (result, _, _):
                assert result == b"session_busy", result
            # The old path for the recovering window is retired. The second
            # client must remain attached and able to resize its terminal.
            # aioquic reports a retired connection as EOF or ConnectionError.
            with contextlib.suppress(ConnectionError):
                await asyncio.wait_for(stale.read(), 4)
            frame(other, 5, struct.pack(">HH", 110, 30))
    async with attempt(first, credential=bytes(32)) as (result, _, _):
        assert result == b"attach rejected", result
    async with attempt(first, session=b"bare") as (result, _, _):
        assert result == b"resume_expired", result
    async with attempt(session=b"bare"):
        async with attempt(first) as (result, _, _):
            assert result == first, result
    # Both windows were disconnected. Keep the winner connected until the
    # other has received a decision, regardless of handshake order.
    async with contextlib.AsyncExitStack() as stack:
        a, b = await asyncio.gather(*(stack.enter_async_context(attempt(t)) for t in (first, second)))
        assert sorted(w is not None for _, _, w in (a, b)) == [False, True]
        assert b"session_busy" in (a[0], b[0])
        winner, reader, writer = a if a[2] is not None else b
        loser = second if winner == first else first
        frame(writer, 13, struct.pack(">IHH", 1, 85, 22))
        while True:
            kind, reply = await receive(reader)
            if kind == 14:
                assert reply[:5] == struct.pack(">IB", 1, 0), reply
                break
    async with attempt(loser) as (result, _, _):
        assert result == b"resume_expired", result
    async with attempt(winner) as (result, _, _):
        assert result == winner, result
    async with attempt() as (retired, reader, writer):
        frame(writer, 6, b"")
        writer.write_eof()
        while (await receive(reader))[0] != 7:
            pass
    async with attempt(retired) as (result, _, _):
        assert result == b"resume_expired", result
    print("Idle resume, explicit join, concurrent admission, takeover and detach passed.")


async def check_tab_actions(binary, env, root, port, token):
    """Verify the shared order and per-client selection on the actual status stream."""
    subprocess.run([binary, "attach", "--create-background", "reorder"], env=env, check=True, timeout=10, capture_output=True)
    async with attach(root, port, token, 0x61, 105, 30, "reorder", 0x61) as (_, _, streams):
        reader, writer = await streams.get()
        async with attach(root, port, token, 0x61, 105, 30, "reorder", 0x61) as (_, _, other):
            second, peer = await other.get()

            async def wait(reader, condition, reply=None):
                view = None
                tabs = []
                async with asyncio.timeout(12):
                    while reply or not view:
                        kind, payload = await receive(reader)
                        obj = json.loads(payload)
                        if kind == 31:
                            assert obj == dict(requestId=reply[0], status=reply[1]), obj
                            reply = None
                        elif kind == 29:
                            if obj["part"] == 0:
                                tabs = []
                            tabs.extend(obj["tabs"])
                            if obj["part"] + 1 == obj["parts"]:
                                obj["tabs"] = tabs
                                if condition(obj):
                                    view = obj
                    return view

            initial = await wait(reader, lambda v: v["tabs"])
            assert initial.get("canMoveTab")
            for name in ("B", "C"):
                subprocess.run([binary, "-s", "reorder", "action", "new-tab", "--no-focus", "--name", name],
                               env=env, timeout=10, check=True, capture_output=True)
            order = lambda v: [int(t["id"]) for t in v["tabs"]]
            current = await wait(reader, lambda v: len(v["tabs"]) == 3)
            other_view = await wait(second, lambda v: len(v["tabs"]) == 3)
            epoch = int(current["epoch"])
            a, b, c = order(current)
            frame(writer, 30, struct.pack(">IQQ", 1, epoch, b))
            selected = lambda v: v["activeTabId"] == str(b)
            await wait(reader, selected, (1, "ok"))
            frame(writer, 37, struct.pack(">IQQQB", 2, epoch, c, a, 0))
            await wait(reader, lambda v: order(v) == [c, a, b] and selected(v), (2, "ok"))
            await wait(second, lambda v: order(v) == [c, a, b] and v["activeTabId"] == other_view["activeTabId"])
            frame(writer, 38, struct.pack(">IQQ", 3, epoch, c) + "文档".encode())
            await wait(reader, lambda v: v["tabs"][0]["title"] == "文档", (3, "ok"))
            frame(peer, 39, struct.pack(">IQQ", 4, int(other_view["epoch"]), c))
            await wait(second, lambda v: order(v) == [a, b], (4, "ok"))
            await wait(reader, lambda v: order(v) == [a, b])
            for request, e, anchor, status in ((5, epoch, c, "tab_not_found"), (6, epoch+1, b, "stale_session")):
                frame(writer, 37, struct.pack(">IQQQB", request, e, a, anchor, 1))
                while True:
                    kind, payload = await receive(reader)
                    if kind == 31:
                        assert json.loads(payload) == dict(requestId=request, status=status), payload
                        break
            frame(writer, 37, struct.pack(">IQQQB", 7, epoch, a, b, 1))
            await wait(reader, lambda v: order(v) == [b, a] and selected(v), (7, "ok"))
            print("Two clients, per-client selection, shared reorder, rename, close, stale drops passed.")


async def main(binary, root):
    env = {k: v for k, v in os.environ.items() if not k.startswith("ZELLIJ") and k != "TMUX"}
    env.update(TMPDIR=str(root), ZELLIJ_SOCKET_DIR=str(root / "socket"), XDG_CACHE_HOME=str(root / "cache"),
               XDG_DATA_HOME=str(root / "data"), XDG_CONFIG_HOME=str(root / "config"),
               TERM="xterm-256color", SHELL="/bin/sh")
    # Keep the service sampler from replacing deterministic samples during this test.
    metrics_dir = root / f"erhu-{os.getuid()}" / "metrics"
    metrics_dir.mkdir(mode=0o700, parents=True)
    metrics_lock = (metrics_dir / "sampler.lock").open("wb")
    fcntl.flock(metrics_lock, fcntl.LOCK_EX)
    token = os.urandom(32)
    (root / "token").write_text(token.hex())
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                    "-subj", "/CN=localhost", "-addext", "subjectAltName=IP:127.0.0.1",
                    "-keyout", "key.pem", "-out", "cert.pem"], cwd=root, check=True, capture_output=True)
    server = await asyncio.create_subprocess_exec(binary, "service", "--listen", "127.0.0.1:0",
                 "--cert", "cert.pem", "--key", "key.pem", "--token-file", "token", cwd=root,
                 env=env, stderr=asyncio.subprocess.PIPE)
    try:
        async with asyncio.timeout(100):
            line = await server.stderr.readline()
            assert b"erhu service listening" in line, line
            port = int(line.split(b":")[-1])
            await check_tab_actions(binary, env, root, port, token)
            await check_external(root, port, token)
            await check_monitor(root, port, token)
            await check_spc(root, port, token)
            await check(binary, env, root, port, token)
            await check_resume(root, port, token)
    finally:
        server.terminate()
        await server.wait()
        metrics_lock.close()
        # The Zellij server daemonizes. Restrict cleanup to our private socket directory.
        for path in (root / "socket").rglob("*"):
            if path.is_socket() and len(path.name) == 12:
                with socket.socket(socket.AF_UNIX) as peer:
                    peer.connect(str(path))
                    pid, _, _ = struct.unpack("3i", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                    # A detached Zellij daemon can survive SIGTERM. Limit forced
                    # cleanup to the exact test server behind this private socket.
                    argv = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
                    if argv[1:3] == [b"--server", os.fsencode(path)]:
                        os.kill(pid, signal.SIGKILL)
        await asyncio.sleep(.2)


if __name__ == "__main__":
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/erhu").resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="erhu-status-") as tmp:
        asyncio.run(main(binary, Path(tmp)))
