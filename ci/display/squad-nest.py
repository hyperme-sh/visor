#!/usr/bin/env python3
"""A private companion socket for the X11 Nest click scenario."""

import json
import os
import sys
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from socketserver import UnixStreamServer


class CompanionHandler(BaseHTTPRequestHandler):
    timeout = 2

    def reply(self, body):
        data = json.dumps(body).encode()
        self.send_response(HTTPStatus.OK)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path != "/companion":
            self.send_error(HTTPStatus.NOT_FOUND)
            return
        self.reply({
            "open": True,
            "session": {"id": self.server.session, "purpose": "Squad Nest"},
            "automation": {"phase": "off"},
        })
        (self.server.directory / "polled").touch()

    def do_POST(self):
        if self.path != "/companion/squad":
            self.send_error(HTTPStatus.NOT_FOUND)
            return
        size = int(self.headers.get("Content-Length", "0"))
        if not 1 <= size <= 128 or "Authorization" in self.headers:
            self.send_error(HTTPStatus.BAD_REQUEST)
            return
        if json.loads(self.rfile.read(size)) != {"session": self.server.session}:
            self.send_error(HTTPStatus.CONFLICT)
            return
        self.reply({"session": self.server.session, "destination": self.server.destination})

    def address_string(self):
        return "companion"

    def log_request(self, code="-", size="-"):
        if self.command != "GET" or code != HTTPStatus.OK:
            super().log_request(code, size)


def main():
    directory, session, destination = sys.argv[1:]
    directory = Path(directory)
    os.umask(0o077)
    with UnixStreamServer(str(directory / "companion.sock"), CompanionHandler) as server:
        server.directory = directory
        server.session = session
        server.destination = destination
        server.serve_forever()


if __name__ == "__main__":
    main()
