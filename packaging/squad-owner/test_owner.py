import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
import uuid

import owner


class HostContract(unittest.TestCase):
    def setUp(self):
        self.bound = dict(owner="principal", forum="forum", expires=4_000_000_000,
                          source=str(uuid.uuid4()), task=str(uuid.uuid4()),
                          binding=str(uuid.uuid4()), session=str(uuid.uuid4()))
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.enterContext(patch("owner.runtime", return_value=self.root))
        self.lock = self.enterContext((self.root / "squad-owner.lock").open("a"))
        owner.fcntl.flock(self.lock, owner.fcntl.LOCK_EX)
        self.path = self.root / "squad-owner.json"
        self.path.write_text(json.dumps(self.bound))
        self.read = {key: self.bound[key] for key in ("forum", "owner", "binding", "source")}
        self.read["op"] = "read"

    def test_profile_and_native_origin(self):
        cfg = owner.config("a" * 32, {"aiuditor": {"mode": "http",
            "url": "https://fixture.invalid/api/v1/aiuditor/review"}})
        profiles = cfg["mcp-profiles.json"]
        self.assertEqual(profiles["profiles"][profiles["active"]]["servers"], [])
        self.assertEqual(profiles["profiles"]["squad-owner"]["servers"], ["squad-owner"])
        self.assertEqual(cfg[owner.NATIVE + ".json"]["allowed_origins"],
                         ["chrome-extension://" + "a" * 32 + "/"])
        tid = str(uuid.uuid4())
        data = {"grant": {"tenant_id": tid}, "aiuditor_token": "synthetic", "aiuditor_tenant": tid}
        self.assertEqual(len(owner.session_payload(data)["secrets"]), 3)
        self.assertNotIn("synthetic", json.dumps(cfg))
        with self.assertRaises(ValueError):
            owner.session_payload(dict(data, aiuditor_tenant=str(uuid.uuid4())))

    @patch("owner.ask", return_value=True)
    @patch("owner.control")
    def test_only_one_scoped_read(self, control, ask):
        fact = dict(version=1, task_id=self.bound["task"], status="queued", desired="running")
        control.return_value = dict(outcome="ok", server=owner.SERVER, tool=owner.TOOL,
                                    result=dict(structuredContent=fact, content=["private"]))
        self.assertEqual(owner.dispatch(self.read, self.bound), {"structuredContent": fact})
        control.assert_called_once_with("/session/" + self.bound["session"] + "/mcp/call",
            {"decision": "approve", "server": owner.SERVER, "tool": owner.TOOL,
             "arguments": {"source_task_id": self.bound["source"]}})
        ask.assert_called_once()

    @patch("owner.ask", return_value=False)
    @patch("owner.control")
    def test_denial_and_scope(self, control, ask):
        for field in ("forum", "owner", "source", "binding", "op"):
            with self.assertRaises(ValueError):
                owner.dispatch(dict(self.read, **{field: "wrong"}), self.bound)
        with self.assertRaises(ValueError):
            owner.dispatch(self.read, dict(self.bound, expires=0))
        ask.assert_not_called()
        self.assertEqual(owner.dispatch(self.read, self.bound), {"denied": True})
        self.assertEqual(control.call_args.args[1]["decision"], "deny")

    @patch("owner.select.select")
    @patch("owner.control")
    def test_parent_loss_and_replacement(self, control, wait):
        sid = str(uuid.uuid4())
        control.return_value = {"id": sid, "mcp_profile": owner.SERVER, "mcp_servers": [owner.SERVER]}
        grant = {"tenant_id": sid, "task_id": self.bound["task"], "expires": "2090-01-01T00:00:00Z",
                 "request": {"source_task_id": self.bound["source"], "forum_id": "forum"}}
        data = {"owner": "principal", "grant": grant, "aiuditor_token": "fixture", "aiuditor_tenant": sid}
        with self.assertRaises(BlockingIOError):
            owner.serve(data)
        control.assert_not_called()
        self.lock.close()
        with self.assertRaises(ValueError):
            owner.active_binding()
        wait.side_effect = lambda *_: self.assertEqual(owner.active_binding()["session"], sid)
        owner.serve(data)
        wait.assert_called_once()
        self.assertFalse(self.path.exists())
        control.assert_called_with("/session/" + sid)
