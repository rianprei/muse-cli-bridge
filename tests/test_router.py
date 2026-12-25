"""Tests for the capability router and policy (Task 9).

No network, no login, no credential value. Engines are injected fakes (the
MCP pinning test additionally builds a real CdpEngine over a fake client); the
Router under test is always the real class.
"""

from __future__ import annotations

import inspect
import json
from typing import Any

import pytest
from muse_cli_bridge.errors import BridgeError, EngineUnavailable, MissingAuth
from muse_cli_bridge.models import ChatRequest, Chunk, Health

# --- canonical decision cases from the brief ---------------------------------

CASES = [
    (
        ChatRequest(
            messages=[{"role": "user", "content": "refactor this function"}],
            tools=[{"type": "function"}],
        ),
        "noise",
    ),
    (ChatRequest(messages=[{"role": "user", "content": "quais minhas goals?"}]), "noise"),
    (ChatRequest(messages=[{"role": "user", "content": "gera uma imagem de um gato"}]), "cdp"),
    (ChatRequest(messages=[{"role": "user", "content": "oi"}], engine="noise"), "noise"),
]


# --- injected fakes -----------------------------------------------------------


class FakeEngine:
    """Minimal Engine double with scripted health/chunks and call tracking."""

    def __init__(
        self,
        name: str,
        capabilities: set[str],
        *,
        status: str = "ok",
        chunks: list[Chunk] | None = None,
        raises: Exception | None = None,
        detail: str = "",
    ) -> None:
        self.name = name
        self._capabilities = frozenset(capabilities)
        self._status = status
        self._detail = detail
        self._chunks = list(chunks or [])
        self._raises = raises
        self.chat_calls: list[ChatRequest] = []
        self.closed = 0
        self.generator_closed = 0

    def capabilities(self) -> frozenset[str]:
        return self._capabilities

    async def health(self) -> Health:
        return Health(status=self._status, detail=self._detail)  # type: ignore[arg-type]

    async def chat(self, req: ChatRequest):
        self.chat_calls.append(req)
        try:
            for chunk in self._chunks:
                yield chunk
            if self._raises is not None:
                raise self._raises
        finally:
            self.generator_closed += 1

    async def close(self) -> None:
        self.closed += 1


def _engines() -> dict[str, FakeEngine]:
    return {
        "noise": FakeEngine("noise", {"chat", "code", "goals", "ideas", "feed", "sessions"}),
        "cdp": FakeEngine("cdp", {"chat", "image", "video", "multi_account"}),
        "official": FakeEngine("official", {"code", "chat"}),
    }


def _router(engines: dict[str, Any] | None = None, **kwargs: Any):
    """Import lazily so RED fails in the test, not during collection."""
    from muse_cli_bridge.router import Router

    return Router(engines if engines is not None else _engines(), **kwargs)


async def _collect(router: Any, req: ChatRequest) -> list[Chunk]:
    return [chunk async for chunk in router.stream(req)]


# --- Step 1: table-driven engine choice --------------------------------------


@pytest.mark.parametrize("req,expected", CASES)
async def test_choose_routes_by_capability_and_intent(req: ChatRequest, expected: str):
    router = _router()
    engine, _rule = router.choose(req)
    assert engine.name == expected


async def test_explain_reports_engine_and_rule():
    router = _router()
    req = ChatRequest(messages=[{"role": "user", "content": "refactor this function"}])
    assert router.explain(req) == "noise: default-code"


# --- Step 2: Review Focus -- fixed engine never falls back --------------------


async def test_fixed_engine_does_not_fall_back():
    engines = _engines()
    engines["official"] = FakeEngine(
        "official", {"code", "chat"}, status="missing_auth"
    )
    router = _router(engines)
    req = ChatRequest(
        messages=[{"role": "user", "content": "refactor this function"}],
        engine="official",
    )

    with pytest.raises(MissingAuth) as exc_info:
        await _collect(router, req)

    assert exc_info.value.status_code == 503
    assert engines["noise"].chat_calls == []
    assert engines["cdp"].chat_calls == []


# --- Step 5: Review Focus -- fallback preserves emitted deltas ----------------


async def test_fallback_preserves_emitted_deltas():
    engines = _engines()
    engines["official"] = FakeEngine(
        "official",
        {"code", "chat"},
        chunks=[Chunk(kind="text_delta", text="partial")],
        raises=EngineUnavailable("upstream failed"),
    )
    engines["noise"] = FakeEngine(
        "noise",
        {"chat", "goals", "ideas", "feed", "sessions"},
        chunks=[Chunk(kind="final", text="second")],
    )
    router = _router(engines)
    req = ChatRequest(
        messages=[{"role": "user", "content": "refactor this function"}],
    )

    chunks = await _collect(router, req)

    assert any(c.kind == "text_delta" and c.text == "partial" for c in chunks)
    assert any(c.data.get("fallback") is True for c in chunks)
    assert any(c.kind == "final" and c.text == "second" for c in chunks)
    assert engines["official"].closed == 1
    assert engines["noise"].closed == 1


