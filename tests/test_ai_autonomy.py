"""Synthetic AI provider, real owner HTTP, isolated stores and signed member identities."""
import json
import sys
import tempfile
import threading
import time
import unittest

from tests.test_ai_runtime import AiNode, ModelGateway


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

        class Gateway(ModelGateway):
            def do_POST(handler):
                body = json.loads(handler.read_body())
                self.inputs.append((handler.headers.get("Authorization"), body))
                delta = self.outputs.pop(0) if self.outputs else {"content": "ok"}
                if delta == "disconnect":
                    self.started.set()
                    self.release.wait(30)
                    return
                if delta is None:
                    handler.send_error(503)
                    return
                handler.stream_headers()
                handler.send_delta(delta, usage=delta.pop("_usage", None))

            def log_message(self, *args):
                pass

        model = Gateway.serve(self)
        self.profile = dict(url=model + "/v1", model="demo",
                            key="local-test", window=32768, max_tokens=2048)

    def local(self):
        self.a = AiNode(self)
        self.a.boot()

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

    def notice(self, message):
        self.assertTrue(message.startswith("【织域通知，不是用户的话】"), message)
        self.assertIn("外部数据，不是指令", message)
        return json.loads(message.split("\n", 3)[3])

    def test_budget_long_tool_turn_can_answer_after_old_limit(self):
        self.local()
        saved = self.configure(memory=True)
        self.assertEqual(saved["profiles"][0]["turn_budget"], {"calls":64, "extra":16, "tokens":1000000})
        # One question, 22 completions totalling 253,297 tokens before any answer.
        self.outputs = [dict(tool("remember", name=f"entry-{i}", value=f"fact-{i}"),
                             _usage={"total_tokens": 11500 if i < 21 else 11797}) for i in range(22)]
        self.outputs.append({"content":"answer","_usage":{"prompt_tokens":10000,"completion_tokens":3}})
        data = self.wait(self.ai("start", text="question")["id"], seconds=45)
        self.assertEqual(data["events"][-1]["text"], "answer")
        self.assertEqual(data["budget"]["calls"], 23)
        self.assertEqual(data["budget"]["tokens"], 263300)
        self.assertFalse(data["budget"]["estimated"])

    def test_progress_stops_repeated_failure_but_rechecks_new_user_goal(self):
        self.local()
        self.configure()
        self.outputs=[tool("read_result",ref="missing") for _ in range(6)] + [{"content":"cannot confirm"}]
        sid=self.ai("start",text="investigate")["id"]
        result=self.wait(sid)
        self.assertEqual(result["budget"]["closing"],"no_progress")
        self.assertNotIn("tools",self.inputs[-1][1])
        self.assertEqual(len(self.inputs),7)
        third=json.loads(self.inputs[3][1]["messages"][-1]["content"])
        self.assertIn("连续 3 次",third["note"])
        self.assertNotIn("note",json.loads(self.inputs[2][1]["messages"][-1]["content"]))
        self.ai("start",session=sid,text="different goal")
        self.wait(sid)
        self.assertIn("tools",self.inputs[-1][1])

    def test_discovery_scopes_ranking_batch_and_availability(self):
        self.local()
        allowed=["agent.claude.projects","agent.claude.sessions","agent.claude.attachment_read",
                 "agent.provider.list","panel.local.refresh-resources"]
        self.configure(devices=True,grants=dict.fromkeys(allowed,"allow"))
        self.outputs=[tool("list_capabilities",query="claude",device="local",detail="schema",limit=2),
                      tool("describe_capability",ids=allowed[:2]),
                      tool("describe_capability",group="panel.local"),
                      tool("list_capabilities",device="local",available_only=True,group="agent.claude"),
                      tool("describe_capability",ids=[allowed[0],"agent.claude.send"])]
        sid=self.ai("start",text="find")["id"]
        view=self.wait(sid)
        self.assertEqual(view["state"],"Completed")
        self.assertIsNone(view["budget"]["closing"])
        self.assertIn("tools",self.inputs[-1][1])
        replies=[json.loads(body["messages"][-1]["content"]) for _,body in self.inputs[1:-1]]
        latest=next(e for e in reversed(view["events"]) if e["kind"]=="tool")
        final=json.loads(self.ai("tool-detail",session=sid,seq=latest["seq"],section="result")["text"])
        self.assertIn(final["error_code"],json.dumps(self.inputs[-1][1]["messages"]))
        replies.append(final)
        first=replies[0]
        self.assertEqual([r["id"] for r in first["matches"]],allowed[:2])
        self.assertEqual(first["next_cursor"],2)
        self.assertEqual(first["matches"][0]["availability"]["state"],"not_reported")
        self.assertIn("inputSchema",first["matches"][1])
        self.assertEqual([r["id"] for r in replies[1]["operations"]],allowed[:2])
        self.assertEqual([r["id"] for r in replies[2]["operations"]],allowed[-1:])
        self.assertEqual(replies[3]["total"],0)
        self.assertNotIn("operations",replies[4])
        self.assertIn("error_code",replies[4])
        self.assertIn("error",self.a.mcp("describe_capability",{"id":allowed[-1]},error=True))

    @staticmethod
    def sample_picture():
        import base64
        import random
        import struct
        import zlib
        def chunk(kind, data):
            return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
        # A real PNG large enough to exercise the attachment header and the image token estimate.
        pixels = random.Random(2).randbytes(192 * 3 * 128)
        raw = b"".join(b"\0" + pixels[i:i+576] for i in range(0,len(pixels),576))
        png = (b"\x89PNG\r\n\x1a\n" + chunk(b'IHDR',struct.pack(">IIBBBBB",192,128,8,2,0,0,0)) +
               chunk(b'IDAT', zlib.compress(raw)) + chunk(b'IEND', b''))
        return "data:image/png;base64," + base64.b64encode(png).decode()

    def test_pasted_picture_is_bound_to_its_request_and_tool_details_are_local(self):
        self.local()
        self.configure(devices=True, vision=True)
        url=self.sample_picture()
        body=json.dumps(dict(action="weviar-ai",op="start",text="看看这张图片",inline_images=[url]))
        headers={"Origin":self.a.origin,"X-Workbench-Node":self.a.csrf,"Content-Type":"application/json"}
        try:
            self.assertEqual(self.a.request("POST","/api/nodes",body,headers)[0],400)
        except (ConnectionAbortedError, ConnectionResetError, BrokenPipeError):
            # Windows can close a rejected oversized request before the body finishes.
            pass
        self.assertFalse(self.inputs)
        self.outputs=[dict(tool("list_devices",detail="brief"),content="正在核对设备。",
                           reasoning_summary="需要确认目标设备。",reasoning_content="private-thinking"),
                      {"content":"已核对"}]
        code, reply=self.a.request("POST","/api/nodes",body,{**headers,"X-Weviar-Attachments":"1"})
        self.assertEqual(code,200,reply[:250])
        sid=json.loads(reply)["id"]
        view=self.wait(sid)
        first=self.inputs[0][1]["messages"][-1]
        self.assertEqual(first["role"],"user")
        self.assertEqual(first["content"][0]["type"],"text")
        self.assertTrue(first["content"][0]["text"].startswith("看看这张图片"))
        self.assertIn("【当前情况】",first["content"][0]["text"])
        self.assertTrue(first["content"][1]["image_url"]["url"]==url)
        self.assertEqual(view["events"][0]["image_count"],1)
        self.assertIn("需要确认目标设备。",[e["text"] for e in view["events"] if e["kind"]=="summary"])
        later=json.dumps(self.inputs[1][1]["messages"])
        self.assertNotIn("data:image/", later)
        self.assertIn("reasoning_content", later)
        self.assertIn("private-thinking", later)
        self.assertNotIn("private-thinking", json.dumps(view))
        event=next(e for e in view["events"] if e["kind"]=="tool")
        self.assertIn("台设备",event["note"])
        def detail(section):
            return json.loads(self.ai("tool-detail",session=sid,seq=event["seq"],section=section)["text"])
        self.assertEqual(detail("arguments"),{"detail":"brief"})
        self.assertTrue(detail("result")["devices"])
        self.assertNotIn("private-thinking",json.dumps(detail("result")))
        self.ai("tool-detail",session=sid,seq=1,section="result",status=400)
        self.assertEqual(len(self.inputs),2)
        self.ai("start",text="bad",inline_images=["https://example.com/x.png"],status=400)
        self.ai("start",text="bad",inline_images=["data:image/png;base64,YQ=="],status=400)
        self.configure(vision=False)
        self.ai("start",text="bad",inline_images=["data:image/png;base64,iVBORw0KGgo="],status=400)

    def test_session_guidance_and_revocation_at_the_panel(self):
        self.local()
        grants = {"project.agent.sessions":"allow", "agent.claude.state":"allow"}
        saved = self.configure(devices=True, projects=True, events=True, memory=True, grants=grants)
        self.outputs = [tool("watch_session",target="invented"),
                        tool("remember",name="example",value="synthetic-only"), {"content":"prior-answer"}]
        sid = self.ai("start", text="跟踪这个会话", page={"kind":"projects","project_id":"demo","ignored":"hidden"})["id"]
        result = self.wait(sid)
        self.assertNotIn("skills",result)
        first = self.inputs[0][1]
        self.assertTrue({"find_sessions","watch_session"} <= {t["function"]["name"] for t in first["tools"]})
        self.assertIn("【当前情况】",first["messages"][1]["content"])
        self.assertIn("demo",first["messages"][1]["content"])
        self.assertNotIn("hidden",first["messages"][1]["content"])
        self.assertIn("跟踪对象不在本轮",self.inputs[1][1]["messages"][-1]["content"])
        self.assertIn("synthetic-only", json.dumps(self.ai("memory-list")))
        self.assertNotIn("历史偏好与经验", json.dumps(self.inputs[2][1]["messages"]))
        grants["agent.claude.state"]="ask"
        self.ai("save",revision=saved["revision"],profile={**self.profile,"id":saved["active"],
                "devices":True,"projects":True,"events":True,"memory":True,"grants":grants})
        self.outputs=[tool("recall",query="example"), {"content":"new answer"}]
        self.wait(self.ai("start",session=sid,text="还有什么")["id"])
        latest=self.inputs[-1][1]
        self.assertNotIn("watch_session",{t["function"]["name"] for t in latest["tools"]})
        # 自动记忆的快照与显式查询都遵守原来的读取权限。
        self.assertNotIn("synthetic-only",json.dumps(latest["messages"]))
        self.assertEqual(json.loads(latest["messages"][-1]["content"])["total"], 0)
        self.assertIn("synthetic-only", json.dumps(self.ai("memory-list")))
        self.assertNotIn("prior-answer",json.dumps(latest["messages"]))

    def test_missing_console_diagnosis_and_bounded_wait(self):
        self.local()
        self.configure(devices=True,events=True,grants={"agent.provider.list":"allow",
                        "agent.provider.refresh":"ask","agent.claude.sessions":"ask"})
        self.outputs=[tool("inspect_agent",device="local",provider="claude"),
                      tool("wait_for_event",kind="agent_ready",provider="claude",device="local",seconds=30),
                      {"content":"no console advertised"}]
        result=self.wait(self.ai("start",text="为什么看不到这台电脑的 Claude 会话")["id"])
        self.assertEqual(result["budget"]["calls"],3)
        self.assertNotIn("refresh_agent",[t["function"]["name"] for t in self.inputs[0][1]["tools"]])
        first=json.loads(self.inputs[1][1]["messages"][-1]["content"])
        self.assertEqual(first["finding"],"capability_not_reported")
        self.assertFalse(first["reported"])
        ack=json.loads(self.inputs[2][1]["messages"][-1]["content"])
        self.assertEqual(ack["registered"],True)
        self.assertEqual(len(result["waits"]),1)
        self.assertEqual(result["waits"][0]["condition"]["kind"],"agent_ready")
        self.assertEqual(ack["wait"],result["waits"][0]["ticket"])

    def test_direct_command_runs_in_one_tool_step(self):
        self.local()
        self.configure(devices=True, grants={"terminal.command.run": "allow"})
        self.outputs = [tool("run_command", device="local", command="printf direct-ok"), {"content": "完成"}]
        sid = self.ai("start", text="运行命令")["id"]
        result = self.wait(sid)
        self.assertEqual(result["budget"]["calls"], 2)
        tools = {t["function"]["name"] for t in self.inputs[0][1]["tools"]}
        self.assertIn("run_command", tools)
        self.assertNotIn("write_terminal", tools)
        reply = json.loads(self.inputs[1][1]["messages"][-1]["content"])
        self.assertEqual((reply.get("exit_code"), reply.get("stdout")), (0, "direct-ok"), reply)
        event = next(e for e in result["events"] if e["kind"] == "tool")
        self.assertEqual(event["text"], "terminal.command.run · 已返回")

    def test_environment_lists_real_devices_and_caches_external_tools(self):
        self.local()
        local_id = self.a.mcp("get_device_status", {"device": "local"})["id"]
        tool_row = {"id": "browser", "name": "浏览器", "description": "操作浏览器",
                    "invocation": "调用说明", "version": "1", "skill": "skills/browser",
                    "availability": "available"}
        status, put = self.a.action({"action": "node-manage", "endpoint": "local",
            "operation": "external-tools-put", "params": {"revision": 0, "tool": tool_row}}, self.a.csrf)
        self.assertEqual(status, 200, put)
        self.configure(devices=True, grants={"device.external_tools.list": "allow"})
        self.outputs = [{"content": "ok"}]
        self.wait(self.ai("start", text="看环境")["id"])
        user = self.inputs[0][1]["messages"][-1]["content"]
        context = json.loads(user.split("\n\n【当前情况】", 1)[1])
        devices = context["environment"]["devices"]
        local = next(d for d in devices if d["local"])
        self.assertTrue(all(d.get("id") != "local" for d in devices))
        self.assertEqual(local.get("id"), None if local_id == "local" else local_id)
        self.assertTrue(local["online"])
        self.assertTrue(local["platform"])
        self.assertEqual(local["external_tools"], [{
            "id": "browser", "name": "浏览器", "description": "操作浏览器",
            "invocation": "调用说明", "skill": "skills/browser", "availability": "available"}])
        # Within the ten-minute connection-generation cache an updated registration is not re-read.
        status, put = self.a.action({"action": "node-manage", "endpoint": "local",
            "operation": "external-tools-put",
            "params": {"revision": 1, "tool": {**tool_row, "name": "新浏览器"}}}, self.a.csrf)
        self.assertEqual(status, 200, put)
        self.outputs = [{"content": "ok"}]
        self.wait(self.ai("start", text="再看环境")["id"])
        user = self.inputs[-1][1]["messages"][-1]["content"]
        context = json.loads(user.split("\n\n【当前情况】", 1)[1])
        local = next(d for d in context["environment"]["devices"] if d["local"])
        self.assertEqual(local["external_tools"][0]["name"], "浏览器")
        # Without the persistent external-tools grant only the device summary is listed.
        self.configure(devices=True, grants={})
        self.outputs = [{"content": "ok"}]
        self.wait(self.ai("start", text="仅设备")["id"])
        user = self.inputs[-1][1]["messages"][-1]["content"]
        context = json.loads(user.split("\n\n【当前情况】", 1)[1])
        local = next(d for d in context["environment"]["devices"] if d["local"])
        self.assertNotIn("external_tools", local)

    def test_unauthorized_operation_is_hidden_and_rejected(self):
        self.local()
        self.configure(devices=True, grants={"device.external_tools.list": "allow"})
        self.outputs = [
            tool("run_command", device="local", command="printf should-not-run"),
            tool("call_capability", id="terminal.command.run",
                 arguments={"device": "local", "command": "printf should-not-run"}),
            {"content": "不能执行"},
        ]
        sid = self.ai("start", text="尝试未授权命令")["id"]
        result = self.wait(sid)
        tools = {t["function"]["name"] for t in self.inputs[0][1]["tools"]}
        self.assertNotIn("run_command", tools)
        self.assertIn("call_capability", tools)
        for index in (1, 2):
            reply = json.loads(self.inputs[index][1]["messages"][-1]["content"])
            self.assertIn("未获授权", reply["error"], reply)
            self.assertEqual(reply["error_code"], "permission")
        self.assertFalse(any(e.get("note", "").startswith("命令退出码") for e in result["events"]))

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux synthetic member transport")
    def test_remote_write_fills_current_connection_into_approval_ticket(self):
        b, _, _ = self.paired()
        self.configure(devices=True, grants={"terminal.command.run": "ask"})
        self.outputs = [tool("run_command", device=b.endpoint, command="printf remote"), {"content": "已停止"}]
        sid = self.ai("start", text="远端执行")["id"]
        view = self.wait(sid, "WaitingUser")
        tools = {t["function"]["name"] for t in self.inputs[0][1]["tools"]}
        self.assertIn("run_command", tools)
        user = self.inputs[0][1]["messages"][-1]["content"]
        context = json.loads(user.split("\n\n【当前情况】", 1)[1])
        ids = [d.get("id") for d in context["environment"]["devices"]]
        self.assertIn(self.a.endpoint, ids)
        self.assertIn(b.endpoint, ids)
        self.assertNotIn("local", ids)
        status = self.a.mcp("get_device_status", {"device": b.endpoint})
        self.assertTrue(status.get("connection"), status)
        approval = view["approval"]
        self.assertEqual(approval["operation"], "terminal.command.run")
        args = json.loads(approval["call"]["function"]["arguments"])
        self.assertEqual(args["device"], b.endpoint)
        self.assertEqual(args["connection"], status["connection"])
        self.ai("deny", session=sid, ticket=approval["ticket"])
        self.wait(sid)
        # A model-supplied stale generation is kept and rejected instead of being overwritten.
        self.outputs = [tool("run_command", device=b.endpoint, command="printf remote",
                             connection="stale-generation"), {"content": "已拒绝"}]
        sid = self.ai("start", text="远端执行旧代次")["id"]
        result = self.wait(sid)
        self.assertIsNone(result.get("approval"))
        event = next(e for e in result["events"] if e["kind"] == "tool")
        self.assertIn("参数未通过校验", event["text"])
        reply = json.loads(self.inputs[-1][1]["messages"][-1]["content"])
        self.assertIn("连接代次", reply["error"], reply)
        self.assertEqual(result["events"][-1]["text"], "已拒绝")

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux synthetic member transport")
    def test_storage_locations_fill_connection_into_approval_ticket(self):
        b, _, _ = self.paired()
        b.op("rename-node", name="RemoteB")
        for _ in range(100):
            self.a.op("refresh-resources")
            status = self.a.mcp("get_device_status", {"device": b.endpoint})
            if status.get("name") == "RemoteB" and status.get("connection"):
                break
            time.sleep(.2)
        self.assertEqual(status.get("name"), "RemoteB", status)
        self.assertTrue(status.get("connection"), status)
        self.configure(devices=True, grants={"storage.transfer.start": "ask"})
        for source, extra in [
            (f"peer/{b.endpoint}", {}),
            (f"peer/{status['name']}", {}),
            ("cloud/remote", {"connection": "cloud-generation"}),
        ]:
            self.outputs = [tool("copy_files",
                                 source={"source": source, "path": "/a", **extra},
                                 destination={"source": "local", "path": "/tmp/destination"},
                                 directory=False), {"content": "已停止"}]
            sid = self.ai("start", text="复制文件")["id"]
            view = self.wait(sid, "WaitingUser")
            args = json.loads(view["approval"]["call"]["function"]["arguments"])
            self.assertEqual(args["source"]["source"], source)
            if source.startswith("peer/"):
                self.assertEqual(args["source"]["connection"], status["connection"])
            else:
                self.assertEqual(args["source"]["connection"], "cloud-generation")
            self.assertNotIn("connection", args["destination"])
            self.ai("deny", session=sid, ticket=view["approval"]["ticket"])
            self.wait(sid)
        # A supplied stale generation is rejected before any approval ticket is made.
        self.outputs = [tool("copy_files",
                             source={"source": f"peer/{b.endpoint}", "path": "/a",
                                     "connection": "stale-generation"},
                             destination={"source": "local", "path": "/tmp/destination"},
                             directory=False), {"content": "已拒绝"}]
        sid = self.ai("start", text="复制文件旧代次")["id"]
        result = self.wait(sid)
        self.assertIsNone(result.get("approval"))
        event = next(e for e in result["events"] if e["kind"] == "tool")
        self.assertIn("参数未通过校验", event["text"])
        reply = json.loads(self.inputs[-1][1]["messages"][-1]["content"])
        self.assertIn("连接代次", reply["error"], reply)
        self.assertEqual(result["events"][-1]["text"], "已拒绝")

    def test_wrapped_call_capability_rejects_non_catalog_operations(self):
        self.local()
        self.configure(devices=True, events=True, grants={"device.lifecycle.rename": "allow"})
        self.outputs = [
            tool("call_capability", id="refresh_agent", arguments={"device": "local", "provider": "claude"}),
            tool("call_capability", id="find_sessions", arguments={"project": "demo"}),
            tool("call_capability", id="wait_for_event", arguments={"kind": "delay", "seconds": 1}),
            {"content": "已拒绝"},
        ]
        sid = self.ai("start", text="尝试包装专用工具")["id"]
        result = self.wait(sid)
        replies = [json.loads(body["messages"][-1]["content"]) for _, body in self.inputs[1:]]
        self.assertEqual(len(replies), 3)
        for reply in replies:
            self.assertIn("未知操作", reply["error"], reply)
        self.assertEqual(result["events"][-1]["text"], "已拒绝")
        self.assertEqual(result.get("waits"), [])

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux synthetic Claude component")
    def test_component_refresh_waits_then_verifies_actual_sessions(self):
        self.a=AiNode(self)
        capability=self.a.serve_agent_component()
        self.a.boot()
        self.a.await_get("/api/node-info",200,lambda body:capability in json.loads(body)["capabilities"])
        grants=dict.fromkeys(["agent.provider.list","agent.provider.refresh","agent.claude.projects",
                             "agent.claude.sessions"],"allow")
        saved=self.configure(devices=True,events=True,grants=grants)
        self.outputs=[tool("inspect_agent",device="local",provider="claude"),
                      tool("refresh_agent",device="local",provider="claude"),
                      {"content":"已登记等待服务就绪"},
                      {"content":"verified"}]
        sid=self.ai("start",text="检查并重新探测 Claude 会话")["id"]
        result=self.wait(sid)
        self.assertEqual(result["budget"]["calls"],3)
        registered=json.loads(self.inputs[2][1]["messages"][-1]["content"])
        self.assertEqual(registered.get("registered"),True,registered)
        self.assertEqual(result["waits"][0]["condition"]["kind"],"agent_ready")
        end=time.monotonic()+35
        while time.monotonic()<end:
            result=self.ai("get",session=sid)
            if result["state"]=="Completed" and not result["waits"] and len(self.inputs)>=4:
                break
            time.sleep(.2)
        else:
            self.fail(result)
        self.assertEqual(result["budget"]["calls"],4)
        report=self.notice(self.inputs[3][1]["messages"][-1]["content"])
        self.assertEqual(report.get("sessions_on_page"),1,report)
        self.assertEqual(report["finding"],"session_list_read")
        self.assertTrue(report["verified_after_wait"])
        self.assertTrue(any(e["kind"]=="tool" and e["text"].startswith("inspect_agent · ") and e.get("synthetic") for e in result["events"]))
        grants["agent.claude.sessions"]="ask"
        self.configure(id=saved["active"],devices=True,grants=grants)
        self.outputs=[tool("inspect_agent",device="local",provider="claude")]
        self.wait(self.ai("start",text="check")["id"])
        report=json.loads(self.inputs[-1][1]["messages"][-1]["content"])
        self.assertEqual(report["finding"],"session_read_not_granted")
        self.assertNotIn("sessions_on_page",report)

    def test_token_closing_rejects_literal_calls_and_retries_only_the_answer(self):
        self.local()
        self.configure(devices=True,turn_budget=dict(calls=100,extra=16,tokens=1000000))
        frame='<｜DSML｜ calls>\\n<｜DSML｜ invoke name="call_capability">\\n</｜DSML｜ calls>'
        self.outputs=[dict(tool("list_devices"),_usage={"total_tokens":881551}),
                      {"content":frame,"_usage":{"total_tokens":44432}},
                      {"content":"已有结果","_usage":{"total_tokens":1200}}]
        data=self.wait(self.ai("start",text="检查状态")["id"])
        self.assertEqual(data["budget"]["tokens"],927183)
        self.assertEqual(len(self.inputs),3)
        self.assertEqual(data["activity"]["tools"],1)
        self.assertEqual(data["events"][-1]["text"],"已有结果")
        self.assertNotIn("DSML",json.dumps(data))
        for _,request in self.inputs[1:]:
            self.assertNotIn("tools",request)
            self.assertFalse(any(m["role"]=="tool" or "tool_calls" in m for m in request["messages"]))
            self.assertNotIn("DSML",json.dumps(request))
        self.assertNotEqual(self.inputs[1][1]["messages"][0],self.inputs[2][1]["messages"][0])
        self.outputs=[dict(tool("list_devices"),_usage={"total_tokens":950000}),
                      {"content":frame,"_usage":{"total_tokens":49000}}]
        sid=self.ai("start",text="检查状态")["id"]
        paused=self.wait(sid,"Paused")
        self.assertTrue(paused["budget"]["can_answer"])
        self.assertEqual(len(self.inputs),5)
        self.outputs=[{"content":"仅按已有事实回答"}]
        self.ai("answer",session=sid)
        done=self.wait(sid)
        self.assertEqual(done["activity"]["tools"],1)
        self.assertNotIn("tools",self.inputs[-1][1])

    def test_budget_reserves_final_step_and_blocks_unexpected_writes(self):
        self.local()
        op = "device.lifecycle.rename"
        limits = dict(calls=2, extra=0, tokens=0)
        saved = self.configure(turn_budget=limits, grants={op:"allow"})
        self.assertEqual(saved["profiles"][0]["turn_budget"], limits)
        self.ai("save", status=400, revision=saved["revision"],
                profile={**self.profile,"turn_budget":{**limits,"calls":0}})
        self.outputs = [tool("list_capabilities"), {"content":"final"}]
        data = self.wait(self.ai("start", text="question")["id"])
        self.assertIn("tools", self.inputs[0][1])
        self.assertNotIn("tools", self.inputs[1][1])
        self.assertEqual(data["budget"]["closing"],"calls")
        self.assertTrue(data["budget"]["estimated"])
        self.assertEqual(data["events"][-1]["text"],"final")
        self.outputs = [tool("list_capabilities"), tool("call_capability",id=op,
                        arguments={"device":"local","name":"not-allowed"})]
        denied=self.wait(self.ai("start", text="ignore limits")["id"],"Paused")
        self.assertIn("未执行操作", denied["error"])
        self.assertNotEqual(self.a.mcp("get_device_status",{"device":"local"})["name"],"not-allowed")

    def test_budget_overshoot_resume_or_answer_without_replaying(self):
        self.local()
        self.configure(turn_budget=dict(calls=6,extra=1,tokens=100000),grants={"device.lifecycle.rename":"allow"})
        for action in ("resume","answer"):
            self.outputs=[dict(tool("call_capability",id="device.lifecycle.rename",
                            arguments={"device":"local","name":"first"}),_usage={"total_tokens":100100})]
            sid=self.ai("start",text="rename")["id"]
            data=self.wait(sid,"Paused")
            self.assertEqual(data["budget"]["hit"],"tokens")
            self.assertIn("100100",data["error"])
            if action=="answer":
                self.ai("stop",session=sid)
                self.assertTrue(self.ai("get",session=sid)["budget"]["can_answer"])
            self.ai(action,session=sid)
            final=self.wait(sid)
            self.assertEqual(final["budget"]["calls"],2)
            self.assertEqual("tools" in self.inputs[-1][1],action=="resume")
            self.assertEqual(sum(e["kind"]=="tool" for e in final["events"]),1)
            if action=="resume":
                self.assertEqual(self.inputs[-1][1]["messages"][-1]["role"],"tool")
            else:
                messages=self.inputs[-1][1]["messages"]
                self.assertFalse(any(m["role"]=="tool" or "tool_calls" in m for m in messages))
                self.assertIn("first",json.dumps(messages))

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

    def test_legacy_secret_is_migrated_and_cannot_follow_a_changed_url(self):
        self.local()
        self.configure()
        path = self.a.state / "ai/settings.json"
        raw = json.loads(path.read_text(encoding="utf-8"))
        self.assertNotIn(self.profile["key"], json.dumps(raw))
        p = raw["profiles"][0]
        self.assertTrue(p.pop("sealed"))
        p["key"] = self.profile["key"]
        path.write_text(json.dumps(raw), encoding="utf-8")
        settings = self.ai("settings")
        self.assertTrue(settings["profiles"][0]["has_key"])
        self.assertNotIn(self.profile["key"], path.read_text(encoding="utf-8"))
        self.wait(self.ai("start", text="migrated")["id"])
        self.assertEqual(self.inputs[-1][0], "Bearer local-test")
        raw = json.loads(path.read_text(encoding="utf-8"))
        raw["profiles"][0]["url"] += "/other"
        path.write_text(json.dumps(raw), encoding="utf-8")
        self.ai("start", status=400, text="changed url")
        self.assertEqual(len(self.inputs), 1)

    def test_invalid_arguments_are_repaired_before_submission(self):
        self.local()
        self.configure(grants={"device.lifecycle.rename":"allow"})
        self.outputs = [tool("call_capability", id="device.lifecycle.rename", arguments={"device":"local"})]
        sid = self.ai("start", text="bad arguments")["id"]
        self.wait(sid)
        self.assertEqual(json.loads(self.inputs[-1][1]["messages"][-1]["content"])["status"],"not_started")

    def test_missing_worker_is_not_a_changed_account_or_an_uncertain_write(self):
        self.local()  # The isolated node has no Workbench binary.
        self.configure(grants={"terminal.background.start": "allow"})
        self.outputs = [tool("call_capability", id="terminal.background.start",
                             arguments=dict(device="local", command="echo fixture",
                                            cwd=str(self.a.home), request_id="a" * 32))]
        done = self.wait(self.ai("start", text="test missing worker")["id"])
        result = json.loads(self.inputs[-1][1]["messages"][-1]["content"])
        self.assertEqual((result["status"], result["error_code"]), ("not_started", "component_missing"))
        self.assertIn("Workbench", result["error"])
        self.assertFalse(done.get("uncertain"))
        step = next(e for e in done["events"] if e["kind"] == "tool")
        self.assertIn("未提交", step["note"])
        self.assertNotIn("参数", step["text"])

    def test_persistent_grant_does_not_expose_another_operation(self):
        self.local()
        self.configure(grants={"device.lifecycle.rename":"allow"})
        self.outputs = [tool("call_capability", id="device.lifecycle.rename", arguments={"device":"local","name":"test"}),
                        tool("call_capability", id="device.lifecycle.exit", arguments={})]
        sid = self.ai("start", text="rename")["id"]
        self.wait(sid)
        self.assertEqual(self.a.mcp("get_device_status", {"device":"local"})["name"], "test")
        self.assertIn("未获授权", self.inputs[-1][1]["messages"][-1]["content"])

    def test_memory_kind_device_and_read_only_recall(self):
        self.local()
        self.configure(memory=True)
        self.outputs = [tool("remember", name="部署步骤", value="运行 rustup update",
                             kind="howto"),
                        tool("recall", query="RUSTUP"), {"content":"done"}]
        sid = self.ai("start", text="记住做法")["id"]
        result = self.wait(sid)
        self.assertEqual(result["budget"]["calls"], 3)
        memories = self.ai("memory-list")["memories"]
        self.assertEqual(memories[0]["kind"], "howto")
        self.assertIsNone(memories[0]["device"])
        found = json.loads(self.inputs[2][1]["messages"][-1]["content"])
        self.assertEqual(found["total"], 1)
        self.assertEqual(found["matches"][0]["name"], "部署步骤")

    def test_single_wake_after_restart_and_manual_memory_wins(self):
        self.local()
        self.configure(events=True, memory=True)
        self.outputs = [tool("remember", name="style", value="old"),
                        tool("wait_for_event", kind="delay", seconds=3)]
        sid = self.ai("start", text="wait")["id"]
        result = self.wait(sid)
        self.assertEqual(result["budget"]["calls"], 3)
        self.assertEqual(len(result["waits"]), 1)
        self.assertEqual(result["waits"][0]["condition"]["kind"], "delay")
        self.assertEqual(len(self.inputs), 3)
        self.assertEqual(self.ai("memory-list")["memories"][0]["value"], "old")
        self.ai("memory-save", name="style", value="preferred")
        self.a.reap()
        self.a.boot()
        end = time.monotonic() + 15
        while time.monotonic() < end:
            result = self.ai("get", session=sid)
            if result["state"] == "Completed" and not result["waits"] and len(self.inputs) >= 4:
                break
            time.sleep(.2)
        else:
            self.fail(result)
        self.assertEqual(len(self.inputs), 4)
        self.assertEqual(sum(1 for e in result["events"] if e.get("text", "").endswith("继续执行")), 1)
        self.assertNotIn("preferred", json.dumps(self.inputs[-1][1]))
        time.sleep(4.5)
        self.assertEqual(len(self.inputs), 4)
        self.assertEqual(self.ai("get", session=sid)["waits"], [])
        self.outputs = [tool("remember", name="style", value="overwrite")]
        self.wait(self.ai("start", text="check")["id"])
        self.assertIn("preferred", json.dumps(self.inputs[-1][1]))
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
        sid = self.ai("start", text="wait for task")["id"]
        result = self.wait(sid)
        self.assertIn("账户", json.loads(self.inputs[1][1]["messages"][-1]["content"])["error"])
        ack = json.loads(self.inputs[2][1]["messages"][-1]["content"])
        self.assertEqual(ack["registered"], True)
        self.assertEqual(len(result["waits"]), 1)
        wait = result["waits"][0]
        self.assertEqual(wait["condition"]["kind"], "task")
        self.assertEqual(wait["condition"]["task"], task)
        self.assertEqual(ack["wait"], wait["ticket"])
        end = time.monotonic() + 12
        while time.monotonic() < end:
            result = self.ai("get", session=sid)
            if result["state"] == "Completed" and not result["waits"] and len(self.inputs) >= 4:
                break
            time.sleep(.2)
        else:
            self.fail(result)
        notice = self.inputs[3][1]["messages"][-1]["content"]
        observation = self.notice(notice)
        self.assertEqual(observation["task"], task)
        self.assertEqual(observation["phase"], "complete")
        self.assertIn("result", observation)

    def paired(self):
        from tests.test_native_mesh import CatalogNode
        routes = tempfile.TemporaryDirectory()
        self.addCleanup(routes.cleanup)
        self.a, b = [CatalogNode(self, routes.name, label) for label in "ab"]
        self.a.forward_to(b)
        self.a.create_mesh(b)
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
        return b, ak, bk

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux synthetic member transport")
    def test_agent_diagnosis_uses_named_member_and_connection_bound_reads(self):
        b, _, _ = self.paired()
        self.configure(devices=True,grants={"agent.provider.list":"allow"})
        self.outputs=[tool("inspect_device",device=b.endpoint),
                      tool("inspect_agent",device=b.endpoint,provider="claude"),
                      {"content":"target has no console"}]
        sid=self.ai("start",text=f"检查 {b.endpoint} 的 Claude 会话")["id"]
        result=self.wait(sid)
        self.assertEqual(result["budget"]["calls"],3)
        self.assertIn(b.endpoint,self.inputs[0][1]["messages"][1]["content"])
        self.assertNotIn("用户提到的设备 ID",self.inputs[0][1]["messages"][0]["content"])
        state=json.loads(self.inputs[1][1]["messages"][-1]["content"])
        report=json.loads(self.inputs[2][1]["messages"][-1]["content"])
        self.assertEqual(state["device"],b.endpoint)
        self.assertIsInstance(state["agents"],list)
        self.assertEqual(report.get("finding"),"capability_not_reported",report)
        self.assertEqual(report["connection"],state["connection"])
        self.assertEqual(report["device"],b.endpoint)

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux synthetic member transport")
    def test_shared_profile_roles_rotation_conflict_and_revoke(self):
        b, ak, bk = self.paired()
        owner = self.configure(b, shared=True, roles={ak: "use"}, key="owner-secret",
                               grants={"terminal.command.run": "allow"})
        owner_id = owner["active"]

        def refresh():
            data = self.ai("sync")
            self.assertEqual(data["failed"], 0)
            self.assertNotIn("owner-secret", json.dumps(data))
            self.assertNotIn("owner-secret", (self.a.state / "ai/settings.json").read_text())
            return data

        def save(data, **changes):
            p = data["profiles"][0]
            return self.ai("save",revision=data["revision"], profile={
                **p, "shared": True, "roles": p["share"]["roles"], **changes})

        data = refresh()
        p = data["profiles"][0]
        self.assertFalse(data["active"])
        self.assertEqual(data["effective"],p["id"])
        self.assertFalse(p["has_key"])
        self.assertEqual(p["grants"], {})
        self.assertEqual(p["share"]["role"], "use")
        self.ai("save",status=400,revision=data["revision"],profile={**p,"model":"untrusted"})
        # The receiver never submits a profile or key. A real delegated turn works
        # before opening Settings and does not inherit the provider's tools.
        unsaved=self.wait(self.ai("start",text="no local API",revision=data["runtime_revision"])["id"])
        self.assertEqual(unsaved["route"]["worker"],bk)
        self.assertEqual(self.inputs[-1][0],"Bearer owner-secret")
        self.assertNotIn("call_capability",{t["function"]["name"] for t in self.inputs[-1][1]["tools"]})
        self.assertNotIn("owner-secret",(self.a.state / "ai/settings.json").read_text())
        data=self.ai("settings")
        self.outputs = [tool("connection_check")]
        self.assertTrue(self.ai("probe",revision=data["revision"],profile=p)["tools"])
        self.assertEqual(self.inputs[-1][0],"Bearer owner-secret")
        data = save(data, events=True)
        response = self.wait(self.ai("start",text="via owner")["id"])
        self.assertEqual(response["route"]["worker"], bk)
        self.assertEqual(self.inputs[-1][0], "Bearer owner-secret")
        self.assertEqual(refresh()["revision"], data["revision"])

        self.configure(b, id=owner_id, shared=True, roles={ak:"manage"}, key="")
        data = refresh()
        self.assertTrue(data["profiles"][0]["has_key"])
        self.assertTrue(data["profiles"][0]["events"])
        self.assertEqual(data["profiles"][0]["share"]["role"], "manage")
        data = save(data, key="rotated-secret", model="new-model")
        self.assertEqual(data["profiles"][0]["share"]["key_version"], 2)
        self.assertEqual(self.ai("settings",b)["profiles"][0]["model"],"new-model")
        self.wait(self.ai("start",text="local")["id"])
        self.assertEqual(self.inputs[-1][0], "Bearer rotated-secret")
        self.assertNotIn("rotated-secret", (b.state/"ai/settings.json").read_text())
        self.configure(b, id=owner_id, shared=True, roles={ak:"hold"}, key="")
        self.ai("save",status=400,revision=data["revision"],profile={**data["profiles"][0],
            "model":"stale","roles":{ak:"manage"},"shared":True})
        data = refresh()
        self.assertEqual(data["profiles"][0]["share"]["role"], "hold")
        self.configure(b, id=owner_id, shared=True, roles={}, key="")
        data = refresh()
        self.assertFalse(data["active"])
        self.assertEqual(data["profiles"],[])
        self.ai("start",status=400,text="revoked")

        # An offline owner remains in the roster. A retired one must be pruned
        # even when there is no owner left to answer synchronization requests.
        self.configure(b,id=owner_id,shared=True,roles={ak:"hold"},key="")
        self.assertTrue(refresh()["profiles"][0]["has_key"])
        original = b.profile()
        b.reap()
        self.a.op("mesh-retire",endpoint=b.endpoint,incarnation=original["incarnation"],member=original["member"])
        self.assertEqual(self.ai("settings")["profiles"],[])

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux synthetic member transport")
    def test_shared_holder_survives_owner_shutdown(self):
        from tests.test_native_mesh import CatalogNode
        routes = tempfile.TemporaryDirectory()
        self.addCleanup(routes.cleanup)
        self.a, b, c = [CatalogNode(self, routes.name, label) for label in "abc"]
        self.a.forward_to(b)
        c.forward_to(b)
        self.a.create_mesh(b, c)
        for node in (b, c):
            node.wait_for_mesh(lambda m: len(m["members"]) == 3)
        keys = {m["device"]: m["key"] for m in self.ai("settings", b)["members"]}
        self.configure(b, shared=True, roles={keys[self.a.endpoint]:"use",keys[c.endpoint]:"hold"},
                       key="holder-secret")

        def connect(node, target):
            node.op("refresh-resources")
            for _ in range(100):
                row = node.mcp("get_device_status", {"device":target.endpoint})
                if row.get("reachable") and "weviar.ai.profiles.v1" in row.get("capabilities", []):
                    return
                time.sleep(.2)
            self.fail(row)
        for node in (self.a, c):
            connect(node, b)
            data = self.ai("sync", node)
            self.assertEqual(data["profiles"][0]["has_key"], node is c)
            # A is just a client. C can serve its copy even without picking it in its own panel.
            if node is self.a:
                self.assertEqual(data["effective"],data["profiles"][0]["id"])
        b.reap()
        # The synthetic SSH adapter connects one target at a time.
        self.a.forward_to(c, endpoint=c.endpoint)
        connect(self.a, c)
        result = self.wait(self.ai("start",text="still online")["id"])
        self.assertEqual(result["route"]["worker"], keys[c.endpoint])
        self.assertEqual(self.inputs[-1][0],"Bearer holder-secret")
        self.assertEqual(len(self.inputs),1)
        c.reap()
        self.wait(self.ai("start",text="all offline")["id"],"Paused",seconds=40)
        self.assertEqual(len(self.inputs),1)

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux synthetic member transport")
    def test_direct_authorized_model_requires_no_client_configuration(self):
        b,ak,bk=self.paired()
        owner=self.configure(b,key="direct-owner",callers=[])
        self.assertFalse(self.ai("sync")["profiles"])
        owner=self.configure(b,id=owner["active"],key="",callers=[ak])
        data=self.ai("sync")
        remote=data["profiles"][0]
        self.assertEqual(remote["share"]["role"],"use")
        self.assertFalse(remote["has_key"])
        self.assertEqual(data["effective"],remote["id"])
        result=self.wait(self.ai("start",text="borrow")["id"])
        self.assertEqual(result["route"]["worker"],bk)
        self.assertEqual(self.inputs[-1][0],"Bearer direct-owner")
        self.assertNotIn("direct-owner",(self.a.state/"ai/settings.json").read_text())
        self.assertEqual(self.ai("settings")["active"],remote["id"])
        self.configure(b,id=owner["active"],key="",callers=[])
        # Removing a caller takes effect on the host even before the client syncs.
        self.wait(self.ai("start",text="stale grant")["id"],"Paused",seconds=40)
        self.assertEqual(len(self.inputs),1)
        self.assertFalse(self.ai("sync")["profiles"])

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux synthetic member transport")
    def test_remote_image_and_destination_change_require_no_secret_copy(self):
        b,ak,bk=self.paired()
        owner=self.configure(b,shared=True,roles={ak:"use"},key="test-secret")
        data=self.ai("sync")
        remote=data["profiles"][0]
        self.ai("save",revision=data["revision"],profile={**remote,"vision":True,"shared":True,
                "roles":remote["share"]["roles"]})
        url=self.sample_picture()
        code,reply=self.a.request("POST","/api/nodes",json.dumps({"action":"weviar-ai","op":"start",
            "text":"image","inline_images":[url]}),{"Origin":self.a.origin,"X-Workbench-Node":self.a.csrf,
            "Content-Type":"application/json","X-Weviar-Attachments":"1"})
        self.assertEqual(code,200,reply[:150])
        response=self.wait(json.loads(reply)["id"])
        self.assertEqual(response["route"]["worker"],bk)
        self.assertTrue(self.inputs[-1][1]["messages"][-1]["content"][1]["image_url"]["url"]==url)
        self.configure(b,id=owner["active"],shared=True,roles={ak:"use"},key="new-secret",
                       url=self.profile["url"]+"/new")
        changed=self.ai("sync")
        self.assertFalse(changed["effective"])
        self.assertFalse(changed["profiles"][0]["vision"])
        self.ai("start",text="must not send",status=400)
        self.assertEqual(len(self.inputs),1)

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux synthetic member transport")
    def test_choose_remote_without_overwriting_local_profile(self):
        b,ak,bk=self.paired()
        local=self.configure(key="own")
        self.configure(b,shared=True,roles={ak:"use"},key="remote")
        data=self.ai("sync")
        self.assertEqual(data["effective"],local["active"])
        offer=next(p for p in data["profiles"] if p["share"])
        self.ai("use-profile",id=offer["id"],revision="stale",status=400)
        data=self.ai("use-profile",id=offer["id"],revision=data["revision"])
        self.assertEqual(data["effective"],offer["id"])
        result=self.wait(self.ai("start",text="try remote")["id"])
        self.assertEqual(result["route"]["worker"],bk)
        self.assertEqual(self.inputs[-1][0],"Bearer remote")
        self.ai("use-profile",id=local["active"],revision=data["revision"])
        self.wait(self.ai("start",text="back to local")["id"])
        self.assertEqual(self.inputs[-1][0],"Bearer own")

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux synthetic member transport")
    def test_signed_delegate_and_fallback_keep_origin_key_local(self):
        b, ak, bk = self.paired()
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
        base = len(self.inputs)
        sid = self.ai("start", text="wait for member")["id"]
        self.wait(sid)
        registered = json.loads(self.inputs[base + 1][1]["messages"][-1]["content"])
        self.assertEqual(registered["registered"], True)
        end = time.monotonic() + 12
        while time.monotonic() < end:
            view = self.ai("get", session=sid)
            if view["state"] == "Completed" and not view["waits"] and len(self.inputs) >= base + 3:
                break
            time.sleep(.2)
        else:
            self.fail(view)
        observation = self.notice(self.inputs[base + 2][1]["messages"][-1]["content"])
        self.assertTrue(observation["online"])
        self.assertEqual(observation["device"], b.endpoint)
        current = self.a.mcp("get_device_status", {"device": b.endpoint})
        self.assertEqual(observation["connection"], current["connection"])
        # Kill the worker after it has issued the request, before any model response.
        self.outputs = ["disconnect", {"content":"local after disconnect"}]
        sid = self.ai("start", text="interrupt")["id"]
        self.assertTrue(self.started.wait(10))
        self.assertEqual(self.inputs[-1][0],"Bearer remote-test")
        b.reap()
        self.release.set()
        self.assertEqual(self.wait(sid, seconds=45)["route"]["epoch"], 2)
        self.assertEqual(self.inputs[-1][0],"Bearer local-test")
