#!/usr/bin/env python3
"""Exercise the full-screen client through a real PTY and the loopback provider."""

import argparse
from collections.abc import Callable
import fcntl
import os
from pathlib import Path
import struct
import tempfile
import termios
import time

from ctrlc_probe import REPO, Session, session_files, start_mock

MOCK_ANSWER = "hello from the mock provider."


def expect(session: Session, text: str, after: int = 0) -> None:
    deadline = time.monotonic() + 12
    # Empty cells can be drawn by moving the cursor instead of printing spaces.
    expected = "".join(text.split())
    while time.monotonic() < deadline:
        session.drain(0.1)
        if expected in "".join(session.text()[after:].split()):
            return
        if session.proc.poll() is not None:
            break
    raise AssertionError(f"expected {text!r}, got {session.text()[after:][-1600:]!r}")


def wait_for_session(session: Session, ready: Callable[[], bool]) -> None:
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        session.drain(0.1)
        if ready():
            session.drain(0.25)
            return
        if session.proc.poll() is not None:
            break
    raise AssertionError(f"turn was not persisted: {session.text()[-1600:]!r}")


def expect_exit(session: Session) -> None:
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        session.drain(0.1)
        if session.proc.poll() is not None:
            assert session.proc.returncode == 0, session.text()[-1600:]
            return
    raise AssertionError(f"TUI did not exit: {session.text()[-1600:]!r}")


def force_redraw(session: Session) -> None:
    # The raw PTY log only contains changed cells until the terminal resizes.
    size = fcntl.ioctl(session.master, termios.TIOCGWINSZ, bytes(8))
    rows, columns, _, _ = struct.unpack("HHHH", size)
    fcntl.ioctl(
        session.master, termios.TIOCSWINSZ,
        struct.pack("HHHH", rows + 1, columns, 0, 0),
    )


def verify(binary: str, work: Path, home: Path, base_url: str) -> None:
    session = Session(binary, str(work), str(home), base_url)
    try:
        expect(session, "Ready")
        expect(session, "Write a prompt or type /")
        expect(session, "F1 Keys")
        assert b"\x1b[?1049h" in session.out, "alternate screen was not enabled"
        assert b"\x1b[?1006h" in session.out, "mouse capture was not enabled"
        session.send(b"/approval ask\r")
        expect(session, "approval mode set to ask")
        session.drain(0.25)
        session.send(b"read hello.txt\r")
        expect(session, "Working")
        session.send(b"\x03")
        expect(session, "interrupted; turn rolled back")
        assert not session_files(str(home)), "a cancelled first turn created a transcript"

        # Shrink the terminal before sending a multiline CJK prompt via bracketed paste.
        fcntl.ioctl(session.master, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 76, 0, 0))
        offset = len(session.text())
        expect(session, "Ready", offset)
        offset = len(session.text())
        session.send("\x1b[200~你好\nread hello.txt\x1b[201~".encode())
        expect(session, "你好", offset)
        session.send(b"\r")
        def first_turn_saved() -> bool:
            paths = session_files(str(home))
            return bool(paths) and MOCK_ANSWER in Path(paths[0]).read_text()

        wait_for_session(session, first_turn_saved)
        paths = session_files(str(home))
        assert len(paths) == 1
        saved = Path(paths[0]).read_text()
        assert "你好\\nread hello.txt" in saved
        assert MOCK_ANSWER in saved

        offset = len(session.text())
        session.send(b"write hello.txt\r")
        expect(session, "Awaiting approval", offset)
        assert (work / "hello.txt").read_text() == "fixture"
        session.send(b"y")
        wait_for_session(session, lambda: Path(paths[0]).read_text().count(MOCK_ANSWER) == 2)
        assert (work / "hello.txt").read_text() == "approved"
        saved = Path(paths[0]).read_bytes()

        offset = len(session.text())
        session.send(b"write outside\r")
        expect(session, "Awaiting approval", offset)
        session.send(b"a")
        session.drain(0.25)
        assert not (work.parent / "outside.txt").exists()
        session.send(b"\x03")
        expect(session, "Ready", offset)
        assert not (work.parent / "outside.txt").exists()
        assert Path(paths[0]).read_bytes() == saved, "cancelled turn changed the transcript"

        offset = len(session.text())
        session.send(b"/con")
        expect(session, "/context", offset)
        session.send(b"\x1bOP")
        expect(session, "Shortcuts", offset)
        expect(session, "Follow live output", offset)
        session.send(b"\x1b[200~ignored\x1b[201~\x1b")
        session.drain(0.3)
        offset = len(session.text())
        session.send(b"\t\r")
        expect(session, "Ready", offset)
        offset = len(session.text())
        force_redraw(session)
        expect(session, "window:", offset)

        # Send SGR mouse wheel events over the composer in a short viewport.
        size = fcntl.ioctl(session.master, termios.TIOCGWINSZ, bytes(8))
        offset = len(session.text())
        fcntl.ioctl(session.master, termios.TIOCSWINSZ, struct.pack("HHHH", 12, 76, 0, 0))
        expect(session, "/ Commands", offset)
        offset = len(session.text())
        session.send(b"\x1b[<64;10;9M")
        expect(session, "Ctrl+End Live", offset)
        offset = len(session.text())
        session.send(b"\x1b[<65;10;9M")
        expect(session, "/ Commands", offset)

        verify_prompt_history(session)
        fcntl.ioctl(session.master, termios.TIOCSWINSZ, size)
        session.drain(0.2)

        verify_model_picker(session, b"\r")
        session.send(b"/exit\r")
        expect_exit(session)
        assert b"\x1b[?1006l" in session.out, "mouse capture was not disabled"
        assert b"\x1b[?1049l" in session.out, "alternate screen was not restored"
    finally:
        session.close()

    # A newer empty transcript must not shadow the populated conversation.
    empty = Path(paths[0]).with_name("9999999999999.jsonl")
    header = Path(paths[0]).read_text(encoding="utf-8").splitlines()[0]
    empty.write_text(header + "\n", encoding="utf-8")
    resumed = Session(binary, str(work), str(home), base_url, "--resume")
    try:
        expect(resumed, MOCK_ANSWER)
        resumed.send(b"\x04")
        expect_exit(resumed)
    finally:
        resumed.close()
    assert len(session_files(str(home))) == 2


