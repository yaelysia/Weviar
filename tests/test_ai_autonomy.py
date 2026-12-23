"""Synthetic AI provider, real owner HTTP, isolated stores and signed member identities."""
import json
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from tests.test_native_http import NodeFixture


def tool(function, **args):
    return {"tool_calls": [{"index": 0, "id": "fixture", "type": "function",
            "function": {"name": function, "arguments": json.dumps(args)}}]}


class AssistantTest(unittest.TestCase):
    def setUp(self):
        self.inputs = []
        self.outputs = []
        self.started = threading.Event()
        self.release = threading.Event()
        self.addCleanup(self.release.set)

        class Gateway(BaseHTTPRequestHandler):
            def do_POST(handler):
                body = json.loads(handler.rfile.read(int(handler.headers["Content-Length"])))
                self.inputs.append((handler.headers.get("Authorization"), body))
                delta = self.outputs.pop(0) if self.outputs else {"content": "ok"}
                if delta == "disconnect":
                    self.started.set()
                    self.release.wait(30)
                    return
                if delta is None:
                    handler.send_error(503)
                    return
                reason = "tool_calls" if "tool_calls" in delta else "stop"
                data = {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
                handler.send_response(200)
                handler.send_header("Content-Type", "text/event-stream")
                handler.end_headers()
                handler.wfile.write(f"data: {json.dumps(data)}\n\ndata: [DONE]\n\n".encode())

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.profile = dict(url=f"http://127.0.0.1:{server.server_port}/v1", model="demo",
                            key="local-test", window=32768, max_tokens=2048)

    def local(self):
        self.a = NodeFixture()
        self.a.prepare(self.addCleanup)
        (self.a.state / "updates/current.json").write_text(
            json.dumps({"slot": self.a.slot, "version": "1.2.3"}), encoding="utf-8")
        self.boot()

    def boot(self):
        self.a.start(WEVIA_AI_URL="", WEVIA_AI_MODEL="", WEVIA_AI_KEY_FILE="", WEVIA_AI_READS="")
        self.a.csrf = json.loads(self.a.await_get("/api/nodes", 200))["csrf"]

    def ai(self, op, node=None, status=200, **params):
        node = node or self.a
        code, reply = node.action(dict(action="weviar-ai", op=op, **params), node.csrf, timeout=12)
        self.assertEqual(code, status, reply)
        return reply

    def configure(self, node=None, **kwargs):
        saved = self.ai("settings", node)
        return self.ai("save", node, revision=saved["revision"], profile={**self.profile, **kwargs})

    def wait(self, session, state="Completed", seconds=20):
        end = time.monotonic()+seconds
        while time.monotonic() < end:
            data = self.ai("get", session=session)
            if data["state"] == state:
                return data
            if data["state"] == "Paused":
                break
            time.sleep(.1)
        self.fail(data)

    def test_authorization_is_bound_to_exact_call_and_not_reused(self):
        self.local()
        op = "device.lifecycle.rename"
        settings = self.configure(grants={op: "ask"})
        catalog = {row["id"] for row in settings["catalog"]}
        self.assertTrue({"agent.codex.submit", "storage.transfer.start", "terminal.command.run",
                         "android.input.execute", "content.item.send", "agent.claude.send"} <= catalog)
        self.outputs = [tool("call_capability", id=op, arguments={"device": "local", "name": name})
                        for name in ["first", "second"]]
        sid = self.ai("start", text="rename")["id"]
        ticket = self.wait(sid, "WaitingUser")["approval"]["ticket"]
        self.assertNotEqual(self.a.mcp("get_device_status", {"device":"local"})["name"], "first")
        self.ai("approve", session=sid, ticket=ticket)
        second = self.wait(sid, "WaitingUser")["approval"]["ticket"]
        self.assertNotEqual(ticket, second)
        self.ai("approve", session=sid, ticket=ticket, status=400)
        self.ai("deny", session=sid, ticket=second)
        self.wait(sid)
        self.assertEqual(self.a.mcp("get_device_status", {"device":"local"})["name"], "first")

    def test_private_catalog_covers_every_published_operation_and_rechecks_revision(self):
        self.local()
        saved = self.configure(grants={"device.lifecycle.rename":"ask"})
        published = set()
        cursor = 0
        while cursor is not None:
            page = self.a.mcp("list_capabilities", {"detail":"brief","limit":50,"cursor":cursor})
            published.update(op["id"] for op in page["matches"])
            cursor = page["next_cursor"]
        self.assertEqual(published, {op["id"] for op in saved["catalog"] if not op["id"].startswith("panel.")})
        self.assertTrue(all(op["confirm"] for op in saved["catalog"] if op["id"].startswith("panel.local.mesh-")))
        self.outputs = [tool("call_capability",id="device.lifecycle.rename",arguments={"device":"local","name":"revoked"})]
        sid = self.ai("start",text="rename")["id"]
        approval = self.wait(sid,"WaitingUser")["approval"]
        self.ai("save",revision=saved["revision"],profile={**self.profile,"id":saved["active"],"grants":{}})
        self.ai("approve",session=sid,ticket=approval["ticket"],status=400)
        self.ai("deny",session=sid,ticket=approval["ticket"])
        self.wait(sid)
        self.assertNotEqual(self.a.mcp("get_device_status", {"device":"local"})["name"], "revoked")

    def test_invalid_arguments_are_repaired_before_submission(self):
        self.local()
        self.configure(grants={"device.lifecycle.rename":"allow"})
        self.outputs = [tool("call_capability", id="device.lifecycle.rename", arguments={"device":"local"})]
        sid = self.ai("start", text="bad arguments")["id"]
        self.wait(sid)
        self.assertEqual(json.loads(self.inputs[-1][1]["messages"][-1]["content"])["status"],"not_started")

    def test_persistent_grant_does_not_expose_another_operation(self):
        self.local()
        self.configure(grants={"device.lifecycle.rename":"allow"})
        self.outputs = [tool("call_capability", id="device.lifecycle.rename", arguments={"device":"local","name":"test"}),
                        tool("call_capability", id="device.lifecycle.exit", arguments={})]
        sid = self.ai("start", text="rename")["id"]
        self.wait(sid)
        self.assertEqual(self.a.mcp("get_device_status", {"device":"local"})["name"], "test")
        self.assertIn("未获授权", self.inputs[-1][1]["messages"][-1]["content"])

    def test_single_wake_after_restart_and_manual_memory_wins(self):
        self.local()
        self.configure(events=True, memory=True)
        self.outputs = [tool("remember", name="style", value="old"),
                        tool("wait_for_event", kind="delay", seconds=3)]
        sid = self.ai("start", text="wait")["id"]
        self.wait(sid, "WaitingEvent")
        self.assertEqual(self.ai("memory-list")["memories"][0]["value"], "old")
        self.ai("memory-save", name="style", value="preferred")
        self.assertEqual(len(self.inputs), 2)
        self.a.reap()
        self.boot()
        self.wait(sid)
        self.assertEqual(len(self.inputs), 3)
        self.assertIn("preferred", json.dumps(self.inputs[-1][1]))
        self.outputs = [tool("remember", name="style", value="overwrite")]
        self.wait(self.ai("start", text="check")["id"])
        self.assertEqual(self.ai("memory-list")["memories"][0]["value"], "preferred")
        self.assertFalse(self.ai("memory-remove", name="style")["memories"])

    def test_wait_checks_original_task_account_and_observes_completion(self):
        self.local()
        self.configure(events=True, grants={"task.record.get": "allow"})
        folder = self.a.state / "management-jobs/codex"
        folder.mkdir(parents=True, exist_ok=True)
        (folder / "status.json").write_text(
            json.dumps({"id": "2" * 32, "phase": "complete"}), encoding="utf-8")
        jobs = self.a.mcp("list_tasks", {"owner_device": "local", "kind": "management"})["tasks"]
        task = next(j["task"] for j in jobs if j["task"]["category"] == "codex")
        self.outputs = [
            tool("wait_for_event", kind="task", task={**task, "owner_account": "wrong"}),
            tool("wait_for_event", kind="task", task=task),
        ]
        self.wait(self.ai("start", text="wait for task")["id"])
        self.assertIn("账户", json.loads(self.inputs[1][1]["messages"][-1]["content"])["error"])
        observation = json.loads(self.inputs[2][1]["messages"][-1]["content"])
        self.assertEqual(observation, {"task": task, "phase": "complete"})

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux synthetic member transport")
    def test_signed_delegate_and_fallback_keep_origin_key_local(self):
        from tests.test_native_mesh import CatalogNode
        routes = tempfile.TemporaryDirectory()
        self.addCleanup(routes.cleanup)
        self.a, b = [CatalogNode(self, routes.name, label) for label in "ab"]
        self.a.forward_to(b)
        self.a.op("mesh-create")
        self.a.op("mesh-accept", code=b.op("mesh-join-request")["code"])
        b.wait_for_mesh(lambda m: len(m["members"]) == 2)
        self.a.op("refresh-resources")
        for _ in range(100):
            device = self.a.mcp("get_device_status", {"device":b.endpoint})
            if device.get("reachable") and "weviar.ai.inference.v1" in device.get("capabilities", []):
                break
            time.sleep(.2)
        self.assertTrue(device.get("reachable"), device)
        ak = self.ai("settings", b)["members"][0]["key"]
        bk = self.ai("settings")["members"][0]["key"]
        self.configure(b, callers=[ak], key="remote-test")
        self.configure(workers=[bk], prefer_remote=True, events=True, devices=True)
        self.outputs = [None, {"content":"recovered"}]
        result = self.wait(self.ai("start",text="test")["id"])
        self.assertEqual([k for k,_ in self.inputs],["Bearer remote-test","Bearer local-test"])
        self.assertEqual(result["route"]["epoch"],2)
        self.assertEqual(result["events"][-1]["text"],"recovered")
        normal=self.wait(self.ai("start",text="test")["id"])
        self.assertEqual(normal["route"]["worker"],bk)
        self.assertEqual(self.inputs[-1][0],"Bearer remote-test")
        self.outputs = [tool("wait_for_event", kind="online", device=b.endpoint)]
        self.wait(self.ai("start", text="wait for member")["id"])
        observation = json.loads(self.inputs[-1][1]["messages"][-1]["content"])
        self.assertTrue(observation["online"])
        self.assertEqual(observation["device"], b.endpoint)
        self.assertEqual(observation["connection"], device["connection"])
        # Kill the worker after it has issued the request, before any model response.
        self.outputs = ["disconnect", {"content":"local after disconnect"}]
        sid = self.ai("start", text="interrupt")["id"]
        self.assertTrue(self.started.wait(10))
        self.assertEqual(self.inputs[-1][0],"Bearer remote-test")
        b.reap()
        self.release.set()
        self.assertEqual(self.wait(sid, seconds=45)["route"]["epoch"], 2)
        self.assertEqual(self.inputs[-1][0],"Bearer local-test")