async def test_fallback_skips_unhealthy_engine_before_streaming():
    engines = _engines()
    engines["official"] = FakeEngine("official", {"code", "chat"}, status="unavailable")
    engines["noise"] = FakeEngine(
        "noise",
        {"chat", "goals", "ideas", "feed", "sessions"},
        chunks=[Chunk(kind="final", text="from noise")],
    )
    router = _router(engines)

    chunks = await _collect(
        router, ChatRequest(messages=[{"role": "user", "content": "refactor this function"}])
    )

    assert engines["official"].chat_calls == []
    assert [c.text for c in chunks if c.kind == "final"] == ["from noise"]
    assert any(c.data.get("fallback") is True for c in chunks)


# --- shape and lifecycle ------------------------------------------------------


async def test_stream_is_async_generator_and_closes_engines_on_disconnect():
    from muse_cli_bridge.router import Router

    assert inspect.isasyncgenfunction(Router.stream)
    engine = FakeEngine(
        "official",
        {"code", "chat"},
        chunks=[
            Chunk(kind="text_delta", text="a"),
            Chunk(kind="text_delta", text="b"),
            Chunk(kind="final", text="ab"),
        ],
    )
    gen = Router({"official": engine}).stream(
        ChatRequest(messages=[{"role": "user", "content": "refactor this"}])
    )
    assert hasattr(gen, "__anext__") and not inspect.iscoroutine(gen)

    assert (await gen.__anext__()).text == "a"
    await gen.aclose()

    assert engine.closed == 1
    assert engine.generator_closed == 1


async def test_fixed_engine_failure_mid_stream_does_not_fall_back():
    engines = _engines()
    engines["official"] = FakeEngine(
        "official",
        {"code", "chat"},
        chunks=[Chunk(kind="text_delta", text="partial")],
        raises=EngineUnavailable("upstream failed"),
    )
    router = _router(engines)
    req = ChatRequest(
        messages=[{"role": "user", "content": "refactor this"}], engine="official"
    )

    with pytest.raises(EngineUnavailable) as exc_info:
        await _collect(router, req)

    assert exc_info.value.status_code == 503
    assert engines["noise"].chat_calls == []
    assert engines["cdp"].chat_calls == []


# --- failure status codes and secret hygiene ----------------------------------


async def test_all_engines_failed_raises_plain_bridge_error_502():
    engines = _engines()
    for engine in engines.values():
        engine._status = "unavailable"
    router = _router(engines)

    with pytest.raises(BridgeError) as exc_info:
        await _collect(
            router, ChatRequest(messages=[{"role": "user", "content": "refactor this"}])
        )

    assert type(exc_info.value) is BridgeError
    assert exc_info.value.status_code == 502


async def test_router_errors_never_echo_health_detail():
    secret = "hatch_sess=ROUTER_SECRET_123"
    engines = _engines()
    engines["official"] = FakeEngine(
        "official", {"code", "chat"}, status="missing_auth", detail=secret
    )
    router = _router(engines)

    with pytest.raises(MissingAuth) as exc_info:
        await _collect(
            router,
            ChatRequest(messages=[{"role": "user", "content": "hi"}], engine="official"),
        )

    assert secret not in str(exc_info.value)
    assert "ROUTER_SECRET" not in str(exc_info.value)


# --- YAML policy --------------------------------------------------------------


async def test_yaml_rules_override_default_order_but_not_explicit_engine(tmp_path):
    policy = tmp_path / "routes.yaml"
    policy.write_text("rules:\n  - personal\n  - code\n  - capability\n", encoding="utf-8")
    router = _router(policy_path=policy)

    # The earlier `code` rule now captures the media prompt, and the muse.ai
    # agent is the default code engine.
    media = ChatRequest(messages=[{"role": "user", "content": "gera uma imagem de um gato"}])
    assert router.choose(media)[0].name == "noise"

    # An explicit engine is never overridden by the policy.
    explicit = ChatRequest(messages=[{"role": "user", "content": "oi"}], engine="noise")
    assert router.choose(explicit)[0].name == "noise"


