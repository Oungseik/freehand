"""Exercise the Linux terminal offline with python3 rust/pty-smoke.py target/debug/freehand."""

import fcntl
import json
import os
from pathlib import Path
import re
import select
import shlex
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time


def resize(fd, columns, rows):
    size = struct.pack("HHHH", rows, columns, 0, 0)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, size)


def expect(fd, *parts):
    """Wait on terminal output, tolerating split writes, ANSI styles and cursor movement."""
    deadline = time.monotonic() + 8
    data = bytearray()
    while time.monotonic() < deadline:
        if select.select([fd], [], [], max(0, deadline - time.monotonic()))[0]:
            data.extend(os.read(fd, 65536))
            text = re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", data).replace(b" ", b"")
            if all(part in data or part.replace(b" ", b"") in text for part in parts):
                return
    raise AssertionError(f"Missing {parts!r} in terminal output {data[-500:]!r}")


def exercise(binary, response):
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp).resolve()
        project = root / "project"
        project.mkdir()
        (project / "AGENTS.md").write_text("Offline terminal test\n")
        for base, description in [(root, "Personal review"), (project, "Project review")]:
            skill = base / ".agents/skills/review-sample"
            skill.mkdir(parents=True)
            (skill / "SKILL.md").write_text(f"---\nname: review-sample\ndescription: {description}\n---\n")
        home = root / "freehand"
        env = dict(HOME=str(root), FREEHAND_HOME=str(home), PATH=os.environ["PATH"], TERM="xterm-256color")
        # Check that Ctrl-G releases the TTY before the editor starts and reads the draft back.
        editor = root / "editor.py"
        editor.write_text(
            "import pathlib, sys, termios\n"
            "assert termios.tcgetattr(0)[3] & termios.ICANON\n"
            "path = pathlib.Path(sys.argv[1])\n"
            "assert path.read_text() == 'first\\nsecond'\n"
            "path.write_text('editor-ready')\n"
        )
        env["EDITOR"] = shlex.join([sys.executable, str(editor)])
        master, slave = os.openpty()
        try:
            resize(slave, 90, 26)
            before = termios.tcgetattr(slave)
            with subprocess.Popen(
                [binary], cwd=project, env=env, stdin=slave, stdout=slave, stderr=slave, start_new_session=True
            ) as child:
                try:
                    expect(master, b"\x1b[?1049h", b"\x1b[?2004h", b"Trust this folder?", b"No sandbox")
                    os.write(master, response)
                    expect(master, b"Ask anything")
                    resize(slave, 38, 12)
                    child.send_signal(signal.SIGWINCH)
                    expect(master, b"Freehand")
                    os.write(master, b"\x1b[200~first\nsecond\x1b[201~\x07")
                    expect(master, b"\x1b[?1049l", b"\x1b[?1049h", b"editor-ready")
                    os.write(master, b"\x03")
                    expect(master, b"Ask anything")
                    resize(slave, 90, 70)
                    child.send_signal(signal.SIGWINCH)
                    expect(master, b"Freehand")
                    os.write(master, b"/")
                    expect(master, b"Commands")
                    os.write(master, b"help\r")
                    expect(master, b"/quit")
                    os.write(master, b"/skills\r")
                    expect(master, b"Project review" if response == b"y" else b"Personal review")
                    os.write(master, b"\x04")
                    expect(master, b"\x1b[?2004l", b"\x1b[?1049l")
                    assert child.wait(timeout=5) == 0
                finally:
                    if child.poll() is None:
                        child.kill()
            assert termios.tcgetattr(slave) == before, "The terminal settings changed"
            config = json.loads((home / "config.json").read_text())
            expected = "trusted" if response == b"y" else "untrusted"
            assert config["projects"][str(project)] == expected
        finally:
            os.close(master)
            os.close(slave)


if __name__ == "__main__":
    executable = Path(sys.argv[1]).resolve(strict=True)
    for answer in [b"y", b"n"]:
        exercise(executable, answer)
    print("Terminal smoke test passed for trusted and untrusted projects.")