def verify_prompt_history(session: Session) -> None:
    offset = len(session.text())
    session.send(b"\x1b[200~zzzzzzz\nzzdraftold\x1b[201~")
    expect(session, "zzdraftold", offset)

    # Alt+Up moves to the first line, and Up still recalls history from there.
    offset = len(session.text())
    session.send(b"\x1b[1;3A!")
    expect(session, "!", offset)
    offset = len(session.text())
    force_redraw(session)
    expect(session, "› zzzzzzz!", offset)
    for key, draft in [
        (b"\x1b[A", "/context"),
        (b"\x1b[A", "write outside"),
        (b"\x1b[B", "/context"),
        (b"\x1b[B", "zzdraftold"),
    ]:
        offset = len(session.text())
        session.send(key)
        expect(session, draft, offset)
    session.send(b"\x03")
    session.drain(0.2)


def verify_model_picker(session: Session, enter: bytes) -> None:
    def open_picker() -> int:
        offset = len(session.text())
        session.send(b"/model" + enter)
        if enter == b"\r":
            session.drain(0.3)
            force_redraw(session)
        expect(session, "Select model", offset)
        return offset

    offset = open_picker()
    expect(session, "mock-model (current)", offset)
    session.send(b"\x1b")
    session.drain(0.3)

    offset = open_picker()
    session.send(b"\x1b[B\r")
    expect(session, "switched to gpt-4o-mini", offset)
    session.drain(0.3)

    offset = open_picker()
    session.send(b"\x1b[F\r")
    expect(session, "Esc Back", offset)
    session.send(b"openai custom-model\r")
    if enter == b"\r":
        expect(session, "Ready", offset)
        offset = len(session.text())
        # Force a full repaint to read the model from the status bar.
        fcntl.ioctl(session.master, termios.TIOCSWINSZ, struct.pack("HHHH", 25, 90, 0, 0))
        expect(session, "custom-model · ask · Ready", offset)
    else:
        expect(session, "switched to custom-model", offset)
    session.drain(0.3)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", default=os.path.join(REPO, "target/debug/rpi"))
    args = parser.parse_args()
    mock, base_url = start_mock(0.25)
    try:
        with tempfile.TemporaryDirectory(prefix="rpi-tui-") as directory:
            work = Path(directory) / "work"
            home = Path(directory) / "home"
            work.mkdir()
            home.mkdir()
            (work / "hello.txt").write_text("fixture")
            binary = os.path.abspath(args.bin)
            verify(binary, work, home, base_url)
            repl = Session(binary, str(work), str(home), base_url, "--repl")
            try:
                expect(repl, "rpi>")
                verify_model_picker(repl, b"\n")
                repl.send(b"\x04")
                expect_exit(repl)
            finally:
                repl.close()
    finally:
        mock.kill()
        mock.wait(timeout=5)
    print("TUI PTY checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
