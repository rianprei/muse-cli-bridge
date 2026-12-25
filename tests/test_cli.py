from __future__ import annotations

import asyncio
import io
import json
import os
import sys
from pathlib import Path

import pytest
from fastapi.testclient import TestClient
from muse_cli_bridge.cli import main
from muse_cli_bridge.engines.official import OfficialCliEngine
from muse_cli_bridge.errors import BridgeError, EngineUnavailable
from muse_cli_bridge.models import Chunk, Health
from muse_cli_bridge.server import create_app

# Planted in exception messages and malformed frames: must never reach stdout,
# stderr or an HTTP/MCP error frame.
SECRET = "hatch_sess=SUPERSECRET_VALUE_123"
ADMIN_KEY = "m2a-SUPERSECRET_ADMIN_KEY_456"

# A fake credential file holding obvious placeholders. ``doctor`` must report
# metadata about this file but never its contents.
fake_cookie_path = str(Path(__file__).parent / "fixtures" / "fake_cookies.txt")


class FakeEngine:
    """Minimal Engine double: emits a delta, a final chunk and closes cleanly."""

    name = "fake"

    def capabilities(self) -> frozenset[str]:
        return frozenset({"chat"})

    async def health(self) -> Health:
        return Health(status="ok", detail="fake engine healthy")

    async def chat(self, req):
        yield Chunk(kind="text_delta", text="partial text")
        yield Chunk(kind="final", text="final answer")

    async def close(self) -> None:
        return None


def test_exec_text_prints_final_text(monkeypatch):
    from muse_cli_bridge.cli import main
    monkeypatch.setattr("muse_cli_bridge.cli._engine_for", lambda name: FakeEngine())
    assert main(["exec", "hello"]) == 0


def test_engine_for_wires_noise_and_cdp():
    """Finding 1: the factory seam must construct all three engines lazily."""
    from muse_cli_bridge.cli import _engine_for
    from muse_cli_bridge.engines.cdp import CdpEngine
    from muse_cli_bridge.engines.noise import NoiseEngine

    assert isinstance(_engine_for("official"), OfficialCliEngine)
    assert isinstance(_engine_for("noise"), NoiseEngine)
    assert isinstance(_engine_for("cdp"), CdpEngine)


def test_doctor_never_prints_secret_values(capsys, monkeypatch):
    monkeypatch.setenv("MUSE_CLI_BRIDGE_COOKIE_PATH", fake_cookie_path)
    assert main(["doctor"]) == 0
    out = capsys.readouterr().out
    assert "hatch_sess" not in out and "S1" not in out
    assert "official" in out and "noise" in out and "cdp" in out


def test_doctor_probes_wired_noise_and_cdp_engines(capsys, monkeypatch, tmp_path):
    """Finding 1: valid credentials must reach real health(), not 'not wired up'."""
    cookie = tmp_path / "cookies.txt"
    cookie.write_text("hatch_sess=PLACEHOLDER_COOKIE_VALUE\n", encoding="utf-8")
    cookie.chmod(0o600)
    cdp_dir = tmp_path / "cdp-data"
    cdp_dir.mkdir()
    accounts = cdp_dir / "accounts.json"
    accounts.write_text("[]", encoding="utf-8")
    accounts.chmod(0o600)
    monkeypatch.setenv("MUSE_CLI_BRIDGE_COOKIE_PATH", str(cookie))
    monkeypatch.setenv("MUSE_CLI_BRIDGE_CDP_DATA_DIR", str(cdp_dir))

    assert main(["doctor"]) == 0
    out = capsys.readouterr().out
    assert "noise: ok" in out
    assert "cdp: ok" in out
    assert "not wired up yet" not in out
    assert "PLACEHOLDER_COOKIE_VALUE" not in out


def test_exec_text_prints_only_final_text(capsys, monkeypatch):
    monkeypatch.setattr("muse_cli_bridge.cli._engine_for", lambda name: FakeEngine())
    assert main(["exec", "hello"]) == 0
    out = capsys.readouterr().out
    assert "final answer" in out
    assert "partial text" not in out


def test_exec_json_prints_one_line_per_chunk(capsys, monkeypatch):
    monkeypatch.setattr("muse_cli_bridge.cli._engine_for", lambda name: FakeEngine())
    assert main(["exec", "--json", "hello"]) == 0
    lines = [json.loads(line) for line in capsys.readouterr().out.splitlines()]
    assert lines == [
        {"kind": "text_delta", "text": "partial text", "data": {}},
        {"kind": "final", "text": "final answer", "data": {}},
    ]


def test_doctor_reports_engine_health_status(capsys, monkeypatch, tmp_path):
    cookie = tmp_path / "cookies.txt"
    cookie.write_text("placeholder\n", encoding="utf-8")
    cookie.chmod(0o600)
    monkeypatch.setenv("MUSE_CLI_BRIDGE_COOKIE_PATH", str(cookie))
    monkeypatch.setattr("muse_cli_bridge.cli._engine_for", lambda name: FakeEngine())
    assert main(["doctor"]) == 0
    assert "noise: ok" in capsys.readouterr().out


