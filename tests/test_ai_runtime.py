"""Exercise a real panel turn without a provider account or any real peers."""
import json
import os
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from tests.test_native_http import NodeFixture


class AiPanel(unittest.TestCase):
    def test_first_run_profiles_probe_and_key_isolation(self):
        calls = []
        secret = "synthetic-key-only"

        class Gateway(BaseHTTPRequestHandler):
            def do_GET(self):
                calls.append((self.path, self.headers.get("Authorization"), {}))
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b'{"data":[{"id":"demo-model"}]}')

            def do_POST(self):
                data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                calls.append((self.path, self.headers.get("Authorization"), data))
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                if data["tools"][0]["function"]["name"] == "connection_check":
                    delta = {"tool_calls": [{"index": 0, "id": "probe", "type": "function",
                              "function": {"name": "connection_check", "arguments": "{}"}}]}
                    finish = "tool_calls"
                else:
                    delta, finish = {"content": "ready"}, "stop"
                packet = {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
                self.wfile.write(f"data: {json.dumps(packet)}\n\ndata: [DONE]\n\n".encode())

        model = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
        self.addCleanup(model.server_close)
        self.addCleanup(model.shutdown)
        threading.Thread(target=model.serve_forever, daemon=True).start()
        node = NodeFixture()
        node.prepare(self.addCleanup)
        (node.state / "updates/current.json").write_text(
            json.dumps({"slot": node.slot, "version": "1.2.3"}), encoding="utf-8")

        def boot():
            node.start(WEVIA_AI_URL="", WEVIA_AI_MODEL="", WEVIA_AI_KEY_FILE="", WEVIA_AI_READS="",
                       NO_PROXY="127.0.0.1")
            return json.loads(node.await_get("/api/nodes", 200))["csrf"]

        csrf = boot()
        revision = ""

        def action(op, expected=200, **args):
            status, result = node.action(dict(action="weviar-ai", op=op, revision=revision, **args), csrf)
            self.assertNotIn(secret, json.dumps(result))
            self.assertEqual(status, expected, result)
            return result

        self.assertFalse(action("settings")["profiles"])
        profile = dict(url=f"http://127.0.0.1:{model.server_port}/v1/", model="", key=secret,
                       devices=True, projects=False, window=32768, max_tokens=2048, effort="high")
        self.assertEqual(action("models", profile=profile)["models"], ["demo-model"])
        self.assertEqual(calls[-1][:2], ("/v1/models", "Bearer " + secret))
        profile["model"] = "demo-model"
        self.assertTrue(action("probe", profile=profile)["tools"])
        self.assertFalse(action("settings")["profiles"])
        saved = action("save", profile=profile)
        action("save", 400, profile=profile)  # stale form
        revision = saved["revision"]
        profile.update(id=saved["active"], key="")
        self.assertTrue(saved["profiles"][0]["has_key"])
        self.assertEqual(saved["profiles"][0]["url"], profile["url"]+"chat/completions")
        if os.name != "nt":
            self.assertEqual((node.state / "ai/settings.json").stat().st_mode & 0o077, 0)
        action("probe", 400, profile={**profile, "url": profile["url"]+"other"})
        action("save", 400, profile={**profile, "max_tokens": 32768})
        self.assertEqual(len(calls), 2)
        sid = action("start", text="first turn")["id"]
        for _ in range(100):
            data = action("get", session=sid)
            if data["state"] == "Completed":
                break
            time.sleep(.05)
        self.assertEqual(data["state"], "Completed", data)
        path, auth, body = calls[-1]
        self.assertEqual((path, auth), ("/v1/chat/completions", "Bearer " + secret))
        self.assertEqual((body["model"], body["max_tokens"], body["reasoning_effort"]), ("demo-model", 2048, "high"))
        tools = [t["function"]["name"] for t in body["tools"]]
        self.assertIn("list_devices", tools)
        self.assertNotIn("list_projects", tools)
        node.reap()
        csrf = boot()
        self.assertEqual(action("settings"), saved)
        self.assertTrue(action("probe", profile=profile)["tools"])
        self.assertEqual(calls[-1][1], "Bearer " + secret)
        self.assertNotIn("first turn", json.dumps(calls[-1]))
        other = action("save", profile={**profile, "id": "", "model": "other"})
        revision = other["revision"]
        self.assertEqual(len(other["profiles"]), 2)
        action("start", 400, session=sid, text="do not forward history")
        revision = action("delete", id=other["active"])["revision"]
        revision = action("save", profile={**profile, "clear_key": True})["revision"]
        action("models", profile=profile)
        self.assertIsNone(calls[-1][1])
        self.assertFalse(action("delete", id=profile["id"])["profiles"])

    def test_panel_round_trip(self):
        calls = []

        class Model(BaseHTTPRequestHandler):
            def do_POST(self):
                calls.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                if len(calls) == 1:
                    delta = {"role": "assistant", "tool_calls": [{
                        "index": 0, "id": "device-query", "type": "function",
                        "function": {"name": "list_devices", "arguments": "{}"}}]}
                    reason = "tool_calls"
                elif len(calls) in (2, 5):
                    delta = {"role": "assistant", "content": "历史输出" * 3500}
                    reason = "stop"
                elif len(calls) == 3:
                    delta = {"role": "assistant", "content": "此前已查询设备"}
                    reason = "stop"
                elif len(calls) == 6:
                    delta = {"role": "assistant", "content": ""}
                    reason = "stop"
                elif len(calls) == 7:
                    # A truncated response must not trigger an operation.
                    delta = {"role": "assistant", "tool_calls": [{
                        "index": 0, "type": "function", "id": "partial",
                        "function": {"name": "list_devices", "arguments": "{"}}]}
                    reason = "length"
                else:
                    delta = {"role": "assistant", "content": "查询完成"}
                    reason = "stop"
                data = {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
                self.wfile.write(f"data: {json.dumps(data)}\n\ndata: [DONE]\n\n".encode())

        model = ThreadingHTTPServer(("127.0.0.1", 0), Model)
        self.addCleanup(model.server_close)
        self.addCleanup(model.shutdown)
        threading.Thread(target=model.serve_forever, daemon=True).start()
        node = NodeFixture()
        node.prepare(self.addCleanup)
        (node.state / "updates/current.json").write_text(
            json.dumps({"slot": node.slot, "version": "1.2.3"}), encoding="utf-8")
        settings = dict(WEVIA_AI_URL=f"http://127.0.0.1:{model.server_port}/chat/completions",
                   WEVIA_AI_MODEL="synthetic", WEVIA_AI_KEY_FILE="", WEVIA_AI_READS="1",
                   WEVIA_AI_WINDOW="32768", NO_PROXY="127.0.0.1")
        node.start(**settings)
        panel = json.loads(node.await_get("/api/nodes", 200))
        self.assertTrue(panel["ai_runtime"])

        def action(op, **args):
            status, result = node.action(dict(action="weviar-ai", op=op, **args), panel["csrf"])
            self.assertEqual(status, 200, result)
            return result

        def wait(state="Completed"):
            for _ in range(150):
                result = action("get", session=session)
                if result["state"] in ("Paused", "Failed", "Completed"):
                    break
                time.sleep(.05)
            self.assertEqual(result["state"], state, result["error"])
            return result

        session = action("start", text="列出设备")["id"]
        result = wait()
        self.assertTrue(result["events"][-1]["text"].startswith("历史输出"))
        self.assertEqual(len(calls), 2)
        self.assertNotIn("call_capability", [t["function"]["name"] for t in calls[0]["tools"]])
        self.assertEqual(calls[1]["messages"][-1]["tool_call_id"], "device-query")
        self.assertNotIn("error", json.loads(calls[1]["messages"][-1]["content"]))
        self.assertEqual(action("list")["sessions"][0]["id"], session)
        action("start", session=session, text="继续，但不要启动任何程序")
        result = wait()
        self.assertEqual(len(calls), 4)
        self.assertNotIn("tools", calls[2])
        prompt = json.dumps(calls[3]["messages"], ensure_ascii=False)
        self.assertIn("此前已查询设备", prompt)
        self.assertIn("不要启动任何程序", prompt)
        self.assertNotIn("历史输出" * 100, prompt)
        self.assertTrue(any("历史输出" * 100 in row["text"] for row in result["events"]))
        action("start", session=session, text="补充分析")
        wait()
        action("start", session=session, text="仅总结")
        result = wait("Paused")
        self.assertTrue(any("摘要未生效" in e["text"] for e in result["events"]))
        self.assertEqual(len(calls), 7)
        node.reap()
        node.start(**settings)
        panel = json.loads(node.await_get("/api/nodes", 200))
        wait("Paused")
        action("resume", session=session)
        result = wait()
        self.assertEqual(len(calls), 8)
        self.assertEqual(calls[-1]["messages"][-1]["content"], "仅总结")
        self.assertEqual(sum(e["kind"] == "tool" for e in result["events"]), 1)
