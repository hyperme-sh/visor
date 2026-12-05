#!/usr/bin/env python3
"""Fast companion-socket client for the display harness.

Python startup is too slow to pause a drag between pointer batches. This
process stays up. The harness is the only writer on stdin. There is no
listener. Each line is one action (start, pause, resume, stop) and opens
its own HTTP/1.1 connection on the companion Unix socket.

A closed stdin is the same as quit.
"""

import os
import socket
import sys

ACTIONS = {"start", "pause", "resume", "stop"}
# The harness runtime directory holds exactly these two sockets.
SOCKET_NAMES = {"companion.sock": "companion.sock", "control.sock": "control.sock"}


def post(path, action):
    body = '{"action":"%s"}' % action
    request = (
        "POST /companion/automation HTTP/1.1\r\n"
        "host: hypermesh\r\n"
        "content-type: application/json\r\n"
        "content-length: %d\r\n"
        "connection: close\r\n\r\n%s" % (len(body), body)
    )
    stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    stream.settimeout(2)
    try:
        stream.connect(os.path.join(os.environ["HYPERMESH_RUNTIME_DIR"], SOCKET_NAMES[os.path.basename(path)]))
        stream.sendall(request.encode())
        data = b""
        while True:
            chunk = stream.recv(4096)
            if not chunk:
                break
            data += chunk
    except OSError as err:
        return 0, str(err)
    finally:
        stream.close()
    text = data.decode(errors="replace")
    line = text.split("\r\n", 1)[0]
    code = 0
    parts = line.split()
    if len(parts) >= 2 and parts[1].isdigit():
        code = int(parts[1])
    detail = text.replace("\r", " ").replace("\n", " ")
    return code, detail


def emit(line):
    try:
        print(line, flush=True)
    except BrokenPipeError:
        raise SystemExit(0)


def main():
    path = sys.argv[1]
    emit("ready")
    while True:
        raw = sys.stdin.readline()
        if raw == "":
            break
        action = raw.strip()
        if not action:
            continue
        if action == "quit":
            emit("ok")
            break
        if action not in ACTIONS:
            emit("err unknown")
            continue
        code, detail = post(path, action)
        if code == 204:
            emit("ok 204")
        else:
            emit("err %s %s" % (code, detail))


if __name__ == "__main__":
    try:
        main()
    except OSError as err:
        print("socket helper: %s" % err, file=sys.stderr)
        sys.exit(1)