def test_exec_unknown_engine_reports_clean_error(capsys):
    code = main(["exec", "hi", "--engine", "nope"])
    assert code != 0
    err = capsys.readouterr().err
    # Fixed, status-keyed message: no arbitrary exception text is echoed.
    assert "engine unavailable" in err
    assert "Traceback" not in err


# --- Task 10: route / serve / chat -----------------------------------------


class _NamedEngine(FakeEngine):
    """FakeEngine with a stable name, capability set and a close counter."""

    def __init__(self, name: str, capabilities: set[str]) -> None:
        self.name = name
        self._capabilities = frozenset(capabilities)
        self.closed = 0

    def capabilities(self) -> frozenset[str]:
        return self._capabilities

    async def close(self) -> None:
        self.closed += 1


def _fake_engines() -> dict[str, _NamedEngine]:
    return {
        "noise": _NamedEngine("noise", {"chat", "code", "goals", "ideas", "feed", "sessions"}),
        "cdp": _NamedEngine("cdp", {"chat", "image", "video", "multi_account"}),
        "official": _NamedEngine("official", {"code", "chat"}),
    }


def test_route_explain_reports_muse_ai_default_for_code(capsys, monkeypatch):
    monkeypatch.setattr("muse_cli_bridge.cli._all_engines", _fake_engines, raising=False)
    assert main(["route", "--explain", "refactor this Python function"]) == 0
    assert capsys.readouterr().out.strip() == "noise: default-code"


def test_serve_http_binds_requested_address(capsys, monkeypatch):
    calls: list[tuple[object, dict[str, object]]] = []

    def fake_run(app, **kwargs):
        calls.append((app, kwargs))

    monkeypatch.setattr("uvicorn.run", fake_run)
    monkeypatch.setattr("muse_cli_bridge.cli._all_engines", _fake_engines, raising=False)
    assert main(["serve", "--http", "127.0.0.1:0"]) == 0
    assert len(calls) == 1
    app, kwargs = calls[0]
    assert app is not None
    assert kwargs["host"] == "127.0.0.1"
    assert kwargs["port"] == 0


def test_serve_http_default_bind_is_loopback(monkeypatch):
    kwargs_seen: dict[str, object] = {}

    def fake_run(app, **kwargs):
        kwargs_seen.update(kwargs)

    monkeypatch.setattr("uvicorn.run", fake_run)
    monkeypatch.setattr("muse_cli_bridge.cli._all_engines", _fake_engines, raising=False)
    assert main(["serve"]) == 0
    assert kwargs_seen["host"] == "127.0.0.1"
    assert kwargs_seen["port"] == 8765


def test_chat_default_uses_muse_ai_tui(monkeypatch):
    calls: list[tuple[str, list[str]]] = []

    def fake_execvp(file, argv):
        calls.append((file, argv))

    monkeypatch.setattr("os.execvp", fake_execvp)
    monkeypatch.setattr("shutil.which", lambda name: "/usr/bin/muse-cli" if name == "muse-cli" else None)
    assert main(["chat"]) == 0
    assert calls == [("muse-cli", ["muse-cli", "tui"])]


def test_exec_defaults_to_muse_ai_engine(monkeypatch, capsys):
    from muse_cli_bridge.models import Chunk as _Chunk

    class FakeMuseEngine:
        async def chat(self, req):
            yield _Chunk(kind="final", text="ok")

        async def close(self):
            return None

    def fake_engine_for(name):
        assert name == "noise"
        return FakeMuseEngine()

    monkeypatch.setattr("muse_cli_bridge.cli._engine_for", fake_engine_for)
    assert main(["exec", "ping"]) == 0
    assert capsys.readouterr().out.strip() == "ok"


def test_chat_official_delegates_to_muse_tui(monkeypatch):
    calls: list[tuple[str, list[str]]] = []

    def fake_execvp(file, argv):
        calls.append((file, argv))

    monkeypatch.setattr("os.execvp", fake_execvp)
    assert main(["chat", "--engine", "official"]) == 0
    assert calls == [("muse", ["muse"])]


# --- Task 1: vendored pro TUI launcher --------------------------------------


def test_tui_pro_execs_vendored_app(monkeypatch):
    calls = []
    monkeypatch.setattr("shutil.which", lambda n: "/usr/bin/bun" if n == "bun" else None)
    monkeypatch.setattr("os.execvp", lambda f, a: calls.append((f, a)))
    assert main(["tui", "--pro"]) == 0
    assert calls[0][0] == "/usr/bin/bun"
    assert calls[0][1][1].endswith("muse-tui/src/main.tsx")


def test_tui_pro_env_execs_vendored_app(monkeypatch):
    """``MUSE_TUI_PRO=1`` selects the vendored app without a CLI flag."""
    calls = []
    monkeypatch.setenv("MUSE_TUI_PRO", "1")
    monkeypatch.setattr("shutil.which", lambda n: "/usr/bin/bun" if n == "bun" else None)
    monkeypatch.setattr("os.execvp", lambda f, a: calls.append((f, a)))
    assert main(["tui"]) == 0
    assert calls[0][0] == "/usr/bin/bun"
    assert calls[0][1][1].endswith("muse-tui/src/main.tsx")


