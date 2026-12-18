"""Opt-in Codex file-update test with real npm packages and loopback-only feeds."""

import argparse
import base64
import contextlib
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

from control_bot import Bots, Panel
from smoke import Lab, Terminal, WINDOWS

SUFFIX = "arm64" if platform.machine().lower() in ("aarch64", "arm64") else "x64"
OS = {"darwin": "darwin", "win32": "win32", "linux": "linux"}[sys.platform]
PLATFORM = OS + "-" + SUFFIX
TRIPLE = ("aarch64" if SUFFIX == "arm64" else "x86_64") + {
    "darwin": "-apple-darwin", "win32": "-pc-windows-msvc", "linux": "-unknown-linux-musl",
}[OS]
EXT = ".exe" if WINDOWS else ""


def hash_file(path, algorithm="sha256"):
    digest = hashlib.new(algorithm)
    with path.open("rb") as src:
        for chunk in iter(lambda: src.read(65536), b""):
            digest.update(chunk)
    return digest


def npm_install(prefix, packages, version):
    """Populate only a new temporary prefix. No npm scripts or global changes."""
    root = (prefix if WINDOWS else prefix / "lib") / "node_modules/@openai/codex"
    target = root / f"node_modules/@openai/codex-{PLATFORM}"
    for tag, dest in [(version, root), (f"{version}-{PLATFORM}", target)]:
        archive = packages / f"{tag}.tgz"
        manifest = json.loads((packages / f"{tag}.json").read_bytes())
        assert manifest["name"] == "@openai/codex" and manifest["version"] == tag
        sha = base64.b64encode(hash_file(archive, "sha512").digest()).decode()
        assert manifest["dist"]["integrity"] == "sha512-" + sha
        with tarfile.open(archive, "r:gz") as tgz:
            for entry in tgz:
                path = dest / Path(entry.name).relative_to("package")
                assert entry.isfile() and dest in path.resolve().parents
                path.parent.mkdir(parents=True, exist_ok=True)
                with path.open("xb") as out:
                    shutil.copyfileobj(tgz.extractfile(entry), out)
                if entry.mode & 0o111:
                    path.chmod(0o755)
    native = target / "vendor" / TRIPLE / "bin" / ("codex" + EXT)
    assert native.is_file()
    if WINDOWS:
        # The adapter resolves the executable itself and must never run .cmd.
        (prefix / "codex.cmd").write_text("@exit /b 15\n")
    else:
        (prefix / "bin").mkdir()
        (prefix / "bin/codex").symlink_to(root / "bin/codex.js")
    return root, native


