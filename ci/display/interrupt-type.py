#!/usr/bin/env python3
"""Pre-arm an observer and inject one physical F12 after the first typed q.

Uses the harness's inherited uinput pipes and command lock, never a socket.
The bounded log observer emits timing evidence even when the overlap is missed.
"""
import fcntl
import json
import os
import select
import stat
import sys
import time


def open_file(directory, name, flags, mode):
    parent = os.fstat(directory)
    if not stat.S_ISDIR(parent.st_mode) or parent.st_uid != os.geteuid() or parent.st_mode & 0o022:
        raise ValueError("expected a harness-owned directory")
    fd = os.open(name, flags | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600, dir_fd=directory)
    info = os.fstat(fd)
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid() or info.st_nlink != 1:
        os.close(fd)
        raise ValueError("expected a harness-owned regular file")
    return os.fdopen(fd, mode)


def interrupt(offset, command_fd, ack_fd, log_dir, lock_dir, output_dir, attempt, timeout=5):
    started = time.monotonic_ns()
    evidence = {"observed_q": False, "acknowledged": False}
    deadline = time.monotonic() + timeout
    try:
        with (open_file(log_dir, "xev.log", os.O_RDONLY, "rb") as events,
              open_file(lock_dir, "uinput.cmd.lock", os.O_WRONLY | os.O_CREAT | os.O_APPEND, "a") as guard):
            events.seek(offset)
            with open_file(output_dir, f"type-observer-{attempt}.ready", os.O_WRONLY | os.O_CREAT | os.O_EXCL, "w"):
                pass
            pending = b""
            while time.monotonic() < deadline:
                pending += events.read(65536)
                lines = pending.split(b"\n")
                pending = lines.pop()
                if any(b"keysym 0x71, q" in line for line in lines):
                    evidence["observed_q"] = True
                    evidence["first_q_ms"] = (time.monotonic_ns() - started) / 1e6
                    # Match uinput_cmd's serialization; there is no competing
                    # command in this scenario, but never interleave pipe replies.
                    while True:
                        try:
                            fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
                            break
                        except BlockingIOError:
                            if time.monotonic() >= deadline:
                                raise TimeoutError("uinput lock deadline")
                            time.sleep(0.001)
                    evidence["stage"] = "send_key"
                    os.write(command_fd, b"key F12\n")
                    evidence["key_sent_ms"] = (time.monotonic_ns() - started) / 1e6
                    evidence["stage"] = "read_ack"
                    ack = b""
                    while not ack.endswith(b"\n"):
                        remaining = deadline - time.monotonic()
                        if remaining <= 0 or not select.select([ack_fd], [], [], remaining)[0]:
                            raise TimeoutError("uinput acknowledgement deadline")
                        chunk = os.read(ack_fd, 1)
                        if not chunk:
                            raise RuntimeError("uinput channel closed")
                        ack += chunk
                        if len(ack) > 128:
                            raise RuntimeError("invalid uinput acknowledgement")
                    if ack.strip() != b"ok":
                        raise RuntimeError("uinput command rejected")
                    evidence["acknowledged"] = True
                    return evidence
                time.sleep(0.001)
            raise TimeoutError("no typed q observed")
    except (OSError, RuntimeError, TimeoutError, ValueError) as error:
        evidence["error"] = str(error)
        return evidence
    finally:
        evidence["elapsed_ms"] = (time.monotonic_ns() - started) / 1e6


if __name__ == "__main__":
    offset, attempt = map(int, sys.argv[1:])
    if offset < 0 or not 1 <= attempt <= 3:
        raise SystemExit("invalid observer scope")
    result = interrupt(offset, 1, 0, 3, 4, 5, attempt)
    with open_file(5, f"type-observer-{attempt}.json", os.O_WRONLY | os.O_CREAT | os.O_EXCL, "w") as report:
        report.write(json.dumps(result) + "\n")
    sys.exit(0 if result["acknowledged"] else 1)