def test_chat_pro_execs_vendored_app(monkeypatch):
    """``chat --pro`` bypasses the upstream muse-cli delegation too."""
    calls = []
    monkeypatch.delenv("MUSE_TUI_PRO", raising=False)
    monkeypatch.setattr("shutil.which", lambda n: "/usr/bin/bun" if n == "bun" else None)
    monkeypatch.setattr("os.execvp", lambda f, a: calls.append((f, a)))
    assert main(["chat", "--pro"]) == 0
    assert calls[0][0] == "/usr/bin/bun"
    assert calls[0][1][1].endswith("muse-tui/src/main.tsx")


def test_tui_pro_primes_child_python_to_import_our_bridge(monkeypatch):
    """The TUI child must import muse_cli_bridge, not upstream muse_cli.bridge."""
    from muse_cli_bridge import cli as cli_mod

    calls = []
    monkeypatch.delenv("MUSE_CLI_PYTHON", raising=False)
    monkeypatch.delenv("PYTHONPATH", raising=False)
    monkeypatch.setattr("shutil.which", lambda n: "/usr/bin/bun" if n == "bun" else None)
    monkeypatch.setattr("os.execvp", lambda f, a: calls.append((f, a)))
    assert main(["tui", "--pro"]) == 0
    assert calls
    assert os.environ["MUSE_CLI_PYTHON"] == sys.executable
    assert str(Path(cli_mod.__file__).resolve().parents[1]) in os.environ["PYTHONPATH"]


def test_tui_pro_respects_explicit_python_override(monkeypatch):
    calls = []
    monkeypatch.setenv("MUSE_CLI_PYTHON", "/custom/python")
    monkeypatch.setattr("shutil.which", lambda n: "/usr/bin/bun" if n == "bun" else None)
    monkeypatch.setattr("os.execvp", lambda f, a: calls.append((f, a)))
    assert main(["tui", "--pro"]) == 0
    assert calls
    assert os.environ["MUSE_CLI_PYTHON"] == "/custom/python"


def test_tui_pro_forwards_extra_arguments(monkeypatch):
    calls = []
    monkeypatch.delenv("MUSE_TUI_PRO", raising=False)
    monkeypatch.setattr("shutil.which", lambda n: "/usr/bin/bun" if n == "bun" else None)
    monkeypatch.setattr("os.execvp", lambda f, a: calls.append((f, a)))
    assert main(["tui", "--pro", "--", "--debug"]) == 0
    assert calls[0][1][0] == "/usr/bin/bun"
    assert calls[0][1][1].endswith("muse-tui/src/main.tsx")
    assert calls[0][1][-1] == "--debug"


def test_tui_default_still_delegates_to_muse_cli(monkeypatch):
    """No flag and no env var: ``tui`` keeps the upstream default behavior."""
    calls = []
    monkeypatch.delenv("MUSE_TUI_PRO", raising=False)
    monkeypatch.setattr("os.execvp", lambda f, a: calls.append((f, a)))
    monkeypatch.setattr(
        "shutil.which", lambda name: "/usr/bin/muse-cli" if name == "muse-cli" else None
    )
    assert main(["tui"]) == 0
    assert calls == [("muse-cli", ["muse-cli", "tui"])]


def test_tui_pro_without_bun_reports_fixed_error(capsys, monkeypatch):
    monkeypatch.delenv("MUSE_TUI_PRO", raising=False)
    monkeypatch.setattr("shutil.which", lambda n: None)
    assert main(["tui", "--pro"]) == 1
    err = capsys.readouterr().err
    assert "bun" in err.lower()
    assert "Traceback" not in err


def test_serve_acp_is_passthrough_to_muse(monkeypatch):
    calls: list[tuple[str, list[str]]] = []

    def fake_execvp(file, argv):
        calls.append((file, argv))

    monkeypatch.setattr("os.execvp", fake_execvp)
    assert main(["serve", "--acp"]) == 0
    assert calls == [("muse", ["muse", "acp"])]


def test_serve_acp_forwards_extra_arguments(monkeypatch):
    calls: list[tuple[str, list[str]]] = []

    def fake_execvp(file, argv):
        calls.append((file, argv))

    monkeypatch.setattr("os.execvp", fake_execvp)
    assert main(["serve", "--acp", "--", "--single-agent"]) == 0
    assert calls == [("muse", ["muse", "acp", "--single-agent"])]


# --- Task 10 hardening ------------------------------------------------------


