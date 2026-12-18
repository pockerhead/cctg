"""Two synthetic Telegram bots, one real hub, one native Codex TUI."""
import argparse
import contextlib
import json
from pathlib import Path
import secrets
import tempfile
import time

from fixtures import BOT, GROUP, OWNER, Fixture, Handler
from smoke import Lab, Terminal, WINDOWS

CONTROL = BOT - 1


class Panel(Fixture):
    def __init__(self):
        super().__init__()
        self.bot_token = f"{CONTROL}:{secrets.token_urlsafe(24)}"

    def telegram(self, method, data):
        result = super().telegram(method, data)
        if method == "getMe":
            result.update(id=CONTROL, username="ControlFixture")
        elif isinstance(result, dict) and "message_id" in result:
            result["chat"] = {"id": OWNER, "type": "private"}
            result.pop("message_thread_id", None)
            result.pop("is_topic_message", None)
        return result

    def command(self, text="/start", sender=OWNER):
        self.sequence += 1
        self.pending.put({
            "update_id": 2000 + self.sequence,
            "message": {
                "message_id": 8000 + self.sequence,
                "chat": {"id": sender, "type": "private"},
                "from": {"id": sender, "is_bot": False, "first_name": "Owner"},
                "text": text,
            },
        })

    def press_named(self, op, label):
        buttons = [b for row in op[1]["reply_markup"]["inline_keyboard"] for b in row]
        self.press(op, next(i for i, button in enumerate(buttons) if label in button["text"]))


class Bots(Handler):
    def post(self):
        desk = self.server.desk
        if self.path.startswith(f"/bot{desk.bot_token}/"):
            data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            result = desk.telegram(self.path.rsplit("/", 1)[-1], data)
            self.reply(json.dumps({"ok": True, "result": result}).encode())
            return
        if self.path.endswith("/getMe"):
            self.rfile.read(int(self.headers["Content-Length"]))
            self.reply(json.dumps({"ok": True, "result": {
                "id": BOT, "is_bot": True, "username": "FixtureBot", "first_name": "Bot",
                "has_topics_enabled": True,
            }}).encode())
            return
        super().post()


def check(lab, panel, pending=False):
    work = lab.api
    work.server.desk = panel
    work.server.RequestHandlerClass = Bots
    lab.start(CCTG_CONTROL_BOT_TOKEN=panel.bot_token)
    ui = Terminal([lab.cli, "codex", "--", "--no-alt-screen"], lab.work, lab.env)
    lab.terminals.append(ui)
    panel.command(sender=OWNER + 1)
    panel.command()
    lab.wait(lambda: work.topics or panel.find("Codex"), "owner panel before publication", 38)
    assert not work.topics, "a new private session created a topic before the owner chose a group"
    menu = panel.find("Codex")
    assert menu and not panel.topics
    ui.enter("fixture-owner-only")
    lab.wait(lambda: any("fixture-owner-only" in parts for parts, _, _ in work.requests), "TUI turn")
    time.sleep(2)
    assert not work.topics
    if pending:
        ui.enter("fixture-approval")
        def waiting_in_terminal():
            state = json.loads((lab.hub / "registry.json").read_text(encoding="utf-8"))
            return any(entry.get("local_requests") for entry in state["sessions"].values())
        lab.wait(waiting_in_terminal, "a local-only Codex permission")
        assert not panel.find("Запрос разрешения")
    menu = next(op for op in reversed(panel.ops) if "Codex" in op[1].get("text", ""))
    panel.press_named(menu, "Группы")
    picker = lab.wait(lambda: panel.find("Выберите группу"), "inline group picker")
    assert picker[2]["message_id"] == menu[2]["message_id"]
    panel.press_named(picker, "local")
    lab.wait(lambda: work.topics, "forum topic after explicit choice")
    assert len(work.topics) == 1
    if pending:
        start = len(panel.ops)
        lab.stop()
        lab.start(CCTG_CONTROL_BOT_TOKEN=panel.bot_token)
        restored = lab.wait(lambda: panel.find("Codex", start), "restored panel")
        assert restored[2]["message_id"] == menu[2]["message_id"]
        panel.press_named(picker, "local")
        work.submit("/approvals")
        time.sleep(4)
        assert not work.find("Запрос разрешения") and not panel.find("Запрос разрешения")
        assert not work.outputs and len(work.topics) == 1
        ui.escape()
        lab.wait(lambda: not waiting_in_terminal(), "local cancellation")
        time.sleep(1)
    mid = work.submit("@FixtureBot fixture-public")
    # Mentioned group messages carry the addressing prefix. The mock provider
    # returns its plain fallback for that shape, delivered as rich or HTML.
    lab.wait(lambda: any(any(t.endswith("\nfixture-public") for t in items)
                         for items, _, _ in work.requests), "marked group input")

    def reply():
        for method, data, _ in work.ops:
            text = data.get("text") or data.get("rich_message", {}).get("markdown", "")
            if method in ("sendMessage", "sendRichMessage") and "test-summary" in text:
                return data

    public = lab.wait(reply, "public turn answer")
    assert public["message_thread_id"] == 90 and public["reply_parameters"]["message_id"] == mid
    assert "fixture-owner-only" not in json.dumps(work.ops), "private input appeared in a group"
    assert "test-summary" not in json.dumps(panel.ops)
    assert "cctg-fixture" not in json.dumps(work.ops + panel.ops)
    assert len(work.topics) == 1
    assert not any(data.get("chat_id") == OWNER for _, data, _ in work.ops)
    assert not any(data.get("chat_id") not in (OWNER, None) for _, data, _ in panel.ops)
    assert sum(m == "sendMessage" for m, _, _ in panel.ops) == 1
    assert all(data.get("chat_id") == GROUP for m, data, _ in work.ops if m == "createForumTopic")
    print("PASS one private panel, no session mirrors, explicit forum and no old turn", flush=True)


