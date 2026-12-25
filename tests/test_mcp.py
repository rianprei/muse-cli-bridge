"""Tests for the MCP stdio adapter (Task 7).

All engines and the router are injected fakes: no network, no login and no
credential value ever appears in a test assertion.
"""

from __future__ import annotations

import json
from collections.abc import AsyncIterator

import pytest
from muse_cli_bridge.errors import BridgeError
from muse_cli_bridge.models import ChatRequest, Chunk, Health

EXPECTED_TOOLS = [
    "muse_status",
    "muse_chat",
    "muse_new_chat",
    "muse_read_last",
    "muse_goals",
    "muse_ideas",
    "muse_feed",
    "muse_generate_image",
    "muse_generate_video",
    "muse_doctor",
    "muse_plan",
    "muse_grill",
    "muse_goal",
    "muse_replay",
    "muse_approve",
    "muse_raw",
]


# --- injected fakes -----------------------------------------------------------


class FakeNoise:
    """Stand-in for NoiseEngine: chat plus the personal-agent surface."""

    name = "noise"

    def __init__(self, detail: str = "") -> None:
        self.detail = detail
        self.seen: list[ChatRequest] = []
        self.calls: list[str] = []

    def capabilities(self) -> frozenset[str]:
        return frozenset({"chat", "goals", "ideas", "feed", "sessions"})

    async def health(self) -> Health:
        return Health(status="ok", detail=self.detail)

    async def chat(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        self.seen.append(req)
        yield Chunk(kind="text_delta", text="Hello ")
        yield Chunk(kind="text_delta", text="world")
        yield Chunk(kind="final", text="Hello world")  # full-text final, as the CLI emits

    async def goals(self) -> list[dict]:
        self.calls.append("goals")
        return [{"title": "Ship it"}]

    async def ideas(self) -> list[dict]:
        self.calls.append("ideas")
        return [{"title": "An idea"}]

    async def feed(self) -> list[dict]:
        self.calls.append("feed")
        return [{"title": "A post"}]

    async def sessions(self) -> list[dict]:
        self.calls.append("sessions")
        return [{"id": "s1", "title": "Last chat"}]

    async def send(self, text: str, session_id: str | None = None) -> str:
        self.calls.append("send")
        return "sent"

    async def close(self) -> None:
        pass


class FakeCdp:
    """Stand-in for the Task 8 CdpEngine media methods."""

    name = "cdp"

    def __init__(self) -> None:
        self.image_prompts: list[str] = []
        self.video_prompts: list[str] = []

    def capabilities(self) -> frozenset[str]:
        return frozenset({"chat", "image", "video", "multi_account"})

    async def health(self) -> Health:
        return Health(status="ok")

    async def chat(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        if False:  # pragma: no cover - keeps this an async generator
            yield Chunk(kind="final")

    async def generate_image(self, prompt: str) -> dict:
        self.image_prompts.append(prompt)
        return {"url": "https://img.test/a.png"}

    async def generate_video(self, prompt: str) -> dict:
        self.video_prompts.append(prompt)
        return {"url": "https://vid.test/a.mp4"}

    async def close(self) -> None:
        pass


class FakeRouter:
    """Router with the exact Task 9 ``stream`` / ``explain`` signatures."""

    def __init__(self, engine: FakeNoise) -> None:
        self.engine = engine

    async def stream(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        async for chunk in self.engine.chat(req):
            yield chunk

    def explain(self, req: ChatRequest) -> str:
        return "noise: test"


class RaisingRouter:
    """Router whose stream raises before yielding anything."""

    def __init__(self, exc: Exception) -> None:
        self.exc = exc

    async def stream(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        raise self.exc
        yield Chunk(kind="final")  # pragma: no cover - keeps an async generator


def _build(engine: FakeNoise | None = None, cdp: FakeCdp | None = None):
    """Import lazily so the RED phase fails at test level, not at collection."""
    from muse_cli_bridge.adapters.mcp import MCPServer

    engine = engine if engine is not None else FakeNoise()
    cdp = cdp if cdp is not None else FakeCdp()
    server = MCPServer(router=FakeRouter(engine), engines={"noise": engine, "cdp": cdp})
    return server, engine, cdp


def _call(name: str, arguments: dict | None = None, rid: int = 1) -> dict:
    params: dict = {"name": name}
    if arguments is not None:
        params["arguments"] = arguments
    return {"jsonrpc": "2.0", "id": rid, "method": "tools/call", "params": params}


# --- Step 1: failing tests ----------------------------------------------------


async def test_initialize_returns_valid_jsonrpc():
    server, _, _ = _build()
    resp = await server.handle(
        {"jsonrpc": "2.0", "id": 7, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}
    )
    assert resp["jsonrpc"] == "2.0"
    assert resp["id"] == 7
    result = resp["result"]
    assert isinstance(result["protocolVersion"], str) and result["protocolVersion"]
    assert result["serverInfo"]["name"] == "muse-cli-bridge"
    assert "tools" in result["capabilities"]
    json.dumps(resp)  # must be serialisable JSON-RPC


async def test_tools_list_has_exact_sixteen_names():
    server, _, _ = _build()
    resp = await server.handle({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
    tools = resp["result"]["tools"]
    assert [tool["name"] for tool in tools] == EXPECTED_TOOLS
    assert len(tools) == 16
    for tool in tools:
        assert tool["inputSchema"]["type"] == "object"
        assert tool["description"]
    json.dumps(resp)


async def test_chat_with_fake_engine():
    server, engine, _ = _build()
    resp = await server.handle(_call("muse_chat", {"message": "hi", "engine": "noise"}, rid=2))
    assert "error" not in resp
    assert resp["result"]["content"] == [{"type": "text", "text": "Hello world"}]
    assert len(engine.seen) == 1
    req = engine.seen[0]
    assert req.messages == [{"role": "user", "content": "hi"}]
    assert req.engine == "noise"
    json.dumps(resp)


class FinalOnlyRouter:
    """Router shape used by engines that only emit a single final chunk."""

    async def stream(self, req: ChatRequest) -> AsyncIterator[Chunk]:
        yield Chunk(kind="final", text="noise answer")


async def test_chat_uses_final_when_no_deltas():
    from muse_cli_bridge.adapters.mcp import MCPServer

    server = MCPServer(router=FinalOnlyRouter(), engines={})
    resp = await server.handle(_call("muse_chat", {"message": "hi"}, rid=4))
    assert resp["result"]["content"] == [{"type": "text", "text": "noise answer"}]


async def test_doctor_never_leaks_secret_values(tmp_path, monkeypatch):
    secret = "hatch_sess=SUPERSECRET_DOCTOR_9f3a"
    cookie = tmp_path / "cookies.txt"
    cookie.write_text(secret + "\n", encoding="utf-8")
    cookie.chmod(0o600)
    monkeypatch.setenv("MUSE_CLI_BRIDGE_COOKIE_PATH", str(cookie))

    engine = FakeNoise(detail=f"gateway said {secret}")
    server, _, _ = _build(engine=engine)
    resp = await server.handle(_call("muse_doctor", rid=3))
    payload = json.dumps(resp)
    assert secret not in payload
    assert "SUPERSECRET" not in payload
    text = resp["result"]["content"][0]["text"]
    assert "noise" in text
    assert "present" in text


# --- additional coverage ------------------------------------------------------


async def test_unknown_tool_is_jsonrpc_error():
    server, _, _ = _build()
    resp = await server.handle(_call("muse_nope"))
    assert "result" not in resp
    assert resp["error"]["code"] == -32601
    assert "muse_nope" in resp["error"]["message"]


async def test_unknown_method_is_jsonrpc_error():
    server, _, _ = _build()
    resp = await server.handle({"jsonrpc": "2.0", "id": 9, "method": "nope/method"})
    assert resp["error"]["code"] == -32601


async def test_notification_has_no_response():
    server, _, _ = _build()
    assert await server.handle({"jsonrpc": "2.0", "method": "notifications/initialized"}) == {}


async def test_personal_agent_tools_use_fake_noise_engine():
    server, engine, _ = _build()
    for name in ("muse_goals", "muse_ideas", "muse_feed"):
        resp = await server.handle(_call(name))
        items = json.loads(resp["result"]["content"][0]["text"])
        assert items and "title" in items[0]
    resp = await server.handle(_call("muse_read_last"))
    assert json.loads(resp["result"]["content"][0]["text"])["id"] == "s1"
    assert engine.calls == ["goals", "ideas", "feed", "sessions"]


async def test_generate_media_uses_exact_prompt():
    server, _, cdp = _build()
    resp = await server.handle(_call("muse_generate_image", {"prompt": "a cat"}))
    assert json.loads(resp["result"]["content"][0]["text"])["url"].endswith("a.png")
    resp = await server.handle(_call("muse_generate_video", {"prompt": "a dog"}))
    assert json.loads(resp["result"]["content"][0]["text"])["url"].endswith("a.mp4")
    assert cdp.image_prompts == ["a cat"]
    assert cdp.video_prompts == ["a dog"]


async def test_status_and_new_chat():
    server, _, _ = _build()
    resp = await server.handle(_call("muse_status"))
    text = resp["result"]["content"][0]["text"]
    assert "noise: ok" in text and "cdp: ok" in text
    resp = await server.handle(_call("muse_new_chat"))
    assert "session" in resp["result"]["content"][0]["text"].lower()


async def test_chat_error_is_iserror_without_secret():
    from muse_cli_bridge.adapters.mcp import MCPServer

    secret = "hatch_sess=LEAK_ME_123"
    server = MCPServer(
        router=RaisingRouter(BridgeError(f"upstream said {secret}", status_code=503)),
        engines={},
    )
    resp = await server.handle(_call("muse_chat", {"message": "hi"}))
    assert "error" not in resp
    assert resp["result"]["isError"] is True
    payload = json.dumps(resp)
    assert secret not in payload
    assert "LEAK_ME" not in payload


@pytest.mark.parametrize("bad", [None, [], "x"])
async def test_invalid_frame_is_jsonrpc_error(bad):
    from muse_cli_bridge.adapters.mcp import MCPServer

    server = MCPServer(router=FakeRouter(FakeNoise()), engines={})
    resp = await server.handle(bad)
    assert resp["error"]["code"] == -32600