@pytest.mark.parametrize(
    "error,expected",
    [
        (BridgeError(SECRET), "internal error"),
        (EngineUnavailable(SECRET), "engine unavailable"),
        (BridgeError(SECRET, status_code=502), "all engines failed"),
    ],
)
def test_main_never_echoes_secret_from_bridge_error(capsys, monkeypatch, error, expected):
    def boom(args):
        raise error

    monkeypatch.setattr("muse_cli_bridge.cli._exec", boom)
    assert main(["exec", "hi"]) == 1
    err = capsys.readouterr().err
    assert "SUPERSECRET" not in err and "hatch_sess" not in err
    assert f"error: {expected}" in err
    assert "Traceback" not in err


def test_doctor_closes_every_engine_even_when_health_fails(capsys, monkeypatch):
    created: list[_NamedEngine] = []

    class BrokenEngine(_NamedEngine):
        async def health(self):
            raise BridgeError(SECRET)

    def factory(name):
        engine = BrokenEngine(name, {"chat"}) if name == "noise" else _NamedEngine(name, {"chat"})
        created.append(engine)
        return engine

    monkeypatch.setenv("MUSE_CLI_BRIDGE_COOKIE_PATH", fake_cookie_path)
    monkeypatch.setattr("muse_cli_bridge.cli._engine_for", factory)
    assert main(["doctor"]) == 0
    out = capsys.readouterr().out
    assert "SUPERSECRET" not in out
    assert len(created) == 3
    assert all(engine.closed == 1 for engine in created)


def test_serve_keyboard_interrupt_closes_all_engines(monkeypatch):
    engines = _fake_engines()
    monkeypatch.setattr("muse_cli_bridge.cli._all_engines", lambda: engines)

    def interrupt(app, **kwargs):
        raise KeyboardInterrupt

    monkeypatch.setattr("uvicorn.run", interrupt)
    assert main(["serve", "--http", "127.0.0.1:0"]) == 0
    assert all(engine.closed == 1 for engine in engines.values())


def test_serve_invalid_bind_reports_fixed_error(capsys, monkeypatch):
    called: list[object] = []
    monkeypatch.setattr("uvicorn.run", lambda app, **kwargs: called.append(app))
    assert main(["serve", "--http", "not-an-address"]) == 1
    err = capsys.readouterr().err
    assert "invalid bind address" in err
    assert "Traceback" not in err and not called


def _mcp_stdio(monkeypatch, frames: list[dict], *, raw_lines: list[str] | None = None) -> str:
    lines = raw_lines if raw_lines is not None else [json.dumps(frame) for frame in frames]
    monkeypatch.setattr("sys.stdin", io.StringIO("\n".join(lines) + "\n"))
    monkeypatch.setattr("muse_cli_bridge.cli._all_engines", _fake_engines)
    assert main(["serve", "--mcp"]) == 0


def test_mcp_stdio_skips_notification_frames(capsys, monkeypatch):
    _mcp_stdio(
        monkeypatch,
        [
            {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        ],
    )
    frames = [json.loads(line) for line in capsys.readouterr().out.splitlines()]
    assert [frame["id"] for frame in frames] == [1, 2]
    assert all(frame["jsonrpc"] == "2.0" for frame in frames)
    assert all(frame != {} for frame in frames)
    assert "tools" in frames[1]["result"]


def test_serve_mcp_wires_bridge_for_muse_raw(capsys, monkeypatch, tmp_path):
    """Finding: serve --mcp must use the _cli_mcp_server factory, not a bare server."""
    from muse_cli_bridge import cli as cli_mod

    # Keep the audited event log inside the test's temp directory.
    monkeypatch.setattr(
        "muse_cli_bridge.workflow.DEFAULT_EVENT_LOG_PATH",
        tmp_path / "events.jsonl",
        raising=False,
    )

    class RawRunner:
        def __init__(self) -> None:
            self.calls: list[tuple[str, list[str], float | None]] = []

        async def run(self, command, args, timeout=None):
            self.calls.append((command, args, timeout))
            return {"ok": True, "result": {"answer": 42}}

    runner = RawRunner()
    monkeypatch.setattr("muse_cli_bridge.tui_bridge.CliRunner", lambda: runner)

    factory_calls: list[str] = []
    real_factory = cli_mod._cli_mcp_server

    def spy_factory():
        factory_calls.append("called")
        return real_factory()

    monkeypatch.setattr(
        "muse_cli_bridge.cli._cli_mcp_server", spy_factory, raising=False
    )

    _mcp_stdio(
        monkeypatch,
        [
            {
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "muse_raw",
                    "arguments": {
                        "method": "vault.luks_status",  # a GET route: no approval
                        "body": {},
                        "params": {},
                        "timeout": 45,
                    },
                },
            }
        ],
    )
    assert factory_calls == ["called"]
    frame = json.loads(capsys.readouterr().out.splitlines()[0])
    assert "error" not in frame
    assert frame["result"].get("isError") is not True
    text = frame["result"]["content"][0]["text"]
    assert "bridge unavailable" not in text
    assert '"answer": 42' in text
    assert runner.calls and runner.calls[0][0] == "raw"
    # A raw timeout above the runner default must reach the runner unchanged.
    assert runner.calls[0][2] == 45


