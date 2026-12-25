"""The pro TUI's real child process is OUR bridge, not upstream's.

The child is launched exactly as the TUI launches it (``python -m
muse_cli_bridge``). A ``sitecustomize.py`` on its PYTHONPATH injects an offline
engine and a spy runner before the module starts, so no credential, gateway or
``muse-cli`` process is involved. What is exercised here is the shipped entry
point, the 53-method initialize response and the fail-closed approval gate.
"""

from __future__ import annotations

import asyncio
import json
import os
import sys
from pathlib import Path

SRC = Path(__file__).resolve().parents[1] / "src"
SECRET = "hatch_sess=DO_NOT_ECHO_123"

# Written into tmp_path as sitecustomize.py. Doubled braces keep the outer
# .format() from eating the dict/set literals in the bootstrap source.
_SITECUSTOMIZE = '''
import asyncio
from pathlib import Path

import muse_cli_bridge.cli as cli
from muse_cli_bridge import tui_bridge
from muse_cli_bridge.models import Health

MARKER = Path({marker!r})


class FakeEngine:
    name = "fake"

    def capabilities(self):
        return frozenset({{"chat", "goals"}})

    async def health(self):
        return Health(status="ok", detail="")

    async def close(self):
        return None


cli._all_engines = lambda: {{"noise": FakeEngine()}}


class SpyRunner:
    async def run(self, command, args, timeout=None):
        if command == "history":
            # open() does a best-effort history read; no CLI is involved.
            return {{"messages": []}}
        MARKER.write_text("runner-called", encoding="utf-8")
        return {{"ok": True}}


tui_bridge.CliRunner = SpyRunner


async def no_spawn(*args, **kwargs):
    # `open` may try a best-effort history read; offline it simply fails soft.
    if len(args) > 1 and args[1] == "history":
        raise RuntimeError("offline history unavailable")
    MARKER.write_text("spawn-called", encoding="utf-8")
    raise RuntimeError("no subprocess may be spawned before approval")


asyncio.create_subprocess_exec = no_spawn
'''


# A child whose real NoiseTransport sees a 502, wakes, then answers chat. The
# low-level curl/websocket seams are faked; the engine, the retry loop and the
# bridge request path are the shipped ones.
_WAKE_SITECUSTOMIZE = '''
import asyncio
import json
from pathlib import Path

import muse_cli_bridge.cli as cli
from muse_cli_bridge import tui_bridge
from muse_cli_bridge.engines import noise as mod

MARKER = Path({marker!r})
WAKE_MARKER = Path({wake_marker!r})
mod._WAKE_DELAYS = (0, 0, 0)
mod.VM_STATE_PATH = MARKER.parent / "vm_id"


class FakeSession:
    def send_bytes(self, *a, **k):
        return None

    def recv(self, *a, **k):
        return b"message2", 0

    def close(self):
        return None


class FakeNoise:
    handshake_finished = True

    def write_message(self, _payload):
        return b"noise"

    def read_message(self, _payload):
        return None


STATE = {{"attempts": 0}}


async def fake_auth(self, cookies):
    self._access_token = "fake-access-token"
    return "vm1", "fake-hatch-token"


async def fake_open(self, url):
    STATE["attempts"] += 1
    if STATE["attempts"] == 1:
        raise RuntimeError("Refused WebSocket upgrade: 502")
    return FakeSession()


async def fake_wake(self, vm_id, cookies):
    WAKE_MARKER.write_text("woke", encoding="utf-8")
    return True


async def fake_send(self, payload):
    return {{"status": 200, "text": "awake reply"}}


async def fake_request(self, method, body=None, query=None, timeout=None):
    if method == "chat.history":
        return json.dumps({{"ok": True, "result": {{"chat_events": []}}}}).encode()
    if method == "activity.list":
        return json.dumps({{"ok": True, "result": {{"days": []}}}}).encode()
    if method in ("chat.stream", "chat.send"):
        return json.dumps({{"ok": True, "text": "awake reply"}}).encode()
    return b"{{}}"

mod.NoiseTransport._authenticate = fake_auth
mod.NoiseTransport._open_websocket = fake_open
mod.NoiseTransport._wake_vm = fake_wake
mod.NoiseTransport.send = fake_send
mod.NoiseTransport._request = fake_request
mod._new_initiator = lambda _seed: FakeNoise()

engine = mod.NoiseEngine(cookie_path=Path({cookies!r}))
cli._all_engines = lambda: {{"noise": engine}}


class SpyRunner:
    async def run(self, command, args, timeout=None):
        if command == "history":
            # open() does a best-effort history read; no CLI is involved.
            return {{"messages": []}}
        MARKER.write_text("runner-called", encoding="utf-8")
        return {{"ok": True}}


tui_bridge.CliRunner = SpyRunner


async def no_spawn(*a, **k):
    if len(a) > 1 and a[1] == "history":
        raise RuntimeError("offline history unavailable")
    MARKER.write_text("spawn-called", encoding="utf-8")
    raise RuntimeError("no subprocess may be spawned")


asyncio.create_subprocess_exec = no_spawn
'''