async def test_yaml_engine_preference_controls_fallback_target(tmp_path):
    policy = tmp_path / "routes.yaml"
    policy.write_text("engines: [noise, official, cdp]\n", encoding="utf-8")
    engines: dict[str, FakeEngine] = {
        "official": FakeEngine(
            "official",
            {"code", "chat"},
            chunks=[Chunk(kind="text_delta", text="partial")],
            raises=EngineUnavailable("upstream failed"),
        ),
        "cdp": FakeEngine("cdp", {"chat", "image", "video", "multi_account"}),
        "noise": FakeEngine(
            "noise",
            {"chat", "goals", "ideas", "feed", "sessions"},
            chunks=[Chunk(kind="final", text="second")],
        ),
    }
    router = _router(engines, policy_path=policy)

    chunks = await _collect(
        router, ChatRequest(messages=[{"role": "user", "content": "refactor this"}])
    )

    assert [c.text for c in chunks if c.kind == "final"] == ["second"]
    assert engines["noise"].chat_calls
    assert engines["cdp"].chat_calls == []


async def test_broken_policy_file_is_ignored(tmp_path):
    policy = tmp_path / "routes.yaml"
    policy.write_text("rules: [not-a-rule\n", encoding="utf-8")
    router = _router(policy_path=policy)
    assert router.explain(
        ChatRequest(messages=[{"role": "user", "content": "refactor this"}])
    ) == "noise: default-code"


# --- pinning: MCP dispatch against the REAL Router and CdpEngine --------------


class _FakeCdpClient:
    """Injectable client for the real CdpEngine: no network, no credentials."""

    def __init__(self) -> None:
        self.posts: list[tuple[str, dict[str, Any]]] = []

    async def post(self, path: str, json: dict[str, Any]) -> dict[str, Any]:
        self.posts.append((path, dict(json)))
        if path == "/v1/images/generations":
            return {"url": "https://img.test/a.png"}
        if path == "/v1/videos":
            return {"url": "https://vid.test/a.mp4"}
        return {}

    async def get(self, path: str) -> dict[str, Any]:
        return {}

    async def aclose(self) -> None:
        pass


async def _exercise_mcp_pinning(policy_path) -> None:
    """Run the pinning scenario against the real Router with an isolated policy."""
    from muse_cli_bridge.adapters.mcp import MCPServer
    from muse_cli_bridge.engines.cdp import CdpEngine
    from muse_cli_bridge.router import Router

    # Task 7 duck-types these as `call(prompt)`; pin the real signatures.
    assert list(inspect.signature(CdpEngine.generate_image).parameters) == ["self", "prompt"]
    assert list(inspect.signature(CdpEngine.generate_video).parameters) == ["self", "prompt"]

    client = _FakeCdpClient()
    engines: dict[str, Any] = {
        "official": FakeEngine(
            "official",
            {"code", "chat"},
            chunks=[Chunk(kind="text_delta", text="real ")],
        ),
        "noise": FakeEngine("noise", {"chat", "code", "goals", "ideas", "feed", "sessions"}),
        "cdp": CdpEngine(client=client),  # real class, injected fake client
    }
    server = MCPServer(router=Router(engines, policy_path=policy_path), engines=engines)

    def call(name: str, arguments: dict[str, Any]) -> dict[str, Any]:
        return {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        }

    chat = await server.handle(
        call("muse_chat", {"message": "refactor this function"})
    )
    assert chat["result"]["content"][0]["text"] == "real "
    assert engines["official"].chat_calls  # went through the real Router.stream

    image = await server.handle(call("muse_generate_image", {"prompt": "a cat"}))
    video = await server.handle(call("muse_generate_video", {"prompt": "a dog"}))
    assert json.loads(image["result"]["content"][0]["text"])["url"].endswith("a.png")
    assert json.loads(video["result"]["content"][0]["text"])["url"].endswith("a.mp4")
    assert [path for path, _body in client.posts] == [
        "/v1/images/generations",
        "/v1/videos",
    ]
    assert [body["prompt"] for _path, body in client.posts] == ["a cat", "a dog"]


async def test_mcp_dispatch_with_real_router_and_real_cdp_engine(tmp_path):
    await _exercise_mcp_pinning(tmp_path / "none.yaml")


async def test_pinning_ignores_developer_default_policy(tmp_path, monkeypatch):
    """Finding 5: the pinning test must not read the developer's real routes.yaml."""
    from pathlib import Path

    import muse_cli_bridge.router as router_module

    hostile = tmp_path / "routes.yaml"
    hostile.write_text("engines: [cdp]\n", encoding="utf-8")
    monkeypatch.setattr(router_module, "_DEFAULT_POLICY_PATH", hostile)

    real_read_text = Path.read_text

    def guarded_read_text(self, *args, **kwargs):
        if Path(self) == hostile:
            raise AssertionError("pinning scenario read the developer's routes.yaml")
        return real_read_text(self, *args, **kwargs)

    monkeypatch.setattr(Path, "read_text", guarded_read_text)
    await _exercise_mcp_pinning(tmp_path / "none.yaml")
