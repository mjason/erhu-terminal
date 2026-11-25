#!/usr/bin/env python3
"""Print the bytes received from a terminal during a short key test."""

import argparse
import os
import select
import termios
import time
import tty


def inspect_keys(seconds, kitty):
    with open("/dev/tty", "r+b", buffering=0) as terminal:
        fd = terminal.fileno()
        original = termios.tcgetattr(fd)
        print(
            "Tap right Ctrl once, tap it twice, then press x as a control. "
            f"Listening for {seconds:g}s.",
            flush=True,
        )
        kitty_enabled = False
        try:
            tty.setcbreak(fd)
            if kitty:
                # Request disambiguation, key event types, and modifier-only keys.
                terminal.write(b"\x1b[>11u")
                kitty_enabled = True
            start = time.monotonic()
            received = False
            while (remaining := start + seconds - time.monotonic()) > 0:
                if not select.select([fd], [], [], remaining)[0]:
                    break
                data = os.read(fd, 4096)
                if not data:
                    break
                received = True
                elapsed_ms = (time.monotonic() - start) * 1000
                hex_bytes = " ".join(f"{byte:02x}" for byte in data)
                print(f"{elapsed_ms:8.1f} ms   {hex_bytes:<28} {data!r}", flush=True)
            if not received:
                print("No input bytes received.")
        finally:
            try:
                if kitty_enabled:
                    terminal.write(b"\x1b[<1u")
            finally:
                termios.tcsetattr(fd, termios.TCSADRAIN, original)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seconds", type=float, default=8, help="seconds to listen (default: 8)")
    parser.add_argument("--kitty", action="store_true", help="request Kitty modifier and key events")
    args = parser.parse_args()
    if not 0 < args.seconds <= 60:
        parser.error("--seconds must be greater than 0 and at most 60")

    try:
        inspect_keys(args.seconds, args.kitty)
    except KeyboardInterrupt:
        pass
    except OSError as error:
        parser.exit(1, f"inspect-keys: {error}\n")


if __name__ == "__main__":
    main()