class Feed(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        lab = self.server
        lab.calls.append(self.path)
        obj = lab.files.get(self.path)
        if obj is None:
            self.send_error(404)
            return
        if self.path in lab.corrupt:
            obj = b"wrong bytes"
        self.send_response(200)
        self.send_header("Content-Length", str(len(obj) if isinstance(obj, bytes) else obj.stat().st_size))
        self.end_headers()
        if isinstance(obj, bytes):
            self.wfile.write(obj)
        else:
            with obj.open("rb") as src:
                shutil.copyfileobj(src, self.wfile)


@contextlib.contextmanager
def feeds(args):
    with ThreadingHTTPServer(("127.0.0.1", 0), Feed) as feed:
        asset = f"cctg-{args.tag}-{TRIPLE}{EXT}"
        checksum = hash_file(args.cctg).hexdigest()
        feed.asset = f"/{args.tag}/{asset}"
        feed.wrapper = f"/@openai/codex/-/codex-{args.new}.tgz"
        feed.binary = f"/@openai/codex/-/codex-{args.new}-{PLATFORM}.tgz"
        feed.calls = []
        feed.corrupt = set()
        feed.files = {
            feed.asset: args.cctg,
            f"/{args.tag}/SHA256SUMS": f"{checksum}  {asset}\n".encode(),
            "/@openai%2fcodex/latest": args.packages / f"{args.new}.json",
            f"/@openai%2fcodex/{args.new}-{PLATFORM}": args.packages / f"{args.new}-{PLATFORM}.json",
            feed.wrapper: args.packages / f"{args.new}.tgz",
            feed.binary: args.packages / f"{args.new}-{PLATFORM}.tgz",
        }
        thread = threading.Thread(target=feed.serve_forever, daemon=True)
        thread.start()
        try:
            yield feed
        finally:
            feed.shutdown()
            thread.join()


def buttons(op):
    return [b for row in op[1].get("reply_markup", {}).get("inline_keyboard", []) for b in row]


def check(lab, args, feed, root, native, panel):
    api = lab.api
    if args.panel:
        api.server.desk = panel
        api.server.RequestHandlerClass = Bots
        lab.start(CCTG_CONTROL_BOT_TOKEN=panel.bot_token)
        panel.command()
    else:
        lab.start()
    desk = panel if args.panel else api
    adapter = lab.home / ("cctg" + EXT)
    shutil.copy2(args.adapter, adapter)
    lab.env.update(CCTG_CODEX_TEST_PORT=str(feed.server_port),
                   CCTG_RELEASE_BASE_URL=f"http://127.0.0.1:{feed.server_port}")
    lab.env.pop("CCTG_CODEX")
    lab.env["PATH"] = str(lab.base / ("npm" if WINDOWS else "npm/bin")) + os.pathsep + lab.env["PATH"]
    ui = Terminal([str(adapter), "codex", "--", "--no-alt-screen"], lab.work, lab.env)
    lab.terminals.append(ui)

    def shown(text, start=0, label=None, seconds=100):
        def find():
            return next((op for op in reversed(desk.ops[start:])
                         if text in op[1].get("text", "") and
                         (not label or any(label in b["text"] for b in buttons(op)))), None)
        try:
            item = lab.wait(find, f"{text} / {label}", seconds)
        except TimeoutError:
            print("Feed calls", feed.calls)
            print("Recent screens", [(op[1].get("text", "")[:400], [b["text"] for b in buttons(op)])
                                     for op in desk.ops[-12:]])
            raise
        print(item[1].get("text", "")[:430], [b["text"] for b in buttons(item)], flush=True)
        return item

    def press(op, label, twice=False):
        i = next(i for i, button in enumerate(buttons(op)) if label in button["text"])
        start = len(desk.ops)
        desk.press(op, i)
        if twice:
            desk.press(op, i)
        return start

    def version(program):
        return subprocess.check_output([str(program), "--version"], env=lab.env, cwd=lab.home, timeout=15).strip()

    check_cli = "Проверить Codex CLI"
    update = "Обновить все клиенты (1)" if args.panel else "⬆️ Обновить"
    screen = shown(f"→ {args.tag}", label=update, seconds=45)
    assert not feed.calls, "no automatic fetch"
    assert not any("Обновить Codex CLI" in b["text"] for b in buttons(screen))
    if args.panel:
        assert not api.topics
        ui.enter("fixture-approval")
        lab.wait(lambda: b"cctg-fixture" in ui.output, "terminal approval")
    else:
        api.submit("fixture-approval")
        approval = lab.shown("Запрос разрешения")
    before = hash_file(adapter).digest(), hash_file(native).digest()
    assert version(native) == f"codex-cli {args.old}".encode()

    if not args.panel:
        feed.corrupt.add(feed.asset)
        start = press(screen, update, twice=True)
        screen = shown("ошибка контрольной суммы", start, update)
        assert feed.calls.count(feed.asset) == 1
        assert before == (hash_file(adapter).digest(), hash_file(native).digest())
        feed.corrupt.clear()

    # No CLI query, even when it would have offered a different version.
    screen = shown(f"→ {args.tag}", label=update)
    start = press(screen, update, twice=True)
    screen = shown(f"установлено {args.tag}", start, check_cli)
    assert not any("Обновить" in button["text"] for button in buttons(screen))
    assert not any("@openai" in path for path in feed.calls)
    assert feed.calls.count(feed.asset) == (1 if args.panel else 2)
    assert hash_file(native).digest() == before[1]
    assert hash_file(adapter).digest() == hash_file(args.cctg).digest()
    assert version(adapter) == version(args.cctg)
    assert hash_file(lab.home / ("cctg.old" + EXT)).digest() == before[0]
    assert not api.outputs
    print("PASS one cctg action without CLI check or npm traffic", flush=True)

    def cli_offer(screen):
        start = press(screen, check_cli)
        result = shown(f"{args.old} → {args.new}", start, "Обновить Codex CLI")
        assert "со следующего запуска" in result[1]["text"]
        return result

    screen = cli_offer(screen)
    if not args.panel:
        feed.corrupt.add(feed.wrapper)
        start = press(screen, "Обновить Codex CLI", twice=True)
        screen = shown("ошибка контрольной суммы", start, check_cli)
        assert feed.calls.count(feed.wrapper) == 1
        assert hash_file(native).digest() == before[1]
        feed.corrupt.clear()
        screen = cli_offer(screen)
        print("PASS both checksum failures, no file change, no duplicate", flush=True)

    start = press(screen, "Обновить Codex CLI", twice=True)
    screen = shown(f"установлено {args.new}", start, check_cli, 210)
    assert "со следующего запуска" in screen[1]["text"]
    assert not any("Обновить" in b["text"] for b in buttons(screen))
    assert feed.calls.count(feed.binary) == 1 and not api.outputs
    assert version(native) == f"codex-cli {args.new}".encode()
    backup, = root.parent.glob(f".cctg-codex-{args.old}-*")
    assert hash_file(backup / native.relative_to(root)).digest() == before[1]
    assert json.loads((root / "package.json").read_bytes())["version"] == args.new
    assert json.loads((backup / "package.json").read_bytes())["version"] == args.old
    start = press(screen, check_cli)
    screen = shown(f"установлено {args.new}", start, check_cli)
    assert not any("Обновить" in b["text"] for b in buttons(screen))
    assert feed.calls.count(feed.binary) == 1
    if args.panel:
        assert not api.topics and not panel.find("Запрос разрешения")
        ui.escape()
        time.sleep(2)
        ui.enter("fixture-terminal")
        lab.wait(lambda: b"response-from-terminal" in ui.output, "same TUI after updates")
        assert not api.topics
    else:
        api.press(approval, 1)
        lab.shown("interrupt")
        assert not api.outputs
        ui.enter("fixture-terminal")
        lab.shown("response-from-terminal")
        api.submit("fixture-telegram")
        lab.shown("response-from-app-server")
        assert len(api.topics) == 1 and len(list((lab.agent / "codex").glob("*.lock"))) == 1
        assert any("fixture-terminal" in items and "fixture-telegram" in items for items, _, _ in api.requests)
        # Exit our own terminal normally before resuming the same thread.
        thread, = (lab.agent / "codex").glob("*.lock")
        lab.terminals.pop().close()
        index = len(api.ops)
        resumed = Terminal([str(adapter), "codex", "--", "--no-alt-screen", "resume", thread.stem],
                           lab.work, lab.env)
        lab.terminals.append(resumed)
        screen = shown("", index, check_cli)
        index = press(screen, check_cli)
        screen = shown(f"Codex CLI {args.new} (актуально)", index, check_cli)
        assert f"cctg {args.tag} (актуально)" in screen[1]["text"]
        assert not any("Обновить" in b["text"] for b in buttons(screen))
        api.submit("fixture-resumed")
        lab.shown("answer-fixture-resumed", index)
        assert len(api.topics) == 1
        assert list((lab.agent / "codex").glob("*.lock")) == [thread]
        print("PASS both versions active after a normal resume of the same thread", flush=True)
    print("PASS both files, backups, repeated presses, live approval and one thread", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--adapter", type=Path, required=True, help="update-capable older debug build")
    parser.add_argument("--cctg", type=Path, required=True, help="newer debug build, also the hub")
    parser.add_argument("--packages", type=Path, required=True, help="pinned npm tarballs and metadata")
    parser.add_argument("--tag", default="v0.2.15")
    parser.add_argument("--old", default="0.177.1")
    parser.add_argument("--new", default="0.179.0")
    parser.add_argument("--panel", action="store_true")
    args = parser.parse_args()
    if args.cctg.stat().st_size > 64 << 20:
        parser.error("build a smaller test release with CARGO_PROFILE_DEV_STRIP=symbols")
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    with tempfile.TemporaryDirectory(prefix=".cctg-up-", dir=None if WINDOWS else Path.home()) as base:
        base = Path(base)
        root, native = npm_install(base / "npm", args.packages, args.old)
        args.codex = str(native)
        with contextlib.closing(Lab(base, args)) as lab, feeds(args) as feed, contextlib.closing(Panel()) as panel:
            check(lab, args, feed, root, native, panel)


if __name__ == "__main__":
    main()