async def _request(proc: asyncio.subprocess.Process, payload: dict) -> dict:
    """Send one frame, skipping pushed events until the matching response."""
    proc.stdin.write(json.dumps(payload).encode("utf-8") + b"\n")
    await proc.stdin.drain()
    while True:
        line = await asyncio.wait_for(proc.stdout.readline(), timeout=10)
        assert line, "bridge child closed stdout before answering"
        frame = json.loads(line)
        if "id" in frame:
            return frame
        # Events (message/draft/thinking/idle) are unsolicited; keep reading.


async def test_real_child_process_exposes_our_bridge_and_gates_raw(tmp_path: Path) -> None:
    from muse_cli_bridge.tui_bridge import METHODS

    marker = tmp_path / "spawned.txt"
    (tmp_path / "sitecustomize.py").write_text(
        _SITECUSTOMIZE.format(marker=str(marker)), encoding="utf-8"
    )
    env = {
        **os.environ,
        "PYTHONPATH": os.pathsep.join([str(tmp_path), str(SRC)]),
        "HOME": str(tmp_path),
        "PYTHONUNBUFFERED": "1",
    }
    proc = await asyncio.create_subprocess_exec(
        sys.executable,
        "-m",
        "muse_cli_bridge",
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        env=env,
        cwd=str(SRC.parent),
    )
    try:
        ready = json.loads(await asyncio.wait_for(proc.stdout.readline(), timeout=10))
        assert ready["event"] == "ready"
        assert ready["data"]["demo"] is False

        init = await _request(proc, {"id": 1, "method": "initialize", "params": {}})
        assert "error" not in init
        assert init["result"]["engine"] == "fake"
        assert init["result"]["methods"] == list(METHODS)
        assert len(init["result"]["methods"]) == 53

        # First boot: the four upstream names that have no muse-cli subcommand
        # are answered locally by the shipped process. The child's
        # create_subprocess_exec is a no_spawn tripwire, so any delegation here
        # would write the marker and fail these assertions.
        connect = await _request(proc, {"id": 10, "method": "connect", "params": {}})
        assert "error" not in connect
        assert connect["result"]["vm_id"] == ""
        assert connect["result"]["chat"] == {"session_id": None, "title": "main chat"}
        assert connect["result"]["identity"] == {"name": "fake"}

        sessions = await _request(proc, {"id": 11, "method": "sessions", "params": {}})
        assert "error" not in sessions
        assert sessions["result"] == {"sessions": []}

        opened = await _request(
            proc,
            {"id": 12, "method": "open", "params": {"session_id": "s1"}},
        )
        assert "error" not in opened
        assert opened["result"]["chat"] == {"session_id": "s1", "title": "main chat"}
        assert opened["result"]["messages"] == []

        login = await _request(proc, {"id": 13, "method": "login", "params": {}})
        assert "error" not in login
        assert {"ok", "authenticated", "sources"} <= set(login["result"])
        assert SECRET not in json.dumps([connect, sessions, opened, login])
        assert not marker.exists(), "a first-boot method reached a subprocess"

        # A raw call to an unknown/unapproved route is mutating (fail closed):
        # it returns a pending approval and never reaches the runner or a child.
        raw = await _request(
            proc,
            {
                "id": 2,
                "method": "raw",
                "params": {
                    "method": "not.a.real.method",
                    "body": {"token": SECRET},
                    "params": {"cookie": SECRET},
                    "timeout": 5,
                },
            },
        )
        assert "error" not in raw
        result = raw["result"]
        assert result["status"] == "pending"
        assert isinstance(result["approval_id"], str) and result["approval_id"]
        assert not marker.exists(), "a spawn/run occurred before approval"
        assert SECRET not in json.dumps(raw)

        await _request(proc, {"id": 3, "method": "shutdown", "params": {}})
        assert await asyncio.wait_for(proc.wait(), timeout=10) == 0
        stderr = (await proc.stderr.read()).decode("utf-8", "replace")
        assert SECRET not in stderr
    finally:
        if proc.returncode is None:
            proc.kill()
            await proc.wait()


