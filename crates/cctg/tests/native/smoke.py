"""Opt-in native CLI test. See docs/codex.md. Only uses synthetic local services."""

import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True

from fixtures import BOT, DOCUMENT, GROUP, OWNER, PNG, Fixture
from terminal import Terminal

REPO = Path(__file__).resolve().parents[4]
WINDOWS = sys.platform == "win32"


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return f"127.0.0.1:{sock.getsockname()[1]}"


def executable(name):
    path = shutil.which(name)
    if not path or (WINDOWS and Path(path).suffix.lower() != ".exe"):
        raise ValueError(f"Supply the absolute path to the native {name} executable")
    return str(Path(path).resolve())


class Lab:
    def __init__(self, base, args):
        self.base = base
        self.cli = executable(args.cctg)
        self.codex = executable(args.codex)
        self.work = base / "work"
        self.home = base / "home"
        self.agent = base / "device"
        self.hub = base / "hub"
        self.codex_home = base / "codex"
        for folder in (self.home, self.work, self.agent, self.hub, self.codex_home):
            folder.mkdir()
        self.api = Fixture()
        self.bot = None
        self.terminals = []
        self.listener = port()
        self.hooks = port()
        self.env = {
            k: v for k, v in os.environ.items()
            if k.upper() in {
                "SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "PATH", "PATHEXT", "COMSPEC",
                "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE", "LANG", "LC_ALL",
                "TMPDIR", "TMP", "TEMP", "SHELL",
            }
        }
        self.env.update(
            USERPROFILE=str(self.home), HOME=str(self.home), TERM="xterm-256color",
            GIT_ALLOW_PROTOCOL="file", GIT_TERMINAL_PROMPT="0", GIT_CONFIG_GLOBAL=os.devnull,
            APPDATA=str(self.home / "roaming"), LOCALAPPDATA=str(self.home / "local"),
            CODEX_HOME=str(self.codex_home), CCTG_STATE_DIR=str(self.agent),
            CCTG_HUB_SECRET=secrets.token_urlsafe(32), CCTG_HUB_AGENT_ADDR=self.listener,
            CCTG_HUB_HOOK_ADDR=self.hooks, CCTG_HOST="test-host", CCTG_CODEX=self.codex,
        )
        if WINDOWS:
            temp = base / "tmp"
            temp.mkdir()
            self.env.update(TEMP=str(temp), TMP=str(temp))
        (self.codex_home / "config.toml").write_text(
            'model = "gpt-6.3-astra"\nmodel_provider = "fixture"\n'
            'approval_policy = "on-request"\nsandbox_mode = "read-only"\n'
            'check_for_update_on_startup = false\n'
            '[model_providers.fixture]\nname = "local fixture"\n'
            f'base_url = "{self.api.url}/v1"\nwire_api = "responses"\n'
            'request_max_retries = 0\nstream_max_retries = 0\n'
            '[analytics]\nenabled = false\n'
            f'[projects.{json.dumps(str(self.work))}]\ntrust_level = "trusted"\n',
            encoding="utf-8",
        )
        self.log = (base / "hub.log").open("wb")

    def start(self, **options):
        env = dict(self.env, CCTG_STATE_DIR=str(self.hub), CCTG_CHAT_ID=str(GROUP),
                   CCTG_ALLOWED_USER_IDS=str(OWNER), CCTG_BOT_API_URL=self.api.url,
                   CCTG_BOT_TOKEN=self.api.bot_token, CCTG_AGENT_LISTEN=self.listener,
                   CCTG_HOOK_LISTEN=self.hooks, CCTG_TELEGRAM_STATUS_FORUM_ONLY="1")
        env.update(options)
        empty = self.hub / "empty.env"
        empty.write_text("", encoding="utf-8")
        self.bot = subprocess.Popen(
            [self.cli, "hub", "--env-file", str(empty), "--stop-on-stdin"],
            cwd=self.hub, env=env, stdin=subprocess.PIPE, stdout=self.log, stderr=subprocess.STDOUT,
        )

    def stop(self):
        if self.bot is None:
            return
        self.bot.stdin.close()
        try:
            self.bot.wait(12)
        except subprocess.TimeoutExpired:
            self.bot.terminate()
            self.bot.wait()
        self.bot = None

    def close(self):
        for terminal in reversed(self.terminals):
            terminal.close()
        self.stop()
        self.log.close()
        self.api.close()
        if WINDOWS:
            time.sleep(0.6)

    def wait(self, check, what, seconds=65):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            if self.bot and self.bot.poll() is not None:
                raise RuntimeError("local fixture hub exited")
            result = check()
            if result:
                return result
            time.sleep(0.06)
        raise TimeoutError(what)

    def shown(self, text, start=0, topic=None, seconds=65):
        return self.wait(lambda: self.api.find(text, start, topic), text, seconds)

    def launch(self, *args):
        ui = Terminal([self.cli, "codex", "--", "--no-alt-screen", *args], self.work, self.env)
        self.terminals.append(ui)
        self.wait(lambda: self.api.topics, "Codex topic", 30)
        assert "Codex" in self.api.topics[0]["name"]
        return ui

    def claude(self, program, shell, *, wait_for_topics=True):
        self.api.shell = shell
        config = self.base / "claude"
        config.mkdir()
        settings = json.loads((REPO / "docs/hook-settings.json").read_text(encoding="utf-8"))
        # Only the synthetic commands emitted by Fixture.messages execute.
        exe = json.dumps(Path(self.cli).as_posix(), ensure_ascii=False)
        settings["statusLine"]["command"] = f"{exe} statusline"
        for groups in settings["hooks"].values():
            for group in groups:
                for hook in group["hooks"]:
                    hook["command"] = hook["command"].replace("cctg hook ", f"{exe} hook ")
        (config / "settings.json").write_text(json.dumps(settings))
        (config / "mcp.json").write_text(json.dumps({
            "mcpServers": {"cctg": {"command": self.cli, "args": ["agent"]}},
        }))
        (config / ".claude.json").write_text(json.dumps({
            "hasCompletedOnboarding": True, "lastOnboardingVersion": "2.1.349",
            "theme": "dark", "customApiKeyResponses": {"approved": ["local-fixture-only"]},
            "projects": {self.work.as_posix(): {"hasTrustDialogAccepted": True}},
        }))
        env = dict(self.env, CLAUDE_CONFIG_DIR=str(config), CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
                   CLAUDE_CODE_DISABLE_AUTO_MEMORY="1", CLAUDE_CODE_DISABLE_CLAUDE_AI_MCP="1",
                   CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL="1", DISABLE_AUTOUPDATER="1",
                   DISABLE_TELEMETRY="1", DISABLE_ERROR_REPORTING="1", ANTHROPIC_BASE_URL=self.api.url,
                   ANTHROPIC_API_KEY="local-fixture-only")
        if WINDOWS:
            bash = Path(os.environ["ProgramFiles"]) / "Git/bin/bash.exe"
            env["CLAUDE_CODE_GIT_BASH_PATH"] = str(bash)
            env["PATH"] = str(bash.parent) + os.pathsep + env["PATH"]
        env["CCTG_CLAUDE"] = executable(program)
        tools = "Bash,TaskStop" if self.api.shell_journal is not None else "Bash"
        args = [
            self.cli, "run", "--", "--permission-mode", "default", "--strict-mcp-config",
            "--mcp-config", str(config / "mcp.json"), "--setting-sources", "project",
            "--settings", str(config / "settings.json"), "--system-prompt", "Local test",
            "--tools", tools, "--max-turns", "45",
        ]
        if shell:
            args.extend(["--allowedTools", tools])
        args.extend(["--", "fixture-claude"])
        self.terminals.append(Terminal(args, self.work, env))
        if wait_for_topics:
            self.wait(lambda: len(self.api.topics) == 2, "separate Claude topic", 40)
            assert "Codex" not in self.api.topics[1]["name"]
        return self.terminals[-1]

    @contextlib.contextmanager
    def child(self, argv, cwd, env):
        with subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                              stdout=self.log, stderr=subprocess.STDOUT) as proc:
            try:
                yield proc
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(10)

    def headless(self):
        def run(*extra):
            return self.child([self.cli, "codex", "--headless", *extra], self.base, self.env)

        with run(f"-C={self.work}", '-c=model_reasoning_effort="high"',
                 "-s", "read-only", "-a", "on-request") as child:
            self.wait(lambda: self.api.topics or child.poll() is not None, "headless startup")
            assert self.api.topics
            self.api.submit("/status")
            panel = self.shown("Профиль")[1]["text"]
            assert "high" in panel and "readOnly" in panel and "on-request" in panel
            self.api.submit("fixture-headless")
            self.shown("answer-fixture-headless")
        listing = subprocess.check_output(
            [self.cli, "codex", "--list", "-C", str(self.work)],
            cwd=self.base, env=self.env, timeout=30
        )
        thread = listing.decode().split()[0]
        assert len(thread) == 36
        with run("resume", thread, "-m", "gpt-6.3-astra"):
            self.api.submit("fixture-resumed")
            self.shown("answer-fixture-resumed")
            assert len(self.api.topics) == 1
            assert any("fixture-headless" in texts and "fixture-resumed" in texts
                       for texts, _, _ in self.api.requests)

    def headless_unsupported(self):
        with self.child([self.cli, "codex", "--headless"], self.work, self.env):
            self.wait(lambda: self.api.topics, "headless startup")
            self.api.submit("fixture-oversize")
            self.shown("interrupt", seconds=25)
            assert not self.api.outputs
            assert not self.api.find("Запрос разрешения")
            self.api.submit("fixture-recovered")
            self.shown("answer-fixture-recovered")

    def attach(self, pending=False, proxy=False):
        native = {k: v for k, v in self.env.items() if not k.startswith("CCTG_")}
        if proxy:
            # The CLI creates and protects the socket's private directory.
            sock = self.base / "ctl" / "api.sock"
            url = "unix://" + sock.as_posix()
            remote = dict(self.env, CCTG_CODEX_SOCKET=str(sock))
            server = [self.codex, "app-server", "--listen", url]
        else:
            url = f"ws://{port()}"
            key = secrets.token_urlsafe(32)
            remote = dict(self.env, CCTG_CODEX_ENDPOINT=url, CCTG_CODEX_TOKEN=key)
            server = [self.codex, "app-server", "--listen", url, "--ws-auth", "capability-token",
                      "--ws-token-sha256", hashlib.sha256(key.encode()).hexdigest()]

        def listing(env):
            return subprocess.run([self.cli, "codex", "--list-live"], cwd=self.work,
                                  env=env, capture_output=True, timeout=12)

        with self.child(server, self.work, native) as daemon:
            self.wait(lambda: listing(remote).returncode == 0, "private app-server", 25)
            flags = [self.codex, "--remote", url]
            if not proxy:
                denied = listing(dict(remote, CCTG_CODEX_TOKEN="wrong"))
                assert denied.returncode != 0 and key.encode() not in denied.stderr
                flags.extend(["--remote-auth-token-env", "TEST_CAPABILITY"])
                native["TEST_CAPABILITY"] = key
            ui = Terminal([*flags, "-C", str(self.work), "--no-alt-screen"], self.work, native)
            self.terminals.append(ui)
            try:
                output = self.wait(lambda: listing(remote).stdout, "native TUI thread", 35)
                thread = output.decode().split()[0]
                assert len(thread) == 36
                command = [self.cli, "codex", "--attach", thread]
                if pending:
                    ui.enter("fixture-approval")
                    self.wait(lambda: any("fixture-approval" in texts for texts, _, _ in self.api.requests),
                              "local request before attach")
                    self.wait(lambda: b"cctg-fixture" in ui.output, "native consent before attach")
                    with self.child(command, self.work, remote):
                        op = self.shown("Запрос разрешения", seconds=35)
                        self.api.press(op, 1)
                        self.shown("interrupt")
                        assert not self.api.outputs
                        assert daemon.poll() is None
                    return
                with self.child(command, self.work, remote):
                    self.wait(lambda: self.api.topics, "attached topic")
                    self.api.submit("fixture-attached")
                    self.shown("answer-fixture-attached")
                    assert b"fixture-attached" in ui.output
                    duplicate = subprocess.run(command, cwd=self.work, env=remote, capture_output=True, timeout=20)
                    assert duplicate.returncode != 0 and b"already has a cctg link" in duplicate.stderr
                    assert daemon.poll() is None
                    ui.enter("fixture-local")
                    self.shown("answer-fixture-local")
                assert daemon.poll() is None
                with self.child(command, self.work, remote):
                    self.api.submit("fixture-reattached")
                    self.shown("answer-fixture-reattached")
                    assert len(self.api.topics) == 1
                    assert b"fixture-reattached" in ui.output
            finally:
                self.terminals.pop().close()

    def tls(self):
        openssl = shutil.which("openssl")
        if not openssl and WINDOWS:
            openssl = str(Path(os.environ["ProgramFiles"]) / "Git/usr/bin/openssl.exe")
        if not openssl:
            raise RuntimeError("The TLS case needs openssl")
        crt, key = self.hub / "lab.crt", self.hub / "lab.key"
        conf = self.hub / "openssl.cnf"
        # OpenSSL 3.0 otherwise emits a v1 cert on some distributions.
        conf.write_text("[req]\ndistinguished_name=dn\nx509_extensions=v3\n[dn]\n[v3]\n"
                        "subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\n"
                        "keyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n",
                        encoding="ascii")
        subprocess.run(
            [openssl, "req", "-x509", "-nodes", "-newkey", "rsa:2048", "-keyout", str(key),
             "-out", str(crt), "-days", "1", "-subj", "/CN=localhost", "-config", str(conf)],
            env=self.env, cwd=self.hub, capture_output=True, timeout=30, check=True,
        )
        pin = hashlib.sha256(ssl.PEM_cert_to_DER_cert(crt.read_text())).hexdigest()
        self.start(CCTG_TLS_CERT=str(crt), CCTG_TLS_KEY=str(key))
        env = dict(self.env, CCTG_STATE_DIR=str(self.hub))
        self.wait(lambda: self.api.ops, "hub startup")
        issued = subprocess.run([self.cli, "hub", "--env-file", str(self.hub / "empty.env"), "code"],
                                env=env, cwd=self.hub, capture_output=True, timeout=15, check=True)
        code = issued.stdout.decode().strip()
        assert len(code) == 19
        self.env.pop("CCTG_HUB_SECRET")
        settings = self.home / ".cctg" / "device.env"
        settings.parent.mkdir(exist_ok=True)
        settings.write_text(f"CCTG_HUB_AGENT_ADDR={self.listener}\nCCTG_HUB_HOOK_ADDR={self.hooks}\n"
                            f"CCTG_HUB_CERT_SHA256={pin}\nCCTG_HOST=test-host\n", encoding="ascii")
        def join():
            return subprocess.run([self.cli, "join"], env=dict(self.env, CCTG_JOIN_CODE=code),
                                  cwd=self.work, capture_output=True, timeout=12).returncode
        assert join() == 0
        assert join() != 0
        wrong = dict(self.env, CCTG_HUB_CERT_SHA256="0" * 64)
        for config, trusted in ((wrong, False), (self.env, True)):
            status = subprocess.run([self.cli, "doctor"], env=config, cwd=self.work,
                                    capture_output=True, timeout=12)
            assert (status.returncode == 0) == trusted
        self.launch()
        message_id = self.api.submit("fixture-enrolled")
        _, data, _ = self.shown("answer-fixture-enrolled", topic=90)
        assert data["reply_parameters"]["message_id"] == message_id
        assert all(code not in str(p) and "cctgd_" not in str(p) for _, p, _ in self.api.ops
                   if "message_thread_id" in p)

    def scenario(self, case, args):
        if case == "tls":
            return self.tls()
        self.start()
        if case in ("headless", "attach", "headless_unsupported"):
            return getattr(self, case)()
        if case in ("pending_attach", "proxy"):
            return self.attach(pending=case == "pending_attach", proxy=case == "proxy")
        extra = ["--enable", "multi_agent_v2"] if case in ("child", "child_approval", "child_replay") else []
        if case == "grant":
            (self.work / "grant-fixture").mkdir()
            extra.extend(["--enable", "request_permissions_tool"])
        if WINDOWS and case in ("modes", "commands", "tool", "background", "stop_background", "patch", "allow", "grant"):
            extra.extend(["-c", 'windows.sandbox="unelevated"'])
        ui = self.launch(*extra)
        post = self.api.submit
        if case in ("mixed", "shell", "shell_errors", "claude_approval"):
            self.api.claude_approval = case == "claude_approval"
            if case == "shell_errors":
                self.api.shell_journal = self.base / "claude" / "projects"
            self.claude(args.claude, case in ("shell", "shell_errors"))
            post("fixture-codex")
            self.shown("answer-fixture-codex", topic=90)
            if case == "claude_approval":
                op = self.shown("Запрос разрешения", topic=91)
                assert "forbidden.txt" in op[1]["text"]
                assert not op[1].get("disable_notification", False)
                assert not op[1].get("reply_parameters")
                if args.hold:
                    print(f"Holding the real Claude permission for {args.hold:.0f} seconds", flush=True)
                    time.sleep(args.hold)
                self.api.press(op, 1)
                self.shown("Отклонено", topic=91)
                assert not (self.work / "forbidden.txt").exists()
                return
            if case in ("shell", "shell_errors"):
                self.wait(lambda: self.api.claude_boundary is not None, "33 short commands", 60)
                _, data, _ = self.shown("Shell · 5", start=self.api.claude_boundary, seconds=45)
                assert data["text"].count("long") == 3 and "+2" in data["text"]
                assert "short" not in data["text"]
                assert self.api.find("claude-result") is None
                if case == "shell_errors":
                    assert "long0" not in data["text"]
                    assert len(list(self.api.tool_results("toolu_cancel"))) == 1
                    notices = [str(row.get("attachment", {}).get("prompt", ""))
                               for row in self.api.shell_rows() if row.get("type") == "attachment"]
                    assert sum("<status>failed</status>" in t for t in notices) == 8
                    assert sum("<status>completed</status>" in t for t in notices) == 25
            self.shown("claude-result", topic=91, seconds=130)
            assert not self.api.find("claude-result", topic=90)
            assert not self.api.find("answer-fixture-codex", topic=91)
            if case == "mixed":
                post("/permissions", 91)
                picker = self.shown("/permissions next default", topic=91)
                self.api.press(picker, 0)
                self.shown("Claude Code · acceptEdits", topic=91)
            return
        if case == "turn":
            message_id = post("fixture-telegram")
            _, reply, _ = self.shown("response-from-app-server")
            assert reply["reply_parameters"]["message_id"] == message_id
            assert b"fixture-telegram" in ui.output
            ui.enter("fixture-terminal")
            self.shown("response-from-terminal")
            self.shown("fixture-terminal")
            start = len(self.api.ops)
            post("/full 3")
            self.wait(lambda: any(
                "fixture-terminal" in data.get("text", "") and "fixture-telegram" in data["text"]
                for _, data, _ in self.api.ops[start:]
            ), "combined history")
            assert any("fixture-terminal" in texts and "fixture-telegram" in texts
                       for texts, _, _ in self.api.requests)
        elif case in ("topic_change", "cold_topic_change"):
            post("fixture-in-old-topic")
            self.shown("answer-fixture-in-old-topic")
            self.stop()
            ui.enter("fixture-undelivered")
            self.wait(lambda: b"answer-fixture-undelivered" in ui.output, "offline TUI result")
            self.wait(lambda: list(self.agent.rglob("*.turn.json")), "pending stop")
            cold = case == "cold_topic_change"
            if cold:
                self.terminals.pop().close()
                listing = subprocess.check_output(
                    [self.cli, "codex", "--list"], cwd=self.work, env=self.env, timeout=30
                )
                thread = listing.decode().split()[0]
            # Simulate topic recreation in this stopped fixture hub only.
            path = self.hub / "registry.json"
            registry = json.loads(path.read_text(encoding="utf-8"))
            view = registry["slots"][0]["views"][0]
            assert view["topic_id"] == 90
            view["topic_id"] = 91
            view.pop("status", None)
            path.write_text(json.dumps(registry), encoding="utf-8")
            self.api.topics[0]["message_thread_id"] = 91
            start = len(self.api.ops)
            self.start()
            if cold:
                self.launch("resume", thread)
            post("fixture-in-new-topic", 91)
            self.shown("answer-fixture-in-new-topic", start, topic=91)
            assert not self.api.find("answer-fixture-undelivered", start)
            assert not self.api.find("fixture-undelivered", start, topic=91)
        elif case == "cold_replay":
            post("fixture-before")
            self.shown("answer-fixture-before")
            self.stop()
            ui.enter("fixture-cold")
            self.wait(lambda: b"answer-fixture-cold" in ui.output, "offline TUI result")
            self.wait(lambda: list(self.agent.rglob("*.turn.json")), "pending stop")
            self.terminals.pop().close()
            listing = subprocess.check_output(
                [self.cli, "codex", "--list"], cwd=self.work, env=self.env, timeout=30
            )
            thread = listing.decode().split()[0]
            self.start()
            self.launch("resume", thread)
            self.shown("answer-fixture-cold", topic=90, seconds=38)
            self.wait(lambda: not list(self.agent.rglob("*.turn.json")), "consumed spool")
            post("fixture-later")
            self.shown("answer-fixture-later")
            assert sum(p.get("text") == "answer-fixture-cold" for _, p, _ in self.api.ops) == 1
        elif case == "restart":
            post("fixture-before")
            self.shown("answer-fixture-before")
            self.stop()
            ui.enter("fixture-offline")
            self.wait(lambda: b"answer-fixture-offline" in ui.output, "local turn during outage")
            self.start()
            self.shown("answer-fixture-offline")
            self.terminals.pop().close()
            output = subprocess.check_output(
                [self.cli, "codex", "--list"], cwd=self.work, env=self.env, timeout=30
            )
            thread = output.decode().split()[0]
            assert len(thread) == 36
            post("fixture-buffered")
            self.launch("resume", thread)
            self.shown("answer-fixture-buffered")
            assert sum(p.get("text") == "answer-fixture-before" for _, p, _ in self.api.ops) == 1
        elif case in ("approval", "upload", "question", "replay"):
            (self.work / "report.txt").write_text("synthetic report")
            if case == "question":
                post("/plan on")
                self.shown("принял настройки")
            message_id = post("fixture-approval" if case == "replay" else f"fixture-{case}")
            op = self.shown("Choose a fixture" if case == "question" else "Запрос разрешения")
            assert op[1]["reply_parameters"]["message_id"] == message_id
            assert not op[1].get("disable_notification", False)
            self.api.press(op, 0, sender=OWNER + 1)
            time.sleep(0.6)
            assert not self.api.outputs
            if case == "replay":
                self.stop()
                start = len(self.api.ops)
                self.start()
                op = self.shown("Запрос разрешения", start)
                assert op[1]["reply_parameters"]["message_id"] == message_id
            if args.hold:
                time.sleep(args.hold)
            self.api.press(op, 0 if case == "upload" else 1)
            if case in ("approval", "replay"):
                self.shown("interrupt")
                assert not self.api.outputs
            else:
                self.shown("after-tool")
                if case == "upload":
                    assert any(m == "sendDocument" for m, _, _ in self.api.ops)
                    assert any(b"synthetic report" in payload for payload in self.api.media)
                else:
                    assert any(json.loads(out)["answers"]["choice"]["answers"] == ["B"]
                               for out in self.api.outputs)
        elif case == "review":
            start = len(self.api.ops)
            message = post("/review fixture-review")
            self.shown("начал ревью", start)
            _, reply, _ = self.shown("answer-fixture-review", start)
            assert reply["reply_parameters"]["message_id"] == message
            assert any("fixture-review" in texts for texts, _, _ in self.api.requests)
            assert b"answer-fixture-review" in ui.output
            post("fixture-after-review")
            self.shown("answer-fixture-after-review")
        elif case == "goals":
            post("fixture-goal")
            self.shown("answer-fixture-goal")
            post("/goal")
            self.shown("Цель не задана.")
            post("/goal fixture-objective")
            self.shown("Цель установлена.")
            start = len(self.api.ops)
            post("/goal")
            self.shown("fixture-objective", start)
            post("/goal clear")
            self.shown("Цель удалена.")
        elif case == "grant":
            post("fixture-grant")
            op = self.shown("Запрос разрешения", seconds=35)
            assert "grant-fixture" in op[1]["text"] and "До конца хода" in op[1]["text"]
            self.api.press(op, 0)
            self.shown("after-tool")
            assert any("grant-fixture" in value and "turn" in value for value in self.api.outputs)
        elif case in ("allow", "patch"):
            message = post("fixture-patch" if case == "patch" else "fixture-approval")
            op = self.shown("Запрос разрешения", seconds=35)
            assert op[1]["reply_parameters"]["message_id"] == message
            if case == "patch":
                assert "review-me.txt" in op[1]["text"] and "only-this-line" in op[1]["text"]
                assert not (self.work / "review-me.txt").exists()
            else:
                assert "cctg-fixture" in op[1]["text"]
            self.api.press(op, 0)
            self.shown("after-tool")
            if case == "patch":
                assert (self.work / "review-me.txt").read_text().strip() == "only-this-line"
            else:
                assert any("cctg-fixture" in value for value in self.api.outputs)
        elif case == "deleted_parent":
            self.api.deleted_parent = post("fixture-approval")
            op = self.shown("Запрос разрешения")
            assert self.api.missing_replies == 1
            assert not op[1].get("reply_parameters") and not op[1].get("disable_notification", False)
            assert len(op[1]["reply_markup"]["inline_keyboard"][0]) == 2
            self.api.press(op, 1)
            self.shown("interrupt")
            assert not self.api.outputs
            assert sum(m == "sendMessage" and "Запрос разрешения" in data.get("text", "")
                       for m, data, _ in self.api.ops) == 1
        elif case == "expiry":
            message_id = post("fixture-approval")
            first = self.shown("Запрос разрешения")
            started = time.monotonic()
            post("/approvals")
            self.shown("Запросов Codex для Telegram · 1")
            assert sum(method == "sendMessage" and "Запрос разрешения" in p.get("text", "")
                       for method, p, _ in self.api.ops) == 1
            print("Waiting for the real 30-minute decision deadline", flush=True)
            retired = self.shown("Запрос устарел", seconds=1850)
            assert time.monotonic() - started > 1750
            assert retired[1]["message_id"] == first[2]["message_id"]
            assert retired[1]["reply_markup"]["inline_keyboard"] == []
            assert not self.api.outputs
            start = len(self.api.ops)
            post("/approvals")
            renewed = self.shown("Запрос разрешения", start)
            assert renewed[1]["reply_parameters"]["message_id"] == message_id
            assert renewed[2]["message_id"] != first[2]["message_id"]
            self.api.press(first, 0)
            time.sleep(2)
            assert not self.api.outputs
            self.api.press(renewed, 1)
            self.shown("interrupt", start)
            assert not self.api.outputs
        elif case in ("queued_approval", "steered_approval", "local_decision"):
            if case == "local_decision":
                message = post("fixture-approval")
            else:
                post("fixture-long")
                self.wait(lambda: any("fixture-long" in a for a, _, _ in self.api.requests), "active turn")
                verb = "/queue" if case == "queued_approval" else "/steer"
                message = post(f"{verb} fixture-approval")
            op = self.shown("Запрос разрешения")
            assert op[1].get("reply_parameters", {}).get("message_id") == message, case
            if case == "local_decision":
                ui.escape()
                self.wait(lambda: any(m == "editMessageText" and
                                       p.get("message_id") == op[2]["message_id"] and
                                       p.get("reply_markup", {}).get("inline_keyboard") == []
                                       for m, p, _ in self.api.ops), "local decision closes keyboard")
                self.api.press(op, 0)
                time.sleep(1)
            else:
                self.api.press(op, 1)
                self.shown("interrupt")
            assert not self.api.outputs
        elif case in ("album", "outside"):
            (self.work / "report.txt").write_text("first-payload")
            (self.work / "second.txt").write_text("second-payload")
            (self.base / "outside.txt").write_text("must-not-leave")
            post("fixture-" + case)
            op = self.shown("Запрос разрешения")
            assert not self.api.media
            self.api.press(op, 0)
            self.shown("after-tool")
            if case == "album":
                assert any(method == "sendMediaGroup" for method, _, _ in self.api.ops)
                assert len(self.api.media) == 1
                assert all(x in self.api.media[0] for x in (b"first-payload", b"second-payload"))
            else:
                assert not self.api.media
        elif case == "document":
            post(None, caption="fixture-document", document={
                "file_id": "doc", "file_unique_id": "fixture",
                "file_name": "test.txt", "mime_type": "text/plain", "file_size": len(DOCUMENT),
            })
            self.shown("saw-document")
            saved = list((self.work / ".cctg" / "inbox").rglob("*test.txt"))
            assert len(saved) == 1 and saved[0].read_bytes() == DOCUMENT
        elif case == "image":
            post(None, caption="fixture-image", photo=[
                {"file_id": "image", "file_unique_id": "fixture",
                 "width": 1, "height": 1, "file_size": len(PNG)}
            ])
            self.shown("saw-image")
        elif case in ("background", "stop_background"):
            post("fixture-" + case.replace("_", "-"))
            _, status, _ = self.shown("Shell · 1", seconds=30)
            assert "sleep" in status["text"].lower()
            start = len(self.api.ops)
            if case == "stop_background":
                post("/ps")
                self.wait(lambda: any(
                    m == "sendMessage" and p.get("text", "").startswith("<pre>") and
                    "sleep" in p["text"].lower() for m, p, _ in self.api.ops[start:]), "process id")
                text = next(p["text"] for m, p, _ in self.api.ops[start:]
                            if m == "sendMessage" and p.get("text", "").startswith("<pre>") and
                            "sleep" in p["text"].lower())
                process = text.removeprefix("<pre>").split(" · ")[0]
                assert process.isalnum()
                post("/stop " + process)
                self.shown("Процесс остановлен")
            self.wait(lambda: any(
                m in ("sendMessage", "editMessageText") and "ctx " in p.get("text", "") and
                "Shell · " not in p["text"] and "gpt-6.3" in p["text"]
                for m, p, _ in self.api.ops[start:]), "native process leaves status", 38)
            assert self.api.find("after-tool") is None
            self.shown("after-tool")
        elif case == "tool":
            post("fixture-tool")
            self.shown("after-tool")
            assert any("runtime-5" in output for output in self.api.outputs)
            start = len(self.api.ops)
            post("/full 1")
            history = self.shown("runtime-5", start)[1]["text"]
            assert "Shell" in history
        elif case == "stream":
            post("fixture-long")
            self.wait(lambda: any(
                m in ("sendMessage", "editMessageText") and "answer-fix" in p.get("text", "")
                and "ture-long" not in p["text"] for m, p, _ in self.api.ops), "live preview", 22)
            self.shown("answer-fixture-long")
            self.wait(lambda: any(m == "sendMessage" and p.get("text") == "answer-fixture-long"
                                   for m, p, _ in self.api.ops), "standalone final")
            assert sum(p.get("text") == "answer-fixture-long" for _, p, _ in self.api.ops) == 1
        elif case == "redact":
            post("fixture-redact")
            self.shown("[redacted]")
            assert all("synthetic-only" not in str(p) for _, p, _ in self.api.ops)
        elif case == "compact":
            post("fixture-before")
            self.shown("answer-fixture-before")
            post("/compact")
            self.shown("Контекст сжат")
            post("fixture-after")
            self.shown("answer-fixture-after")
        elif case == "unconfigured":
            if not WINDOWS:
                raise RuntimeError("The unconfigured Windows sandbox test needs Windows")
            post("!Set-Content -LiteralPath 'forbidden.txt' -Value 'test'")
            self.shown("не подтвердил готовность песочницы")
            assert not (self.work / "forbidden.txt").exists()
            start = len(self.api.ops)
            post("/permissions workspace")
            self.shown("не подтвердил готовность песочницы", start)
            assert not self.api.find("принял настройки")
        elif case == "commands":
            def check(text, expected):
                start = len(self.api.ops)
                post(text)
                return self.shown(expected, start)[1]["text"]

            models = check("/models", "Текущая модель")
            assert "persistent" in models and "Fast" in models
            check("/model gpt-6.2-sol", "принял настройки")
            check("/effort medium", "принял настройки")
            check("/permissions review", "принял настройки")
            panel = check("/status", "auto_review")
            assert "gpt-6.2-sol · medium" in panel and ":workspace" in panel
            check("/permission read-only", "принял настройки")
            assert "user" in check("/context", ":read-only")
            check("fixture-config", "answer-fixture-config")
            assert any(m == "gpt-6.2-sol" for _, m, _ in self.api.requests)
            check("/usage", "Всего 110 токенов")
            check("/ps", "Фоновых команд нет.")
            check("/agents", "Активных субагентов нет.")
            check("/rename native-smoke", "Имя изменено")
            check("/goal", "Цель не задана")
            assert "fixture-shell" in check("!echo fixture-shell", "exit 0")
            write = ("Set-Content -LiteralPath 'forbidden.txt' -Value 'test' -ErrorAction Stop"
                     if WINDOWS else "echo test > forbidden.txt")
            result = check("!" + write, "exit ")
            assert "exit 0" not in result and not (self.work / "forbidden.txt").exists()
        elif case == "modes":
            post("/permissions")
            picker = self.shown("Профиль")
            self.api.press(picker, 1)
            self.shown("принял настройки")
            for command in ["/persistent on", "/fast on"]:
                start = len(self.api.ops)
                post(command)
                self.shown("принял настройки", start)
            start = len(self.api.ops)
            post("/status")
            panel = self.shown("Профиль", start)[1]["text"]
            assert "persistent" in panel and "Fast on" in panel and ":workspace" in panel
            post("fixture-settings")
            self.shown("answer-fixture-settings")
            assert any(tier == "priority" for _, _, tier in self.api.requests)
        elif case in ("child_approval", "child_replay"):
            self.api.child_approval = True
            message = post("fixture-child")
            op = self.shown("Запрос разрешения")
            if case == "child_replay":
                self.stop()
                start = len(self.api.ops)
                self.start()
                op = self.shown("Запрос разрешения", start)
            assert "субагент" in op[1]["text"].lower()
            assert "cctg-fixture" in op[1]["text"]
            assert op[1]["reply_parameters"]["message_id"] == message
            self.api.press(op, 1)
            self.shown("Отклонено")
            assert not any("cctg-fixture" in item for item in self.api.outputs)
            post("/agents")
            self.shown("Активных субагентов нет.")
        elif case == "child":
            post("fixture-child")
            self.shown("/root/smoke")
            self.shown("after-tool")
            self.shown("child-result")
            assert any("/root/smoke" in out for out in self.api.outputs)
            assert not any("unsupported call" in out for out in self.api.outputs)
        elif case == "error":
            post("fixture-error")
            self.shown("с ошибкой")
            post("fixture-after")
            self.shown("answer-fixture-after")
        elif case in ("interrupt", "steer", "queue"):
            post("fixture-long")
            self.wait(lambda: any("fixture-long" in a for a, _, _ in self.api.requests), "active turn")
            if case == "interrupt":
                post("/interrupt")
                self.shown("interrupt")
            elif case == "steer":
                post("fixture-injection")
                self.shown("answer-fixture-injection")
                assert b"fixture-injection" in ui.output
            else:
                post("/queue fixture-next")
                self.shown("answer-fixture-long")
                self.shown("answer-fixture-next")
        assert len(self.api.topics) == 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    name = "cctg.exe" if WINDOWS else "cctg"
    parser.add_argument("--cctg", default=str(REPO / "target/debug" / name))
    parser.add_argument("--codex", default="codex.exe" if WINDOWS else "codex")
    parser.add_argument("--claude", default="claude.exe" if WINDOWS else "claude")
    parser.add_argument("--hold", type=float, default=0, help="seconds before pressing a decision")
    parser.add_argument("cases", nargs="+", choices=[
        "turn", "restart", "image", "approval", "replay", "upload", "question", "compact",
        "modes", "child", "error", "interrupt", "steer", "queue", "mixed", "shell",
        "attach", "headless", "commands", "unconfigured", "local_decision", "queued_approval", "steered_approval",
        "background", "stop_background", "stream", "redact", "claude_approval", "expiry",
        "cold_replay", "headless_unsupported", "tls", "deleted_parent", "tool", "pending_attach",
        "album", "outside", "document", "patch", "allow", "grant", "goals", "proxy", "child_approval", "child_replay",
        "topic_change", "cold_topic_change", "review", "shell_errors",
    ])
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are active")
    # Codex on Unix refuses to provision its sandbox helper when CODEX_HOME
    # lives in the system temp directory. A private sibling under HOME keeps
    # the test installation entirely separate from real CLI state.
    parent = None if WINDOWS else Path.home()
    for case in args.cases:
        with tempfile.TemporaryDirectory(prefix=".cctg-native-", dir=parent) as directory:
            with contextlib.closing(Lab(Path(directory), args)) as lab:
                lab.scenario(case, args)
                print("PASS", case, flush=True)


if __name__ == "__main__":
    main()