@pytest.mark.parametrize(
    "raw_line,expected_id",
    [
        (json.dumps({"jsonrpc": "1.0", "id": 7, "method": "ping", "params": {"token": SECRET}}), 7),
        ("not json", None),
        (json.dumps(["not", "an", "object"]), None),
    ],
)
def test_mcp_stdio_rejects_mislabeled_frames(capsys, monkeypatch, raw_line, expected_id):
    _mcp_stdio(monkeypatch, [], raw_lines=[raw_line])
    output = capsys.readouterr().out
    assert "SUPERSECRET" not in output
    frames = [json.loads(line) for line in output.splitlines()]
    assert len(frames) == 1
    assert frames[0]["id"] == expected_id
    assert frames[0]["jsonrpc"] == "2.0"
    assert frames[0]["error"]["code"] == -32600
    assert frames[0]["error"]["message"] == "Invalid Request"


class _SecretRouter:
    """Router whose stream raises a BridgeError carrying a fake cookie value."""

    def stream(self, req):
        async def gen():
            yield Chunk(kind="text_delta", text="partial")
            raise BridgeError(SECRET, status_code=503)

        return gen()

    def explain(self, req):
        return "official: default-code"


def test_mcp_tool_error_frame_never_contains_cookie_value(capsys, monkeypatch):
    monkeypatch.setattr("muse_cli_bridge.cli.Router", lambda engines: _SecretRouter())
    _mcp_stdio(
        monkeypatch,
        [
            {
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "muse_chat", "arguments": {"message": "hi"}},
            }
        ],
    )
    output = capsys.readouterr().out
    assert "SUPERSECRET" not in output
    frame = json.loads(output.splitlines()[0])
    assert frame["result"]["isError"] is True
    assert "engine unavailable: authentication required" in frame["result"]["content"][0]["text"]


def test_http_error_frames_never_contain_cookie_value():
    client = TestClient(create_app(_SecretRouter()))
    body = {"messages": [{"role": "user", "content": "hi"}]}

    streamed = client.post("/v1/chat/completions", json={**body, "stream": True})
    assert streamed.status_code == 200
    assert "SUPERSECRET" not in streamed.text
    assert "engine unavailable: authentication required" in streamed.text

    buffered = client.post("/v1/chat/completions", json={**body, "stream": False})
    assert buffered.status_code == 503
    assert "SUPERSECRET" not in buffered.text
    assert buffered.json()["error"]["message"] == "engine unavailable: authentication required"


def test_chat_non_official_engine_streams_and_closes(capsys, monkeypatch):
    engines = {"noise": _NamedEngine("noise", {"chat"})}
    monkeypatch.setattr("muse_cli_bridge.cli._all_engines", lambda: engines)
    monkeypatch.setattr("shutil.which", lambda name: None)
    monkeypatch.setattr("sys.stdin", io.StringIO("hi\n"))
    assert main(["chat", "--engine", "noise"]) == 0
    out = capsys.readouterr().out
    # Deltas are authoritative; the full-text final is only a fallback.
    assert "partial text" in out
    assert "final answer" not in out
    assert engines["noise"].closed == 1


# --- Spec §6: HTTP admin key -------------------------------------------------

_OPENAI_BODY = {"messages": [{"role": "user", "content": "hi"}], "stream": True}
_ANTHROPIC_BODY = {"messages": [{"role": "user", "content": "hi"}], "stream": True}


def test_http_admin_key_required_on_every_route(monkeypatch):
    monkeypatch.setenv("MUSE2API_ADMIN_KEY", ADMIN_KEY)
    client = TestClient(create_app(_SecretRouter()))

    responses = [
        client.get("/v1/models"),
        client.post("/v1/chat/completions", json=_OPENAI_BODY),
        client.post("/v1/messages", json=_ANTHROPIC_BODY),
    ]
    for response in responses:
        assert response.status_code == 401
        assert ADMIN_KEY not in response.text
        assert "SUPERSECRET" not in response.text
        assert "authentication required" in response.text


def test_http_admin_key_bearer_and_x_api_key_accepted(monkeypatch):
    monkeypatch.setenv("MUSE2API_ADMIN_KEY", ADMIN_KEY)
    client = TestClient(create_app(_SecretRouter()))
    bearer = {"Authorization": f"Bearer {ADMIN_KEY}"}
    api_key = {"x-api-key": ADMIN_KEY}

    assert client.get("/v1/models", headers=bearer).status_code == 200
    assert client.get("/v1/models", headers=api_key).status_code == 200
    assert client.post("/v1/chat/completions", headers=bearer, json=_OPENAI_BODY).status_code == 200
    assert client.post("/v1/messages", headers=api_key, json=_ANTHROPIC_BODY).status_code == 200


def test_http_wrong_admin_key_is_rejected_without_echo(monkeypatch):
    monkeypatch.setenv("MUSE2API_ADMIN_KEY", ADMIN_KEY)
    client = TestClient(create_app(_SecretRouter()))
    response = client.get("/v1/models", headers={"Authorization": f"Bearer wrong-{ADMIN_KEY}"})
    assert response.status_code == 401
    assert ADMIN_KEY not in response.text


