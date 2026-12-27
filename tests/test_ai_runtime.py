"""Exercise a real panel turn without a provider account or any real peers."""
import json
import os
import unittest

from tests import wait_for
from tests.test_native_http import FixtureHandler, NodeFixture


def wait_for_turn(action, session, state="Completed", *, seconds=20, interval=.1):
    row = wait_for(lambda: action("get", session=session),
                   lambda r: r["state"] in (state, "Paused", "Failed", "Completed"),
                   seconds=seconds, interval=interval, what=f"session {session}: {state}")
    if row["state"] != state:
        raise AssertionError(f"expected {state}, got {row!r}")
    return row


class ModelGateway(FixtureHandler):
    def stream_headers(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

    def send_delta(self, delta, reason=None, usage=None):
        if reason is None:
            reason = "tool_calls" if "tool_calls" in delta else "stop"
        packet = {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
        if usage is not None:
            packet["usage"] = usage
        self.wfile.write(f"data: {json.dumps(packet)}\n\ndata: [DONE]\n\n".encode())


class AiNode(NodeFixture):
    def __init__(self, test, **settings):
        self.prepare(test.addCleanup)
        self.activate()
        self.env = dict(WEVIA_AI_URL="", WEVIA_AI_MODEL="", WEVIA_AI_KEY_FILE="", WEVIA_AI_READS="")
        self.env.update(settings)

    def boot(self):
        self.start(**self.env)
        panel = json.loads(self.await_get("/api/nodes", 200))
        self.csrf = panel["csrf"]
        return panel


class AiPanel(unittest.TestCase):
    def test_first_run_profiles_probe_and_key_isolation(self):
        calls = []
        secret = "synthetic-key-only"

        class Gateway(ModelGateway):
            def do_GET(self):
                calls.append((self.path, self.headers.get("Authorization"), {}))
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b'{"data":[{"id":"demo-model"}]}')

            def do_POST(self):
                data = json.loads(self.read_body())
                calls.append((self.path, self.headers.get("Authorization"), data))
                self.stream_headers()
                if data["tools"][0]["function"]["name"] == "connection_check":
                    delta = {"tool_calls": [{"index": 0, "id": "probe", "type": "function",
                              "function": {"name": "connection_check", "arguments": "{}"}}]}
                else:
                    delta = {"content": "ready"}
                self.send_delta(delta)

        model = Gateway.serve(self)
        node = AiNode(self, NO_PROXY="127.0.0.1")
        node.boot()
        revision = ""

        def action(op, expected=200, **args):
            status, result = node.action(dict(action="weviar-ai", op=op, revision=revision, **args), node.csrf)
            self.assertNotIn(secret, json.dumps(result))
            self.assertEqual(status, expected, result)
            return result

        self.assertFalse(action("settings")["profiles"])
        profile = dict(url=model + "/v1/", model="", key=secret,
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
        wait_for_turn(action, sid, seconds=5, interval=.05)
        path, auth, body = calls[-1]
        self.assertEqual((path, auth), ("/v1/chat/completions", "Bearer " + secret))
        self.assertEqual((body["model"], body["max_tokens"], body["reasoning_effort"]), ("demo-model", 2048, "high"))
        tools = [t["function"]["name"] for t in body["tools"]]
        self.assertIn("list_devices", tools)
        self.assertNotIn("list_projects", tools)
        node.reap()
        node.boot()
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

        class Model(ModelGateway):
            def do_POST(self):
                calls.append(json.loads(self.read_body()))
                self.stream_headers()
                if len(calls) == 1:
                    delta = {"role": "assistant", "tool_calls": [{
                        "index": 0, "id": "device-query", "type": "function",
                        "function": {"name": "list_devices", "arguments": "{}"}}]}
                elif len(calls) in (2, 5):
                    delta = {"role": "assistant", "content": "历史输出" * 3500}
                elif len(calls) == 3:
                    delta = {"role": "assistant", "content": "此前已查询设备"}
                elif len(calls) == 6:
                    delta = {"role": "assistant", "content": ""}
                elif len(calls) == 7:
                    # A truncated response must not trigger an operation.
                    delta = {"role": "assistant", "tool_calls": [{
                        "index": 0, "type": "function", "id": "partial",
                        "function": {"name": "list_devices", "arguments": "{"}}]}
                    return self.send_delta(delta, "length")
                else:
                    delta = {"role": "assistant", "content": "查询完成"}
                self.send_delta(delta)

        model = Model.serve(self)
        node = AiNode(self, WEVIA_AI_URL=model + "/chat/completions", WEVIA_AI_MODEL="synthetic",
                      WEVIA_AI_READS="1", WEVIA_AI_WINDOW="12000", NO_PROXY="127.0.0.1")
        panel = node.boot()
        self.assertTrue(panel["ai_runtime"])

        def action(op, **args):
            status, result = node.action(dict(action="weviar-ai", op=op, **args), node.csrf)
            self.assertEqual(status, 200, result)
            return result

        def wait(state="Completed"):
            return wait_for_turn(action, session, state, seconds=7.5, interval=.05)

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
        node.boot()
        wait("Paused")
        action("resume", session=session)
        result = wait()
        self.assertEqual(len(calls), 8)
        self.assertEqual(calls[-1]["messages"][-1]["content"], "仅总结")
        self.assertEqual(sum(e["kind"] == "tool" for e in result["events"]), 1)