async def test_real_child_send_reaches_engine_wake_without_cli(tmp_path: Path) -> None:
    """The shipped bridge must route chat through our engine, not muse-cli."""
    from muse_cli_bridge.tui_bridge import METHODS

    marker = tmp_path / "spawned.txt"
    wake_marker = tmp_path / "woke.txt"
    cookies = tmp_path / "cookies.txt"
    cookies.write_text(
        "#HttpOnly_muse.ai\tTRUE\t/\tTRUE\t0\thatch_sess\tFAKE_VALUE\n",
        encoding="utf-8",
    )
    cookies.chmod(0o600)
    (tmp_path / "sitecustomize.py").write_text(
        _WAKE_SITECUSTOMIZE.format(
            marker=str(marker), wake_marker=str(wake_marker), cookies=str(cookies)
        ),
        encoding="utf-8",
    )
    env = {
        **os.environ,
        "PYTHONPATH": os.pathsep.join([str(tmp_path), str(SRC)]),
        "HOME": str(tmp_path),
        "PYTHONUNBUFFERED": "1",
    }
    proc = await asyncio.create_subprocess_exec(
        sys.executable,
        "-m",
        "muse_cli_bridge",
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        env=env,
        cwd=str(SRC.parent),
    )
    try:
        ready = json.loads(await asyncio.wait_for(proc.stdout.readline(), timeout=10))
        assert ready["event"] == "ready"

        init = await _request(proc, {"id": 1, "method": "initialize", "params": {}})
        assert init["result"]["methods"] == list(METHODS)
        assert init["result"]["engine"] == "noise"

        frame = await _request(proc, {"id": 2, "method": "send", "params": {"text": "ping"}})
        assert "error" not in frame, frame
        assert frame["result"]["sent"] is True
        assert isinstance(frame["result"]["baseline"], int)
        assert wake_marker.read_text(encoding="utf-8") == "woke"
        assert not marker.exists(), "send reached a runner or a subprocess"
        assert "fake-hatch-token" not in json.dumps(frame)
        assert "fake-access-token" not in json.dumps(frame)

        await _request(proc, {"id": 3, "method": "shutdown", "params": {}})
        assert await asyncio.wait_for(proc.wait(), timeout=10) == 0
    finally:
        if proc.returncode is None:
            proc.kill()
            await proc.wait()


def test_send_events_use_transcript_seqs_not_bridge_local_counter() -> None:
    """Pushed user/assistant rows must sort after history in the TUI."""
    from muse_cli_bridge import tui_bridge
    from muse_cli_bridge.models import Chunk, Health

    class Engine:
        name = "fake"

        def capabilities(self):
            return frozenset({"chat"})

        async def health(self):
            return Health(status="ok", detail="")

        async def chat(self, _req):
            yield Chunk(kind="final", text="OK", data={"seq": 928})

        async def close(self):
            return None

    class Runner:
        async def run(self, command, args, timeout=None):
            if command == "history":
                return {"messages": [{"seq": 926, "role": "user", "text": "old"}]}
            return {}

    pushed: list[dict] = []
    bridge = tui_bridge.TuiBridge(
        engine=Engine(),
        cli_runner=Runner(),
        event_sink=lambda frame: pushed.append(frame),
    )
    asyncio.run(bridge.handle({"id": 1, "method": "open", "params": {"session_id": "s1"}}))
    pushed.clear()
    result = asyncio.run(
        bridge.handle({"id": 2, "method": "send", "params": {"text": "hi"}})
    )
    assert result["result"]["sent"] is True
    rows = [
        (frame["event"], frame["data"]["message"]["seq"])
        for frame in pushed
        if frame["event"] in {"message", "draft"}
    ]
    assert rows == [("message", 927), ("draft", 928), ("message", 928)]