@pytest.mark.parametrize("value", [None, ""])
def test_http_no_auth_when_admin_key_absent_or_empty(monkeypatch, value):
    if value is None:
        monkeypatch.delenv("MUSE2API_ADMIN_KEY", raising=False)
    else:
        monkeypatch.setenv("MUSE2API_ADMIN_KEY", value)
    client = TestClient(create_app(_SecretRouter()))
    assert client.get("/v1/models").status_code == 200
    assert client.post("/v1/chat/completions", json=_OPENAI_BODY).status_code == 200
    assert client.post("/v1/messages", json=_ANTHROPIC_BODY).status_code == 200


def test_http_admin_key_is_captured_at_app_creation(monkeypatch):
    monkeypatch.setenv("MUSE2API_ADMIN_KEY", ADMIN_KEY)
    guarded = create_app(_SecretRouter())
    monkeypatch.delenv("MUSE2API_ADMIN_KEY")
    assert TestClient(guarded).get("/v1/models").status_code == 401

    monkeypatch.delenv("MUSE2API_ADMIN_KEY", raising=False)
    open_app = create_app(_SecretRouter())
    monkeypatch.setenv("MUSE2API_ADMIN_KEY", ADMIN_KEY)
    assert TestClient(open_app).get("/v1/models").status_code == 200


def test_http_bearer_and_x_api_key_are_independent(monkeypatch):
    monkeypatch.setenv("MUSE2API_ADMIN_KEY", ADMIN_KEY)
    client = TestClient(create_app(_SecretRouter()))
    bearer = {"Authorization": f"Bearer {ADMIN_KEY}"}
    wrong_bearer = {"Authorization": f"Bearer wrong-{ADMIN_KEY}"}
    api_key = {"x-api-key": ADMIN_KEY}
    wrong_api_key = {"x-api-key": f"wrong-{ADMIN_KEY}"}

    # A bad Authorization header must not veto a valid x-api-key.
    assert client.get("/v1/models", headers={**wrong_bearer, **api_key}).status_code == 200
    # A bad x-api-key must not veto a valid Bearer token.
    assert client.get("/v1/models", headers={**bearer, **wrong_api_key}).status_code == 200
    assert client.get("/v1/models", headers=wrong_bearer).status_code == 401
    assert client.get("/v1/models", headers=wrong_api_key).status_code == 401


def test_auth_middleware_is_pure_asgi(monkeypatch):
    from starlette.middleware.base import BaseHTTPMiddleware

    monkeypatch.setenv("MUSE2API_ADMIN_KEY", ADMIN_KEY)
    app = create_app(_SecretRouter())
    assert not any(
        issubclass(middleware.cls, BaseHTTPMiddleware) for middleware in app.user_middleware
    )


async def test_auth_enabled_sse_disconnect_closes_engine(monkeypatch):
    """Live-style authenticated ASGI request: closing the body iterator closes the engine."""
    import muse_cli_bridge.server as srv

    monkeypatch.setenv("MUSE2API_ADMIN_KEY", ADMIN_KEY)

    real_streaming_response = srv.streaming_response
    captured: dict[str, object] = {}

    def capture_response(*args, **kwargs):
        response = real_streaming_response(*args, **kwargs)
        captured["response"] = response
        return response

    monkeypatch.setattr(srv, "streaming_response", capture_response)

    class StallingEngine:
        def __init__(self) -> None:
            self.closed = 0

        async def chat(self, req):
            try:
                yield Chunk(kind="text_delta", text="fake")
                await asyncio.Event().wait()
            finally:
                self.closed += 1

        async def close(self) -> None:
            self.closed += 1

    class EngineRouter:
        def __init__(self, engine: StallingEngine) -> None:
            self.engine = engine

        async def stream(self, req):
            try:
                async for chunk in self.engine.chat(req):
                    yield chunk
            finally:
                await self.engine.close()

    fake = StallingEngine()
    app = srv.create_app(EngineRouter(fake))
    body = json.dumps(_OPENAI_BODY).encode()
    request_read = False
    first_chunk = asyncio.Event()

    async def receive():
        nonlocal request_read
        if not request_read:
            request_read = True
            return {"type": "http.request", "body": body, "more_body": False}
        await asyncio.Event().wait()

    async def send(message):
        if message["type"] == "http.response.body" and message.get("body"):
            first_chunk.set()
            # Hold the app task here so the response iterator is idle and can be
            # closed from the client side, exactly as on a real disconnect.
            await asyncio.Event().wait()

    scope = {
        "type": "http",
        "asgi": {"version": "3.0", "spec_version": "2.4"},
        "http_version": "1.1",
        "method": "POST",
        "path": "/v1/chat/completions",
        "raw_path": b"/v1/chat/completions",
        "query_string": b"",
        "root_path": "",
        "scheme": "http",
        "server": ("test", 80),
        "client": ("test", 123),
        "headers": [
            (b"authorization", f"Bearer {ADMIN_KEY}".encode("ascii")),
            (b"content-type", b"application/json"),
        ],
    }
    task = asyncio.create_task(app(scope, receive, send))
    await asyncio.wait_for(first_chunk.wait(), timeout=2)
    iterator = captured["response"].body_iterator
    await asyncio.wait_for(iterator.aclose(), timeout=2)
    assert fake.closed >= 1
    task.cancel()
    try:
        await task
    except BaseException:  # noqa: BLE001 - cancellation is expected here
        pass


