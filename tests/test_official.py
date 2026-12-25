import asyncio
from pathlib import Path

from muse_cli_bridge.models import ChatRequest

# Read once at import time: async tests must not do blocking file I/O.
_MSP_LINES = Path("tests/fixtures/msp_echo.jsonl").read_text(encoding="utf-8")


def _async_lines(text: str):
    async def gen():
        for line in text.splitlines():
            yield line + "\n"

    return gen()


def _fake_proc(proc):
    async def factory(*args, **kwargs):
        return proc

    return factory


async def test_chat_streams_from_fake_subprocess(monkeypatch):
    from muse_cli_bridge.engines.official import OfficialCliEngine
    lines = _MSP_LINES

    class FakeProc:
        stdout = _async_lines(lines)

        async def wait(self):
            return 0

        def terminate(self):
            pass

        async def communicate(self):
            return b"", b""

    monkeypatch.setattr(asyncio, "create_subprocess_exec", _fake_proc(FakeProc()))
    eng = OfficialCliEngine(muse_bin="/fake/muse")
    chunks = [c async for c in eng.chat(ChatRequest(messages=[{"role": "user", "content": "hi"}]))]
    assert any(c.kind == "final" for c in chunks)


async def test_nonzero_exit_yields_error_chunk(monkeypatch):
    from muse_cli_bridge.engines.official import OfficialCliEngine
    lines = _MSP_LINES

    class FakeProc:
        stdout = _async_lines(lines)

        async def wait(self):
            return 3

        def terminate(self):
            pass

        async def communicate(self):
            return b"", b""

    monkeypatch.setattr(asyncio, "create_subprocess_exec", _fake_proc(FakeProc()))
    eng = OfficialCliEngine(muse_bin="/fake/muse")
    chunks = [c async for c in eng.chat(ChatRequest(messages=[{"role": "user", "content": "hi"}]))]
    assert any(c.kind == "error" and c.data["exit_code"] == 3 for c in chunks)


async def test_chat_uses_devnull_for_stderr(monkeypatch):
    from muse_cli_bridge.engines.official import OfficialCliEngine
    lines = _MSP_LINES

    class FakeProc:
        stdout = _async_lines(lines)

        async def wait(self):
            return 0

        def terminate(self):
            pass

    captured = {}

    async def fake_exec(*args, **kwargs):
        captured.update(kwargs)
        return FakeProc()

    monkeypatch.setattr(asyncio, "create_subprocess_exec", fake_exec)
    eng = OfficialCliEngine(muse_bin="/fake/muse")
    chunks = [c async for c in eng.chat(ChatRequest(messages=[{"role": "user", "content": "hi"}]))]
    assert chunks
    assert captured["stderr"] == asyncio.subprocess.DEVNULL


async def test_health_uses_auth_env_override_when_auth_path_omitted(tmp_path, monkeypatch):
    from muse_cli_bridge.engines.official import OfficialCliEngine
    fake_bin = tmp_path / "muse"
    fake_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fake_bin.chmod(0o700)

    auth = tmp_path / "auth.json"
    auth.write_text("{}", encoding="utf-8")
    auth.chmod(0o600)
    monkeypatch.setenv("MUSE_CLI_BRIDGE_AUTH_PATH", str(auth))

    eng = OfficialCliEngine(muse_bin=str(fake_bin))
    assert (await eng.health()).status == "ok"


async def test_health_unavailable_when_binary_missing(tmp_path, monkeypatch):
    from muse_cli_bridge.engines.official import OfficialCliEngine
    auth = tmp_path / "auth.json"
    auth.write_text("{}", encoding="utf-8")
    auth.chmod(0o600)
    monkeypatch.setenv("MUSE_CLI_BRIDGE_AUTH_PATH", str(auth))

    eng = OfficialCliEngine(muse_bin=str(tmp_path / "no-such-muse"))
    health = await eng.health()
    assert health.status == "unavailable"
    assert health.detail == "muse CLI binary not found"


async def test_health_missing_auth_when_binary_present_but_auth_absent(tmp_path, monkeypatch):
    from muse_cli_bridge.engines.official import OfficialCliEngine
    fake_bin = tmp_path / "muse"
    fake_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fake_bin.chmod(0o700)
    monkeypatch.setenv("MUSE_CLI_BRIDGE_AUTH_PATH", str(tmp_path / "missing-auth.json"))

    eng = OfficialCliEngine(muse_bin=str(fake_bin))
    health = await eng.health()
    assert health.status == "missing_auth"
    assert health.detail == "run: muse login"


# --- final review: credential mode + bounded close ---------------------------


async def test_health_degraded_when_auth_mode_is_loose(tmp_path, monkeypatch):
    """Finding 3: a 0644 auth.json must not report ok, and no value may leak."""
    from muse_cli_bridge.engines.official import OfficialCliEngine
    fake_bin = tmp_path / "muse"
    fake_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fake_bin.chmod(0o700)
    auth = tmp_path / "auth.json"
    auth.write_text('{"token": "SUPERSECRET_AUTH_TOKEN"}', encoding="utf-8")
    auth.chmod(0o644)
    monkeypatch.setenv("MUSE_CLI_BRIDGE_AUTH_PATH", str(auth))

    health = await OfficialCliEngine(muse_bin=str(fake_bin)).health()
    assert health.status == "degraded"
    assert "0600" in health.detail
    assert "SUPERSECRET" not in str(health)


async def test_close_kills_process_after_wait_timeout(monkeypatch):
    """Finding 4: a stalled child is killed and reaped after a bounded wait."""
    from muse_cli_bridge.engines import official as official_module

    monkeypatch.setattr(official_module, "_CLOSE_TIMEOUT", 0.01)

    class StallProc:
        def __init__(self) -> None:
            self.killed = False
            self.waits = 0

        async def wait(self) -> int:
            self.waits += 1
            if self.waits == 1:
                await asyncio.Event().wait()
            return 0

        def terminate(self) -> None:
            pass

        def kill(self) -> None:
            self.killed = True

    proc = StallProc()
    eng = official_module.OfficialCliEngine(muse_bin="/fake/muse")
    eng._proc = proc

    # Outer guard keeps a pre-fix (unbounded wait) RED fast instead of hanging.
    await asyncio.wait_for(eng.close(), timeout=1)
    assert proc.killed is True
    assert proc.waits == 2
    assert eng._proc is None
