#!/usr/bin/python3 -I
"""Linux TEST host. The browser can request only the already bound read."""
import datetime
import fcntl
import http.client
import json
import os
from pathlib import Path
import re
import select
import socket
import stat
import struct
import subprocess
import sys
import time
import uuid

SERVER = "squad-owner"
TOOL = "readSquadTaskStatus"
NATIVE = "sh.hyperme.squad_owner"


def require(ok):
    if not ok:
        raise ValueError("invalid owner binding")


def canonical(value):
    parsed = uuid.UUID(value)
    require(parsed.int and str(parsed) == value)
    return value


def runtime():
    root = Path(os.environ["XDG_RUNTIME_DIR"]) / "hypermesh"
    info = root.lstat()
    require(root.is_absolute() and stat.S_ISDIR(info.st_mode)
            and info.st_uid == os.getuid() and not info.st_mode & 0o077)
    return root


class Control(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(12)
        self.sock.connect(str(runtime() / "control.sock"))
        peer = self.sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
        require(struct.unpack("3i", peer)[1] == os.getuid())


def control(path, body=None):
    conn = Control("localhost")
    try:
        conn.request("DELETE" if body is None else "POST", path,
                     None if body is None else json.dumps(body),
                     {"Content-Type": "application/json"})
        res = conn.getresponse()
        if body is None:
            require(res.status in (204, 404))
            return None
        require(res.status in (200, 201))
        raw = res.read(65537)
        require(len(raw) <= 65536)
        return json.loads(raw)
    finally:
        conn.close()


def config(extension, endpoints):
    require(re.fullmatch("[a-p]{32}", extension))
    aiu = endpoints["aiuditor"]
    require(aiu["mode"] == "http" and aiu.get("fail_closed", True) is True
            and re.fullmatch(r"https://[A-Za-z0-9.-]+(:[0-9]+)?/api/v1/aiuditor/review", aiu["url"]))
    return {
        "mcp.json": {"mcpServers": {SERVER: {"type": "stdio", "command": "/usr/bin/conductor",
            "args": ["squad-mcp", "/etc/hypermesh/conductor.json"]}}},
        "mcp-profiles.json": {"active": "default", "profiles": {
            "default": {"servers": []}, SERVER: {"servers": [SERVER]}}},
        NATIVE + ".json": {"name": NATIVE, "description": "Visor owner task read",
            "type": "stdio", "path": str(Path(__file__).resolve()),
            "allowed_origins": ["chrome-extension://" + extension + "/"]},
    }


def configure(extension):
    files = config(extension, json.loads(Path("/etc/hypermesh/conductor.json").read_bytes()))
    home = Path.home() / ".config"
    target = home / "hypermesh-squad-owner"
    native_dir = home / "chromium" / "NativeMessagingHosts"
    native_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    target.mkdir(mode=0o700)
    for name, value in files.items():
        with (target / name).open("x") as out:
            json.dump(value, out, indent=2)
    # Chromium reads its manifest here. Never replace another registration.
    manifest = NATIVE + ".json"
    (native_dir / manifest).symlink_to(target / manifest)


def session_payload(data):
    grant = data["grant"]
    secrets = {"squad-owner-grant": json.dumps(grant, separators=(",", ":")),
               "squad-aiuditor-token": data["aiuditor_token"],
               "squad-aiuditor-tenant": canonical(data["aiuditor_tenant"])}
    require(grant["tenant_id"] == data["aiuditor_tenant"])
    return {"purpose": "Read one delegated Squad task", "mcp_profile": SERVER,
            "recipes": [], "skills": [], "agent": {"name": SERVER, "instructions": "Read status only"},
            "secrets": [{"name": k, "source": "local", "value": v} for k, v in secrets.items()]}


def serve(data):
    # Keep the existing authenticated parent in charge of session lifetime.
    grant = data["grant"]
    scope = grant["request"]
    expiry = datetime.datetime.fromisoformat(grant["expires"].replace("Z", "+00:00"))
    require(expiry.tzinfo and expiry.timestamp() > time.time())
    binding = {"forum": scope["forum_id"], "owner": data["owner"],
               "source": canonical(scope["source_task_id"]), "task": canonical(grant["task_id"]),
               "expires": expiry.timestamp(), "binding": str(uuid.uuid4())}
    path = runtime() / "squad-owner.json"
    with (runtime() / "squad-owner.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        path.unlink(missing_ok=True)
        opened = control("/session", session_payload(data))
        sid = canonical(opened["id"])
        try:
            require(opened["mcp_servers"] == [SERVER] and opened["mcp_profile"] == SERVER)
            with path.open("x") as out:
                json.dump(dict(binding, session=sid), out)
            print("ready", flush=True)
            select.select([sys.stdin], [], [], max(0, expiry.timestamp() - time.time()))
        finally:
            path.unlink(missing_ok=True)
            control("/session/" + sid)


def active_binding():
    # A killed parent cannot keep a grant active via a leftover file.
    with (runtime() / "squad-owner.lock").open("r") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            return json.loads((runtime() / "squad-owner.json").read_bytes())
    raise ValueError("owner disconnected")


def ask(activity):
    return subprocess.run(["/usr/bin/zenity", "--question", "--default-cancel", "--timeout=7",
                           "--text", "Share status of Squad activity " + activity +
                           " with test.s3r.ch?"], timeout=8, check=False).returncode == 0


def dispatch(msg, bound):
    require(bound["expires"] > time.time() and msg["owner"] == bound["owner"]
            and msg["forum"] == bound["forum"])
    if msg["op"] == "bind":
        return {key: bound[key] for key in ("source", "task", "binding")}
    require(msg["op"] == "read" and msg["binding"] == bound["binding"]
            and msg["source"] == bound["source"])
    task = canonical(bound["task"])
    decision = "approve" if ask(task[-12:]) else "deny"
    require(bound["expires"] > time.time() and active_binding() == bound)
    reply = control("/session/" + canonical(bound["session"]) + "/mcp/call",
                    {"decision": decision, "server": SERVER, "tool": TOOL,
                     "arguments": {"source_task_id": canonical(bound["source"])}})
    if decision == "deny":
        return {"denied": True}
    require(reply["outcome"] == "ok" and reply["tool"] == TOOL and reply["server"] == SERVER)
    result = reply["result"]
    if result.get("isError"):
        require(result["content"][0]["text"] == "squad_task_unavailable")
        return {"denied": True}
    fact = result["structuredContent"]
    require(set(fact) == {"version", "status", "desired", "task_id"} and fact["task_id"] == task
            and fact["version"] == 1 and fact["status"] in ("queued","delivered","completed","cancelled","failed","unknown")
            and fact["desired"] in ("running","paused","stopped"))
    return {"structuredContent": fact}


def native():
    try:
        size, = struct.unpack("=I", sys.stdin.buffer.read(4))
        require(0 < size <= 4096)
        msg = json.loads(sys.stdin.buffer.read(size))
        bound = active_binding()
        result = dispatch(msg, bound)
        require(bound == active_binding() and bound["expires"] > time.time())
    except Exception:
        result = {"unavailable": True}
    raw = json.dumps(result).encode()
    sys.stdout.buffer.write(struct.pack("=I", len(raw)) + raw)


if __name__ == "__main__":
    os.umask(0o077)
    try:
        if sys.argv[1] == "configure":
            configure(sys.argv[2])
        elif sys.argv[1] == "serve":
            require(stat.S_ISFIFO(os.fstat(0).st_mode))
            line = sys.stdin.buffer.readline(32769)
            require(len(line) <= 32768 and line.endswith(b"\n"))
            serve(json.loads(line))
        elif re.fullmatch("chrome-extension://[a-p]{32}/", sys.argv[1]):
            native()
        else:
            sys.exit(2)
    except Exception:
        sys.exit("Owner session unavailable")