# --- Finding 2: per-request engines must not be cross-closed -----------------


async def test_serve_http_concurrent_streams_do_not_cross_close_engines(monkeypatch):
    """Two simultaneous streaming requests sharing the server stay independent.

    Each request must own its engine set: finishing request B may not terminate
    request A's in-flight subprocess/client. A shared engine set fails here.
    """
    monkeypatch.delenv("MUSE2API_ADMIN_KEY", raising=False)
    captured: list[object] = []
    monkeypatch.setattr("uvicorn.run", lambda app, **kwargs: captured.append(app))

    started: dict[str, asyncio.Event] = {}
    releases: dict[str, asyncio.Event] = {}

    class GatedEngine:
        name = "official"

        def capabilities(self) -> frozenset[str]:
            return frozenset({"code", "chat"})

        async def health(self) -> Health:
            return Health(status="ok")

        async def chat(self, req):
            prompt = req.messages[-1]["content"]
            engine_by_prompt[prompt] = self
            started.setdefault(prompt, asyncio.Event()).set()
            yield Chunk(kind="text_delta", text=f"from {prompt}")
            await releases.setdefault(prompt, asyncio.Event()).wait()

        async def close(self) -> None:
            self.closed += 1

        closed = 0

    engine_by_prompt: dict[str, GatedEngine] = {}
    created: list[GatedEngine] = []

    def factory():
        engine = GatedEngine()
        created.append(engine)
        return {"official": engine}

    monkeypatch.setattr("muse_cli_bridge.cli._all_engines", factory)
    # main() is synchronous in production; keep it off this test's running loop
    # so its sync engine cleanup can use asyncio.run() without a warning.
    assert await asyncio.to_thread(main, ["serve", "--http", "127.0.0.1:0"]) == 0
    app = captured[0]

    async def post(prompt: str) -> None:
        body = json.dumps(
            {"messages": [{"role": "user", "content": prompt}], "stream": True}
        ).encode()
        request_read = False

        async def receive():
            nonlocal request_read
            if not request_read:
                request_read = True
                return {"type": "http.request", "body": body, "more_body": False}
            await asyncio.Event().wait()

        async def send(_message):
            return None

        scope = {
            "type": "http",
            "asgi": {"version": "3.0", "spec_version": "2.4"},
            "http_version": "1.1",
            "method": "POST",
            "path": "/v1/chat/completions",
            "raw_path": b"/v1/chat/completions",
            "query_string": b"",
            "root_path": "",
            "scheme": "http",
            "server": ("test", 80),
            "client": ("test", 123),
            "headers": [(b"content-type", b"application/json")],
        }
        await app(scope, receive, send)  # type: ignore[operator]

    tasks = [asyncio.create_task(post("A")), asyncio.create_task(post("B"))]
    try:
        await asyncio.wait_for(started.setdefault("A", asyncio.Event()).wait(), timeout=2)
        await asyncio.wait_for(started.setdefault("B", asyncio.Event()).wait(), timeout=2)
        engine_a = engine_by_prompt["A"]
        engine_b = engine_by_prompt["B"]

        releases["B"].set()
        await asyncio.wait_for(tasks[1], timeout=2)
        assert engine_b.closed >= 1
        assert engine_a.closed == 0, "request B closed request A's engine"

        releases["A"].set()
        await asyncio.wait_for(tasks[0], timeout=2)
        assert engine_a.closed >= 1
    finally:
        for event in releases.values():
            event.set()
        for task in tasks:
            task.cancel()
            try:
                await task
            except BaseException:  # noqa: BLE001 - cancellation is expected here
                pass


# --- Task 10: extensibility subcommands --------------------------------------