def check_files(lab, panel):
    work = lab.api
    ui = lab.terminals[-1]
    (lab.work / "report.txt").write_text("first-payload")
    (lab.work / "second.txt").write_text("second-payload")
    (lab.base / "outside.txt").write_text("must-not-leave")

    def answered(start):
        lab.wait(lambda: any(
            "after-tool" in (d.get("text") or d.get("rich_message", {}).get("markdown", ""))
            for method, d, _ in work.ops[start:] if method in ("sendMessage", "sendRichMessage")
        ), "tool response")

    def screen(label, start=0):
        return lab.wait(lambda: next((
            op for op in reversed(panel.ops[start:])
            if any(label in button["text"] for row in op[1].get("reply_markup", {}).get("inline_keyboard", [])
                   for button in row)
        ), None), label, 25)

    def toggle(op, label, expected):
        start = len(panel.ops)
        panel.press_named(op, label)
        return screen(expected, start)

    allow = "Разрешить файлы Codex без запроса"
    ask = "Снова спрашивать о файлах Codex"
    sessions = toggle(screen("Убрать из local"), "К сессиям", "Hub")
    initial = toggle(sessions, "Hub", allow)
    buttons = [b for row in initial[1]["reply_markup"]["inline_keyboard"] for b in row]
    index = next(i for i, button in enumerate(buttons) if allow in button["text"])
    panel.press(initial, index, sender=OWNER + 1)
    start = len(work.ops)
    ui.enter("fixture-upload")
    prompt = lab.shown("Запрос разрешения", start)
    assert not work.media
    work.press(prompt, 1)
    answered(start)
    assert not work.media

    enabled = toggle(initial, allow, ask)
    for case in ("upload", "album", "outside"):
        start = len(work.ops)
        ui.enter("fixture-" + case)
        answered(start)
        assert not work.find("Запрос разрешения", start)
        assert len(work.media) == (1 if case == "upload" else 2)
    assert b"first-payload" in work.media[0]
    assert all(v in work.media[1] for v in (b"first-payload", b"second-payload"))
    assert not any(b"must-not-leave" in payload for payload in work.media)

    toggle(enabled, ask, allow)
    panel.press_named(initial, allow)  # stale keyboard
    start = len(work.ops)
    ui.enter("fixture-upload")
    prompt = lab.shown("Запрос разрешения", start)
    assert len(work.media) == 2
    work.press(prompt, 1)
    answered(start)
    print("PASS owner opt-in, document, album, outside, revocation and stale button", flush=True)


def check_claude(lab, panel, program):
    work = lab.api
    work.server.desk = panel
    work.server.RequestHandlerClass = Bots
    lab.start(CCTG_CONTROL_BOT_TOKEN=panel.bot_token)
    work.claude_approval = True
    ui = lab.claude(program, False, wait_for_topics=False)
    panel.command()
    lab.wait(lambda: work.claude_steps and b"forbidden.txt" in ui.output, "Claude terminal request")
    menu = lab.wait(lambda: panel.find("без группы"), "Claude in owner panel")
    assert not work.topics and not panel.topics
    panel.press_named(menu, "Группы")
    picker = lab.wait(lambda: panel.find("Выберите группу"), "Claude destination picker")
    panel.press_named(picker, "local")
    lab.wait(lambda: work.topics, "Claude forum")
    time.sleep(3)
    assert "forbidden.txt" not in json.dumps(work.ops + panel.ops)
    assert not work.find("Запрос разрешения") and not panel.find("Запрос разрешения")
    assert not (lab.work / "forbidden.txt").exists()
    ui.escape()
    time.sleep(2)
    assert not (lab.work / "forbidden.txt").exists()
    print("PASS Claude permission stays local during group selection", flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--cctg", required=True)
    parser.add_argument("--pending", action="store_true", help="reconnect with a terminal-only approval")
    parser.add_argument("--files", action="store_true", help="exercise the owner file permission")
    parser.add_argument("--codex", default="codex.exe" if WINDOWS else "codex")
    parser.add_argument("--claude", help="exercise Claude local approvals instead of Codex")
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    with tempfile.TemporaryDirectory(prefix=".cctg-panel-", dir=None if WINDOWS else Path.home()) as base:
        with contextlib.closing(Lab(Path(base), args)) as lab, contextlib.closing(Panel()) as panel:
            if args.claude:
                check_claude(lab, panel, args.claude)
            else:
                check(lab, panel, args.pending)
                if args.files:
                    check_files(lab, panel)


if __name__ == "__main__":
    main()
