"""Drive `relate` in a PTY and pin the interactive history (ADR-0945).

Session one runs two statements, lists them with `.history`, recalls the last
with the up arrow, and quits; the history file then holds both entries and
no `.history` line (`.quit` is one). Session two starts from that file: `.history` lists the
persisted entries, a filter and a count select from them, `.history clear`
empties the list and truncates the file. Prints `OK` when every step holds.
"""

from __future__ import annotations

import os
import re
import sys
import time

import pty_driver


def has(pattern: str):
    rx = re.compile(pattern, re.M)
    return lambda blob: rx.search(blob.decode("utf-8", "replace")) is not None


def send_line(fd: int, line: str) -> None:
    os.write(fd, line.encode() + b"\r")


def main() -> int:
    if len(sys.argv) != 3:
        print("usage: pty_history.py PATH_TO_RELATE HISTORY_FILE", file=sys.stderr)
        return 2
    binary, path = sys.argv[1], sys.argv[2]

    args = ("query", "--history", path)

    # Session one.
    with pty_driver.session(binary, args=args) as (fd, _):
        send_line(fd, "RETURN 1 AS a;")
        pty_driver.expect(fd, has(r"\|\s*1\s*\|"), "the first result")
        send_line(fd, "RETURN 2 AS b;")
        pty_driver.expect(fd, has(r"\|\s*2\s*\|"), "the second result")
        send_line(fd, ".history")
        out = pty_driver.expect(
            fd,
            has(r"^\s*2  RETURN 2 AS b;"),
            "the listing of both entries",
        )
        if not has(r"^\s*1  RETURN 1 AS a;")(out):
            pty_driver.fail("entry 1 is not listed", out)
        # The history command is never an entry: a second listing is unchanged.
        send_line(fd, ".history 9")
        out = pty_driver.expect(fd, has(r"^\s*2  RETURN 2 AS b;"), "the second listing")
        if re.search(r"^\s*3  ", out.decode("utf-8", "replace").split(".history 9")[-1], re.M):
            pty_driver.fail("the .history command was recorded", out)
        # Up arrow recalls the last statement; Enter runs it again.
        time.sleep(0.2)
        os.write(fd, b"\x1b[A")
        time.sleep(0.2)
        os.write(fd, b"\r")
        pty_driver.expect(fd, has(r"\|\s*b\s*\|"), "the recalled statement's header")

    with open(path, encoding="utf-8") as f:
        saved = f.read()
    # Dot commands are entries too (only `.history` is not): `.quit` is last.
    # The up-arrow re-run appends the duplicate, and exit leaves a file
    # within its bound as is (ADR-1034 §1); the next session collapses it.
    if saved != "RETURN 1 AS a;\nRETURN 2 AS b;\nRETURN 2 AS b;\n.quit\n":
        pty_driver.fail(f"unexpected history file: {saved!r}")
    if os.name == "posix" and (os.stat(path).st_mode & 0o777) != 0o600:
        pty_driver.fail("the history file is not owner-only")

    # Session two starts from the file.
    with pty_driver.session(binary, args=args) as (fd, _):
        send_line(fd, ".history 1")
        out = pty_driver.expect(fd, has(r"^\s*3  \.quit"), "the persisted last entry")
        if has(r"^\s*2  RETURN 2 AS b;")(out):
            pty_driver.fail("`.history 1` listed more than one entry", out)
        send_line(fd, ".history AS a")
        pty_driver.expect(fd, has(r"^\s*1  RETURN 1 AS a;"), "the filtered entry")
        send_line(fd, ".history clear")
        pty_driver.expect(fd, pty_driver.prompt_ready, "prompt after clear", 15.0)
        send_line(fd, ".history 0")
        pty_driver.expect(fd, has(r"Usage: \.history"), "the usage line")

    with open(path, encoding="utf-8") as f:
        left = f.read()
    # The clear dropped the three old entries; only the `.quit` after it is
    # recorded afresh (`.history 0` is a history command, never an entry).
    if left != ".quit\n":
        pty_driver.fail(f"the history file survived a clear: {left!r}")
    print("OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