class _FakeToolRegistry:
    """Minimal registry double: enough for list/call dispatch tests."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, dict]] = []

    def names(self) -> list[str]:
        return ["demo"]

    def list(self) -> list[object]:
        class _Tool:
            name = "demo"
            description = "Demo tool"
            input_schema = {"type": "object", "properties": {}}

        return [_Tool()]

    async def call(self, name: str, args: dict) -> dict:
        self.calls.append((name, args))
        return {"ok": True, "echo": args}


def test_tool_list_dispatches_with_fake_registry(capsys, monkeypatch):
    registry = _FakeToolRegistry()
    monkeypatch.setattr(
        "muse_cli_bridge.cli._tool_registry_factory", lambda: registry, raising=False
    )
    assert main(["tool", "list"]) == 0
    out = capsys.readouterr().out
    assert "demo" in out
    assert "Demo tool" in out


def test_tool_list_json_is_machine_readable(capsys, monkeypatch):
    monkeypatch.setattr(
        "muse_cli_bridge.cli._tool_registry_factory", lambda: _FakeToolRegistry(), raising=False
    )
    assert main(["tool", "list", "--json"]) == 0
    row = json.loads(capsys.readouterr().out.strip())
    assert row["name"] == "demo"


def test_tool_call_parses_key_value_arguments(capsys, monkeypatch):
    registry = _FakeToolRegistry()
    monkeypatch.setattr(
        "muse_cli_bridge.cli._tool_registry_factory", lambda: registry, raising=False
    )
    assert main(["tool", "call", "demo", "message=hi", "count=2", "flag=true"]) == 0
    assert registry.calls == [("demo", {"message": "hi", "count": 2, "flag": True})]
    assert "ok" in capsys.readouterr().out


def test_tool_call_unknown_tool_reports_fixed_error(capsys, monkeypatch):
    monkeypatch.setattr(
        "muse_cli_bridge.cli._tool_registry_factory", lambda: _FakeToolRegistry(), raising=False
    )
    assert main(["tool", "call", "missing"]) == 1
    err = capsys.readouterr().err
    assert "unknown tool" in err
    assert "Traceback" not in err


def test_tool_call_dispatch_awaits_inside_registry_loop(capsys, monkeypatch):
    """The real registry awaits its handler; the MCP dispatch must not re-enter asyncio.run."""
    from muse_cli_bridge.cli import _cli_tool_dispatch
    from muse_cli_bridge.tools import build_tool_registry

    cleanup_calls: list[str] = []

    class _FakeMCPServer:
        async def handle(self, frame):
            assert frame["params"]["name"] == "muse_doctor"
            return {"result": {"content": [{"type": "text", "text": "ok"}]}}

    async def _fake_cleanup():
        cleanup_calls.append("cleaned")

    monkeypatch.setattr(
        "muse_cli_bridge.cli._cli_mcp_server",
        lambda: (_FakeMCPServer(), _fake_cleanup),
        raising=False,
    )
    monkeypatch.setattr(
        "muse_cli_bridge.cli._tool_registry_factory",
        lambda: build_tool_registry(_cli_tool_dispatch),
        raising=False,
    )
    assert main(["tool", "call", "muse_doctor"]) == 0
    assert capsys.readouterr().out.strip() == "ok"
    assert cleanup_calls == ["cleaned"]


def test_hook_list_reports_configured_phases(capsys, monkeypatch, tmp_path):
    from muse_cli_bridge.tools import Hooks

    path = tmp_path / "hooks.yaml"
    path.write_text("pre_tool: [audit]\n", encoding="utf-8")
    monkeypatch.setattr("muse_cli_bridge.cli._hooks_factory", lambda: Hooks(path), raising=False)
    assert main(["hook", "list"]) == 0
    assert "audit" in capsys.readouterr().out


def test_automation_commands_dispatch_to_store(capsys, monkeypatch, tmp_path):
    from muse_cli_bridge.automations import AutomationStore

    store = AutomationStore(tmp_path / "automations.jsonl")
    monkeypatch.setattr(
        "muse_cli_bridge.cli._automation_store_factory", lambda: store, raising=False
    )

    assert main(["automation", "add", "nightly", "echo hi", "--due-at", "1"]) == 0
    assert "nightly" in capsys.readouterr().out
    assert main(["automation", "list"]) == 0
    assert "nightly" in capsys.readouterr().out

    assert main(["automation", "add", "bad name", "echo hi"]) == 1
    assert "invalid" in capsys.readouterr().err.lower()

    assert main(["automation", "run", "--now", "1000"]) == 0
    assert "nightly" in capsys.readouterr().out


def test_device_status_and_register_cli_gate(capsys, monkeypatch, tmp_path):
    from muse_cli_bridge.devices import DeviceManager

    path = tmp_path / "device.json"
    manager = DeviceManager(path, registrar=lambda: "dev-abcdef123456")
    monkeypatch.setattr(
        "muse_cli_bridge.cli._device_manager_factory", lambda: manager, raising=False
    )

    assert main(["device", "status"]) == 0
    assert "registered" in capsys.readouterr().out.lower()

    assert main(["device", "register"]) == 0
    assert not path.exists(), "bare `device register` changed device state"
    assert "--yes" in capsys.readouterr().err

    assert main(["device", "register", "--yes"]) == 0
    assert path.exists()
    assert "dev-abcdef123456" in capsys.readouterr().out


def test_device_register_json_is_secret_free(capsys, monkeypatch, tmp_path):
    from muse_cli_bridge.devices import DeviceManager

    manager = DeviceManager(
        tmp_path / "device.json", registrar=lambda: "dev-abcdef123456"
    )
    monkeypatch.setattr(
        "muse_cli_bridge.cli._device_manager_factory", lambda: manager, raising=False
    )
    assert main(["device", "register", "--yes", "--json"]) == 0
    row = json.loads(capsys.readouterr().out.strip())
    assert row["status"] == "registered"
    assert "SECRET" not in json.dumps(row)
