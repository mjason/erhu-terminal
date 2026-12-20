#!/usr/bin/env python3
"""Exercise stopping and deleting sessions in Erhu's TUI with isolated tmux clients."""

import json
import os
import shlex
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def smoke(binary, root):
    env = {key: value for key, value in os.environ.items()
           if key != "TMUX" and not key.startswith("ZELLIJ")}
    env.update(ZELLIJ_SOCKET_DIR=str(root / "socket"), XDG_CACHE_HOME=str(root / "cache"),
               XDG_DATA_HOME=str(root / "data"), XDG_CONFIG_HOME=str(root / "config"),
               SHELL="/bin/sh", TERM="xterm-256color")

    def run(*args, check=True):
        return subprocess.run(args, cwd=root, env=env, text=True, capture_output=True,
                              check=check, timeout=25).stdout

    def tmux(*args, check=True):
        return run("tmux", "-S", str(root / "tmux"), *args, check=check)

    def sessions():
        return set(run(binary, "ls", "--short", check=False).splitlines())

    def capture(client):
        return tmux("capture-pane", "-pt", client, check=False)

    def wait(condition, message):
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            if condition():
                return
            time.sleep(0.1)
        raise AssertionError(f"{message}. Sessions: {sorted(sessions())}")

    def shown(client, text):
        wait(lambda: text in capture(client), f"{client} did not show {text!r}")

    def start(client, *args):
        tmux("new-session", "-d", "-x", "126", "-y", "36", "-s", client, str(binary), *args)

    def keys(client, *args):
        tmux("send-keys", "-t", client, *args)

    def closed(client):
        return client not in tmux("list-sessions", "-F", "#{session_name}", check=False).splitlines()

    try:
        config = root / "saved.kdl"
        config.write_text("session_serialization true\nserialization_interval 1\n")
        start("saved", "--config", str(config), "attach", "--create", "c-snapshot")
        shown("saved", "c-snapshot")
        run(binary, "--session", "c-snapshot", "action", "save-session")
        run(binary, "kill-session", "c-snapshot")
        wait(lambda: "EXITED" in run(binary, "ls", "--no-formatting", check=False),
             "Session snapshot did not become restorable")

        start("work", "attach", "--create", "a-current")
        shown("work", "a-current")
        start("observer", "attach", "a-current")
        shown("observer", "a-current")
        start("other", "attach", "--create", "b-other")
        shown("other", "b-other")

        keys("work", "-l", f"{shlex.quote(str(binary))} sessions")
        keys("work", "Enter")
        shown("work", "Manage sessions")
        keys("work", "Escape")
        wait(lambda: "Manage sessions" not in capture("work"), "CLI manager did not close")

        keys("work", "C-d")
        shown("work", "Commands")
        panes = json.loads(run(binary, "-s", "a-current", "action", "list-panes", "--json"))
        assert panes and not any(pane["is_plugin"] for pane in panes), panes
        keys("work", "e", "m")
        shown("work", "Current")
        keys("work", "Up", "Up", "x")
        shown("work", "Stop a-current")
        keys("work", "n")
        shown("work", "Manage sessions")
        assert "a-current" in sessions()
        keys("work", "x")
        shown("work", "Stop a-current")
        keys("work", "y")
        wait(lambda: closed("work") and closed("observer"), "Stopping did not exit both clients")
        wait(lambda: sessions() == {"b-other", "c-snapshot"}, "Wrong sessions after stopping current")

        start("manager", "sessions")
        shown("manager", "b-other")
        keys("manager", "Up", "Delete")
        shown("manager", "Stop b-other")
        keys("manager", "y")
        wait(lambda: "b-other" not in capture("manager") and closed("other"),
             "Stopped peer did not disappear")
        keys("manager", "x")
        shown("manager", "delete the saved session c-snapshot")
        keys("manager", "y")
        wait(lambda: "c-snapshot" not in sessions(), "Snapshot still exists")
        keys("manager", "Escape")
        wait(lambda: closed("manager") and not sessions(), "Temporary manager session still exists")

        start("tabs", "attach", "--create", "tab-test")
        shown("tabs", "tab-test")
        for index in range(1, 6):
            name = f"{index}-整理远程终端状态栏和布局"
            args = ("rename-tab", name) if index == 1 else ("new-tab", "--name", name)
            run(binary, "--session", "tab-test", "action", *args)
        labels = [f"{index}-整" for index in range(1, 6)]
        def tab_bar():
            return capture("tabs").splitlines()[-1]
        wait(lambda: all(label in tab_bar() for label in labels) and "…" in tab_bar(),
             "Long titles hid the tab strip")
        # The first column of the first tab must be clickable after fitting.
        keys("tabs", "-l", "\x1b[<0;1;36M\x1b[<0;1;36m")
        def first_tab_active():
            tabs = json.loads(run(binary, "--session", "tab-test", "action", "list-tabs", "--json"))
            return next(tab["position"] for tab in tabs if tab["active"]) == 0
        wait(first_tab_active, "Click on the fitted first tab missed")
        tmux("resize-window", "-t", "tabs", "-x", "240", "-y", "36")
        wait(lambda: all(f"{index}-整理远程终端状态栏和布局" in tab_bar()
                         for index in range(1, 6)), "Wide terminal did not restore full labels")
    finally:
        for name in sessions():
            run(binary, "kill-session", name, check=False)
        tmux("kill-server", check=False)

    print("Session manager stops the current session and peers, cancels safely, and deletes snapshots")


if __name__ == "__main__":
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/erhu").resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="erhu-sessions-") as directory:
        smoke(binary, Path(directory))
