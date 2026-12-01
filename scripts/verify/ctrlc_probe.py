#!/usr/bin/env python3
"""Regression probe for Ctrl+C handling, driven through a real pty.

Three behaviours are asserted:

1. at an empty prompt, two Ctrl+C presses within 2s exit cleanly;
2. on a half-typed line, the first Ctrl+C clears it and the process survives;
3. while the model is streaming, Ctrl+C aborts only that turn: the process
   stays alive, the prompt still works, and the aborted turn is not persisted.

The mock provider is started automatically with a delay so there is a reliable
window between "request sent" and "first token".

Usage:
    python3 scripts/verify/ctrlc_probe.py [--bin target/debug/rpi] [--delay 3]
"""

from __future__ import annotations

import argparse
import fcntl
import json
import os
import pty
import re
import select
import struct
import subprocess
import sys
import tempfile
import termios
import time
from pathlib import Path

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


def _become_session_leader() -> None:
    # Own session + controlling terminal: ^C is then delivered as SIGINT to the
    # child's foreground process group, exactly like a real shell.
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


class Session:
    def __init__(self, binary: str, work: str, home: str, base_url: str, *args: str):
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
        # Scrub ambient RPI_* exports so the probe is hermetic regardless of
        # the invoking shell, then apply exactly what the assertions need.
        env = {k: v for k, v in os.environ.items() if not k.startswith("RPI_")}
        env.update(
            {
                "HOME": home,
                "RPI_BASE_URL": base_url,
                "RPI_API_KEY": "test-key",
                "RPI_MODEL": "mock-model",
                "RPI_PROXY": "",
                "TERM": "xterm-256color",
            }
        )
        self.master = master
        self.proc = subprocess.Popen(
            [binary, *args],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            env=env,
            cwd=work,
            close_fds=True,
            preexec_fn=_become_session_leader,
        )
        os.close(slave)
        self.out = b""

    def drain(self, seconds: float) -> None:
        end = time.time() + seconds
        while time.time() < end:
            ready, _, _ = select.select([self.master], [], [], 0.05)
            if ready:
                try:
                    data = os.read(self.master, 65536)
                except OSError:
                    return
                if not data:
                    return
                self.out += data

    def send(self, data: bytes) -> None:
        os.write(self.master, data)

    def text(self) -> str:
        raw = self.out.decode(errors="replace")
        return re.sub(r"\x1b\[[0-9;?]*[a-zA-Z]", "", raw)

    def wait(self, timeout: float) -> int | None:
        try:
            return self.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            return None

    def kill(self) -> None:
        if self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait(timeout=5)

    def close(self) -> None:
        self.kill()
        try:
            os.close(self.master)
        except OSError:
            pass


class Checker:
    def __init__(self) -> None:
        self.failures: list[str] = []

    def check(self, label: str, condition: bool, detail: str = "") -> None:
        status = "PASS" if condition else "FAIL"
        print(f"  [{status}] {label}" + (f" — {detail}" if detail and not condition else ""))
        if not condition:
            self.failures.append(label)


def start_mock(delay: float) -> tuple[subprocess.Popen, str]:
    with tempfile.TemporaryDirectory(prefix="rpi-mock-") as directory:
        log = Path(directory) / "server.log"
        command = [
            sys.executable, os.path.join(REPO, "scripts", "verify", "mock_server.py"),
            "--port", "0", "--delay", str(delay),
        ]
        with log.open("wb") as output:
            proc = subprocess.Popen(command, stdout=output, stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            match = re.search(r"127\.0\.0\.1:(\d+)", log.read_text(errors="replace"))
            if match:
                return proc, f"http://127.0.0.1:{match.group(1)}/v1"
            if proc.poll() is not None:
                break
            time.sleep(0.05)
        proc.kill()
        proc.wait(timeout=5)
        detail = log.read_text(errors="replace").strip() or "no output"
        raise SystemExit(f"mock server did not start:\n{detail}")


def session_files(home: str) -> list[str]:
    root = os.path.join(home, ".rpi", "sessions")
    found = []
    for dirpath, _, names in os.walk(root):
        for name in names:
            if name.endswith(".jsonl"):
                found.append(os.path.join(dirpath, name))
    return found


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", default=os.path.join(REPO, "target", "debug", "rpi"))
    parser.add_argument("--delay", type=float, default=4.0)
    args = parser.parse_args()

    binary = os.path.abspath(args.bin)
    if not os.access(binary, os.X_OK):
        raise SystemExit(f"binary not found: {binary} (run: cargo build)")

    work = tempfile.mkdtemp(prefix="rpi-ctrlc-work-")
    home = tempfile.mkdtemp(prefix="rpi-ctrlc-home-")
    with open(os.path.join(work, "hello.txt"), "w", encoding="utf-8") as handle:
        handle.write("hello from the fixture file\n")

    mock, base_url = start_mock(args.delay)
    checker = Checker()
    try:
        print("case 1: two Ctrl+C at an empty prompt exit")
        session = Session(binary, work, home, base_url, "--repl")
        try:
            session.drain(1.2)
            session.send(b"\x03")
            session.drain(0.5)
            session.send(b"\x03")
            session.drain(0.8)
            code = session.wait(3)
            checker.check("process exited", code == 0, f"exit code {code}")
            checker.check(
                "first Ctrl+C advertised the double-press quit",
                "Ctrl+C again within 2s" in session.text(),
            )
        finally:
            session.close()

        print("case 2: Ctrl+C on a half-typed line clears it, second press exits")
        session = Session(binary, work, home, base_url, "--repl")
        try:
            session.drain(1.2)
            session.send(b"half typed prompt")
            session.drain(0.4)
            session.send(b"\x03")
            session.drain(0.6)
            checker.check("still alive after the first Ctrl+C", session.proc.poll() is None)
            session.send(b"\x03")
            session.drain(0.8)
            code = session.wait(3)
            checker.check("exited after the second Ctrl+C", code == 0, f"exit code {code}")
        finally:
            session.close()

        print("case 3: Ctrl+C while streaming aborts the turn, not the process")
        session = Session(binary, work, home, base_url, "--repl")
        try:
            session.drain(1.2)
            session.send(b"read hello.txt\n")
            session.drain(1.0)  # request in flight; mock stalls before any token
            session.send(b"\x03")
            session.drain(1.5)
            code = session.proc.poll()
            checker.check("process survived Ctrl+C", code is None, f"exit code {code}")
            checker.check(
                "interruption was reported",
                "interrupted" in session.text().lower(),
            )
            session.send(b"/tools\n")
            session.drain(0.8)
            checker.check("prompt still usable", "read, write, edit" in session.text())
            session.send(b"/exit\n")
            session.drain(0.6)
            checker.check("clean exit afterwards", session.wait(3) == 0)
        finally:
            session.close()

        print("case 4: the aborted turn was not persisted")
        bodies = []
        for path in session_files(home):
            with open(path, encoding="utf-8") as handle:
                bodies.extend(json.loads(line) for line in handle if line.strip())
        messages = [entry for entry in bodies if entry.get("type") == "message"]
        leaked = [
            entry
            for entry in messages
            if "read hello.txt" in json.dumps(entry.get("message", {}))
        ]
        checker.check("no user message from the aborted turn", not leaked, f"{len(leaked)} leaked")
    finally:
        mock.kill()
        mock.wait(timeout=5)

    if checker.failures:
        print(f"\n{len(checker.failures)} check(s) failed: {', '.join(checker.failures)}")
        return 1
    print("\nall Ctrl+C checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
