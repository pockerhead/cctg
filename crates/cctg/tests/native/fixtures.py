"""Loopback-only Telegram, Responses and Messages fixtures for the real CLIs."""

import base64
import json
import queue
import re
import secrets
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# Synthetic identities. No production config, history, credentials or bot.
GROUP = -100424242
OWNER = 700
BOT = 999
DOCUMENT = b"fixture-cctg-document"
PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
)


class Fixture:
    def __init__(self):
        self.bot_token = f"{BOT}:{secrets.token_urlsafe(24)}"
        self.ops = []
        self.pending = queue.Queue()
        self.topics = []
        self.requests = []
        self.outputs = []
        self.claude_steps = 0
        self.claude_boundary = None
        self.shell = False
        self.shell_journal = None
        self.claude_approval = False
        self.child_approval = False
        self.deleted_parent = None
        self.missing_replies = 0
        self.media = []
        self.closed = threading.Event()
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.fixture = self
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        self.sequence = 0
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def shell_rows(self):
        # Only the disposable CLAUDE_CONFIG_DIR of this exact experiment.
        assert self.shell_journal is not None
        for path in self.shell_journal.glob("*/*.jsonl"):
            for line in path.read_text(encoding="utf-8").splitlines():
                try:
                    row = json.loads(line)
                except ValueError:
                    continue  # The writer can still be appending its last row.
                if isinstance(row, dict):
                    yield row

    def tool_results(self, tool_id):
        for row in self.shell_rows():
            content = row.get("message", {}).get("content", [])
            if isinstance(content, list) and any(
                isinstance(block, dict) and block.get("tool_use_id") == tool_id and
                block.get("type") == "tool_result" and not block.get("is_error") for block in content
            ):
                yield row.get("toolUseResult")

    def close(self):
        self.closed.set()
        self.server.shutdown()
        self.server.server_close()

    def submit(self, text, topic=90, sender=OWNER, **extra):
        self.sequence += 1
        msg_id = 1000 + self.sequence
        self.pending.put({
            "update_id": 2000 + self.sequence,
            "message": {
                "message_id": msg_id,
                "message_thread_id": topic,
                "is_topic_message": True,
                "chat": {"id": GROUP, "type": "supergroup", "is_forum": True},
                "from": {"id": sender, "is_bot": False, "first_name": "Tester"},
                "text": text,
                **extra,
            },
        })
        return msg_id

    def press(self, op, index, sender=OWNER):
        _, data, message = op
        buttons = [b for row in data["reply_markup"]["inline_keyboard"] for b in row]
        self.sequence += 1
        self.pending.put({
            "update_id": 2000 + self.sequence,
            "callback_query": {
                "id": str(self.sequence),
                "from": {"id": sender, "first_name": "Tester", "is_bot": False},
                "message": message,
                "data": buttons[index]["callback_data"],
                "chat_instance": "isolated",
            },
        })

    def find(self, text, start=0, topic=None):
        for op in self.ops[start:]:
            method, data, message = op
            if method not in ("sendMessage", "editMessageText"):
                continue
            if topic is not None and message.get("message_thread_id") != topic:
                continue
            if text in data.get("text", ""):
                return op
        return None

    def telegram(self, method, data):
        if method == "getUpdates":
            try:
                return [self.pending.get(timeout=0.15)]
            except queue.Empty:
                return []
        result = True
        if method == "getMe":
            result = {"id": BOT, "is_bot": True, "username": "FixtureBot", "first_name": "Test"}
        elif method == "getChat":
            result = {"id": GROUP, "title": "local", "type": "supergroup", "is_forum": True}
        elif method == "getChatMember":
            result = {"status": "creator", "can_manage_topics": True, "can_delete_messages": True}
        elif method == "getForumTopicIconStickers":
            result = [{"custom_emoji_id": str(i)} for i in range(10, 18)]
        elif method == "getFile":
            if data.get("file_id") == "doc":
                result = {"file_id": "doc", "file_path": "doc/test.txt", "file_size": len(DOCUMENT)}
            else:
                result = {"file_id": "image", "file_path": "photo/test.png", "file_size": len(PNG)}
        elif method == "sendMediaGroup":
            result = [{"message_id": 10_000 + i, "chat": {"id": GROUP, "type": "supergroup"}}
                      for i in range(2)]
        elif method == "createForumTopic":
            result = {"message_thread_id": 90 + len(self.topics), "name": data["name"]}
            self.topics.append(result)
        elif method.startswith("send") or method == "editMessageText":
            topic = data.get("message_thread_id")
            if method == "editMessageText":
                # Telegram returns the original topic even though edits are
                # addressed only by chat and message id.
                topic = next((msg.get("message_thread_id") for _, _, msg in self.ops
                              if isinstance(msg, dict) and msg.get("message_id") == data["message_id"]), topic)
            result = {
                "message_id": data.get("message_id", 300 + len(self.ops)),
                "message_thread_id": topic,
                "is_topic_message": True,
                "chat": {"id": GROUP, "type": "supergroup"},
                "text": data.get("text", ""),
            }
        self.ops.append((method, data, result))
        return result


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, body, status=200):
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == f"/file/bot{self.server.fixture.bot_token}/photo/test.png":
            self.reply(PNG)
        elif self.path == f"/file/bot{self.server.fixture.bot_token}/doc/test.txt":
            self.reply(DOCUMENT)
        else:
            self.reply(b"{}", 404)

    def do_POST(self):
        try:
            self.post()
        except (ConnectionError, BrokenPipeError):
            # The CLI closes SSE early when steered or interrupted.
            pass

    def post(self):
        fixture = self.server.fixture
        raw = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.path.startswith(f"/bot{fixture.bot_token}/"):
            data = json.loads(raw) if self.headers.get_content_type() == "application/json" else {}
            if self.path.rsplit("/", 1)[-1] in ("sendDocument", "sendMediaGroup", "sendPhoto"):
                fixture.media.append(raw)
            if (fixture.deleted_parent is not None and
                    data.get("reply_parameters", {}).get("message_id") == fixture.deleted_parent and
                    "Запрос разрешения" in data.get("text", "")):
                fixture.missing_replies += 1
                self.reply(json.dumps({"ok": False, "error_code": 400,
                                       "description": "Bad Request: message to be replied not found"}).encode(), 400)
                return
            result = fixture.telegram(self.path.rsplit("/", 1)[-1], data)
            self.reply(json.dumps({"ok": True, "result": result}).encode())
        elif self.path.startswith("/v1/responses"):
            self.respond_to_codex(fixture, json.loads(raw))
        elif self.path.startswith("/v1/messages") and "count_tokens" not in self.path:
            self.messages(fixture, json.loads(raw))
        else:
            self.reply(b"{}", 404)

    def stream(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

    def event(self, kind, **data):
        body = json.dumps({"type": kind, **data})
        self.wfile.write(f"event: {kind}\ndata: {body}\n\n".encode())
        self.wfile.flush()

    def respond_to_codex(self, fixture, request):
        entries = request["input"]
        texts = [
            chunk["text"] for item in entries if item.get("role") == "user"
            for chunk in item.get("content", []) if isinstance(chunk, dict) and "text" in chunk
        ]
        prompt = texts[-1] if texts else ""
        if "Generate a concise" in prompt:
            prompt = "test-title"
        else:
            fixture.requests.append((texts, request.get("model"), request.get("service_tier")))
        if prompt == "fixture-error":
            self.reply(b'{"error":{"message":"test","type":"invalid_request_error"}}', 400)
            return
        self.stream()
        rid = "resp_" + secrets.token_hex(12)
        mid = "msg_" + secrets.token_hex(12)
        self.event("response.created", response={"id": rid, "status": "in_progress"})
        # Later turns still include the earlier tool results in their context.
        # Only a response to a tool issued for this prompt is a continuation.
        last_user = max((i for i, e in enumerate(entries) if e.get("role") == "user"), default=-1)
        outputs = [e for e in entries[last_user + 1:]
                   if e.get("type") in ("function_call_output", "custom_tool_call_output")]
        sleep = 65 if prompt == "fixture-stop-background" else 18
        background = (f"Start-Sleep -Seconds {sleep}" if sys.platform == "win32" else f"sleep {sleep}")
        check = (
            "if ($env:CCTG_HUB_SECRET -or $env:CCTG_BOT_TOKEN -or $env:CCTG_CODEX_TUI_TOKEN)"
            " { exit 17 }; 'runtime-' + (2 + 3)" if sys.platform == "win32" else
            'test -z "$CCTG_HUB_SECRET$CCTG_BOT_TOKEN$CCTG_CODEX_TUI_TOKEN" && echo runtime-$((2 + 3))'
        )
        tools = {
            "fixture-tool": ("exec_command", {"cmd": check}),
            "fixture-background": ("exec_command", {"cmd": background, "yield_time_ms": 200}),
            "fixture-stop-background": ("exec_command", {"cmd": background, "yield_time_ms": 200}),
            "fixture-oversize": ("exec_command", {
                "cmd": "echo " + "x" * 3800,
                "sandbox_permissions": "require_escalated",
                "justification": "Overlong approval that must not run",
            }),
            "fixture-approval": ("exec_command", {
                "cmd": "echo cctg-fixture",
                "sandbox_permissions": "require_escalated",
                "justification": "Confirm the test echo?",
            }),
            "fixture-grant": ("request_permissions", {
                "reason": "Write only the test folder during this turn",
                "permissions": {"file_system": {"write": ["grant-fixture"]}},
            }),
            "fixture-question": ("request_user_input", {"questions": [{
                "id": "choice", "header": "Choice", "question": "Choose a fixture",
                "options": [{"label": label, "description": label} for label in ["A", "B"]],
            }]}),
            "fixture-upload": ("cctg_send_file", {"path": "report.txt", "caption": "Fixture"}),
            "fixture-album": ("cctg_send_file", {"paths": ["report.txt", "second.txt"], "caption": "Pair"}),
            "fixture-outside": ("cctg_send_file", {"path": "../outside.txt", "caption": "Outside"}),
            "fixture-child": ("spawn_agent", {
                "task_name": "smoke", "message": "child-input", "fork_turns": "none",
            }),
        }
        if fixture.child_approval and "child-input" in str(entries) and not outputs:
            prompt = "fixture-approval"
        if prompt == "fixture-patch" and not outputs:
            patch = "*** Begin Patch\n*** Add File: review-me.txt\n+only-this-line\n*** End Patch\n"
            item = {"type": "custom_tool_call", "name": "apply_patch", "input": patch, "id": mid,
                    "call_id": "call_" + mid, "status": "completed"}
            self.event("response.output_item.added", output_index=0,
                       item={**item, "input": "", "status": "in_progress"})
            self.event("response.custom_tool_call_input.delta", output_index=0, item_id=mid, delta=patch)
        elif prompt in tools and not outputs:
            name, args = tools[prompt]
            item = {
                "type": "function_call", "name": name, "id": mid, "call_id": "call_" + mid,
                "arguments": json.dumps(args), "status": "completed",
            }
            if name == "spawn_agent":
                item["namespace"] = "collaboration"
            self.event("response.output_item.added", output_index=0,
                       item={**item, "arguments": "", "status": "in_progress"})
            self.event("response.function_call_arguments.delta", output_index=0, item_id=mid,
                       delta=item["arguments"])
        else:
            answer = "answer-" + prompt if prompt.startswith("fixture-") else "test-summary"
            if prompt == "fixture-telegram":
                answer = "response-from-app-server"
            if prompt == "fixture-terminal":
                answer = "response-from-terminal"
            if "fixture-document" in prompt and "test.txt" in prompt and "is saved at" in prompt:
                answer = "saw-document"
            if prompt == "fixture-redact":
                answer = "Authorization: Bearer synthetic-only"
            if "child-input" in str(entries) and not outputs:
                fixture.closed.wait(8)
                answer = "child-result"
            if outputs:
                fixture.outputs.append(str(outputs[-1].get("output", "")))
                if prompt in ("fixture-background", "fixture-stop-background"):
                    fixture.closed.wait(32)
                answer = "after-tool"
            if any(part.get("type") == "input_image" for e in entries
                   if isinstance(e.get("content"), list) for part in e["content"]):
                answer = "saw-image"
            item = {"type": "message", "id": mid, "role": "assistant", "phase": "final_answer", "content": []}
            self.event("response.output_item.added", output_index=0, item=item)
            for part in [answer[:10], answer[10:]]:
                self.event("response.output_text.delta", item_id=mid, output_index=0, content_index=0, delta=part)
                fixture.closed.wait(12 if prompt == "fixture-long" else 0.15)
            item["content"] = [{"type": "output_text", "text": answer}]
        self.event("response.output_item.done", output_index=0, item=item)
        self.event("response.completed", response={
            "id": rid, "status": "completed", "output": [item],
            "usage": {"input_tokens": 100, "output_tokens": 10, "total_tokens": 110},
        })

    def messages(self, fixture, request):
        calls = []
        if any(t.get("name") == "Bash" for t in request.get("tools", [])):
            fixture.claude_steps += 1
            step = fixture.claude_steps
            if fixture.claude_approval and step == 1:
                calls.append({"type": "tool_use", "name": "Bash", "id": "toolu_ask", "input": {
                    "command": "echo test > forbidden.txt", "description": "Fixture write",
                }})
            if fixture.shell:
                def shell(command, label, background=True):
                    calls.append({"type": "tool_use", "name": "Bash",
                                  "id": f"toolu_{step}_{len(calls)}", "input": {
                                      "command": command, "description": label,
                                      "run_in_background": background,
                                  }})

                errors = fixture.shell_journal is not None
                if step == 1:
                    for n in range(6 if errors else 5):
                        shell(f"sleep 80 && echo long{n}", f"long{n}")
                elif step <= 34:
                    failed = errors and step % 4 == 0
                    shell("sleep 0.1 && exit 7" if failed else f"sleep 0.1 && echo short{step}",
                          f"short{step}")
                elif step == 35 and errors:
                    # Only cancel the first task this fixture started.
                    launched, = fixture.tool_results("toolu_1_0")
                    task = launched["backgroundTaskId"]
                    assert re.fullmatch(r"[a-zA-Z0-9_-]+", task)
                    calls.append({"type": "tool_use", "name": "TaskStop", "id": "toolu_cancel",
                                  "input": {"task_id": task}})
                elif step == (36 if errors else 35):
                    shell("sleep 9 && echo boundary", "boundary", False)
                elif step == (37 if errors else 36):
                    fixture.claude_boundary = len(fixture.ops)
                    fixture.closed.wait(25)
        self.stream()
        self.event("message_start", message={
            "id": "msg_" + secrets.token_hex(8), "type": "message", "role": "assistant",
            "model": request["model"], "content": [], "stop_reason": None, "stop_sequence": None,
            "usage": {"input_tokens": 2, "output_tokens": 0},
        })
        if not calls:
            calls.append({"type": "text", "text": "claude-result"})
        for i, block in enumerate(calls):
            if block["type"] == "text":
                start = {"type": "text", "text": ""}
                delta = {"type": "text_delta", "text": block["text"]}
            else:
                start = {**block, "input": {}}
                delta = {"type": "input_json_delta", "partial_json": json.dumps(block["input"])}
            self.event("content_block_start", index=i, content_block=start)
            self.event("content_block_delta", index=i, delta=delta)
            self.event("content_block_stop", index=i)
        self.event("message_delta", delta={
            "stop_reason": "tool_use" if calls[0]["type"] == "tool_use" else "end_turn",
            "stop_sequence": None,
        }, usage={"output_tokens": 9})
        self.event("message_stop")
