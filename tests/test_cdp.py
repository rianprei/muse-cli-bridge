"""Tests for the CDP engine reusing ``muse2api`` (Task 8).

Everything is injected or offline: the client is a fake, credentials are
discovered from a temporary data directory, and the smoke test builds a FastAPI
app with the in-process mock driver. No network, no login and no secret value.
"""

from __future__ import annotations

import json
from typing import Any

import pytest
from muse_cli_bridge.models import ChatRequest

EXPECTED_CAPABILITIES = {"chat", "image", "video", "multi_account"}


# --- injected fakes -----------------------------------------------------------


class FakeClient:
    """The injectable client contract: ``post(path, json)`` / ``get(path)``."""

    def __init__(self, *, post_response: Any = None, get_response: Any = None) -> None:
        self.post_response: Any = {} if post_response is None else post_response
        self.get_response: Any = {} if get_response is None else get_response
        self.posts: list[tuple[str, Any]] = []
        self.gets: list[str] = []
        self.closed = False

    async def post(self, path: str, json: Any) -> Any:
        self.posts.append((path, json))
        return self.post_response

    async def get(self, path: str) -> Any:
        self.gets.append(path)
        return self.get_response

    async def aclose(self) -> None:
        self.closed = True


def _sse(*events: dict[str, Any]) -> str:
    """Build a well-formed OpenAI-style SSE body terminated by ``[DONE]``."""
    body = "".join(f"data: {json.dumps(event)}\n\n" for event in events)
    return body + "data: [DONE]\n\n"


# --- identity / capabilities --------------------------------------------------


def test_name_and_capabilities_are_exact() -> None:
    from muse_cli_bridge.engines.cdp import CdpEngine

    engine = CdpEngine(client=FakeClient())
    assert engine.name == "cdp"
    assert engine.capabilities() == frozenset(EXPECTED_CAPABILITIES)
    assert set(engine.capabilities()) == EXPECTED_CAPABILITIES


# --- health -------------------------------------------------------------------


async def test_health_degraded_without_accounts_json(tmp_path: Any, monkeypatch: Any) -> None:
    from muse_cli_bridge.engines.cdp import CdpEngine

    monkeypatch.setenv("MUSE_CLI_BRIDGE_CDP_DATA_DIR", str(tmp_path))
    health = await CdpEngine(client=FakeClient()).health()

    assert health.status == "degraded"
    assert "accounts.json" in health.detail
    assert "login" in health.detail.lower()
    # No absolute path, no credential value -- only the expected file name.
    assert str(tmp_path) not in health.detail


async def test_health_ok_with_accounts_json(tmp_path: Any, monkeypatch: Any) -> None:
    from muse_cli_bridge.engines.cdp import CdpEngine

    accounts = tmp_path / "accounts.json"
    accounts.write_text("{}", encoding="utf-8")
    accounts.chmod(0o600)
    monkeypatch.setenv("MUSE_CLI_BRIDGE_CDP_DATA_DIR", str(tmp_path))

    assert (await CdpEngine(client=FakeClient()).health()).status == "ok"


async def test_health_degraded_when_accounts_mode_is_loose(
    tmp_path: Any, monkeypatch: Any
) -> None:
    """A 0644 accounts.json must not be reported as healthy."""
    from muse_cli_bridge.engines.cdp import CdpEngine

    accounts = tmp_path / "accounts.json"
    accounts.write_text("{}", encoding="utf-8")
    accounts.chmod(0o644)
    monkeypatch.setenv("MUSE_CLI_BRIDGE_CDP_DATA_DIR", str(tmp_path))

    health = await CdpEngine(client=FakeClient()).health()

    assert health.status == "degraded"
    assert "accounts.json" in health.detail
    assert "0600" in health.detail
    assert str(tmp_path) not in health.detail


async def test_health_never_leaks_exception_text(monkeypatch: Any) -> None:
    import muse_cli_bridge.engines.cdp as cdp_module
    from muse_cli_bridge.engines.cdp import CdpEngine

    secret = "SUPERSECRET_CDP_VALUE"

    def explode() -> None:
        raise RuntimeError(f"credential discovery failed at {secret}")

    monkeypatch.setattr(cdp_module, "discover_credentials", explode)
    health = await CdpEngine(client=FakeClient()).health()

    assert health.status == "degraded"
    assert secret not in health.detail


# --- chat / SSE mapping -------------------------------------------------------


async def test_chat_maps_chat_completions_sse_to_chunks() -> None:
    from muse_cli_bridge.engines.cdp import CdpEngine

    body = _sse(
        {"choices": [{"index": 0, "delta": {"content": "Hello "}, "finish_reason": None}]},
        {"choices": [{"index": 0, "delta": {"content": "world"}, "finish_reason": None}]},
        {
            "choices": [
                {
                    "index": 0,
                    "delta": {
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_1",
                                "type": "function",
                                "function": {"name": "lookup", "arguments": "{}"},
                            }
                        ]
                    },
                    "finish_reason": None,
                }
            ]
        },
        {"choices": [], "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}},
        {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
    )
    client = FakeClient(post_response={"body": body})
    engine = CdpEngine(client=client)
    req = ChatRequest(messages=[{"role": "user", "content": "hi"}], model="muse-test")

    chunks = [chunk async for chunk in engine.chat(req)]

    assert [chunk.kind for chunk in chunks] == [
        "text_delta",
        "text_delta",
        "tool_call",
        "usage",
        "final",
    ]
    assert "".join(chunk.text for chunk in chunks if chunk.kind == "text_delta") == "Hello world"
    assert chunks[2].data[0]["id"] == "call_1"
    assert chunks[3].data["total_tokens"] == 5
    assert client.posts == [
        (
            "/v1/chat/completions",
            {"messages": req.messages, "model": "muse-test", "stream": True},
        )
    ]


async def test_chat_error_event_yields_error_chunk_without_secret() -> None:
    from muse_cli_bridge.engines.cdp import CdpEngine

    body = (
        "data: "
        + json.dumps({"error": {"message": "SUPERSECRET upstream detail", "type": "server_error"}})
        + "\n\n"
    )
    chunks = [
        chunk
        async for chunk in CdpEngine(client=FakeClient(post_response={"body": body})).chat(
            ChatRequest(messages=[])
        )
    ]

    assert any(chunk.kind == "error" for chunk in chunks)
    assert "SUPERSECRET" not in repr(chunks)


async def test_chat_accepts_raw_sse_string_from_client() -> None:
    """A fake may return the SSE text directly instead of a ``body`` mapping."""
    from muse_cli_bridge.engines.cdp import CdpEngine

    body = _sse({"choices": [{"index": 0, "delta": {"content": "ok"}, "finish_reason": None}]})
    chunks = [
        chunk async for chunk in CdpEngine(client=FakeClient(post_response=body)).chat(
            ChatRequest(messages=[])
        )
    ]
    assert any(chunk.kind == "text_delta" and chunk.text == "ok" for chunk in chunks)
    assert any(chunk.kind == "final" for chunk in chunks)


# --- media methods (duck typed by the MCP adapter) ----------------------------


async def test_generate_image_posts_exact_prompt() -> None:
    from muse_cli_bridge.engines.cdp import CdpEngine

    prompt = "a cat on a skateboard"
    result = {"created": 1, "data": [{"url": "https://images.test/x.png"}]}
    client = FakeClient(post_response=result)

    assert await CdpEngine(client=client).generate_image(prompt) == result
    assert client.posts == [("/v1/images/generations", {"prompt": prompt})]


async def test_generate_video_posts_exact_prompt() -> None:
    from muse_cli_bridge.engines.cdp import CdpEngine

    prompt = "a dolly zoom through the city"
    result = {"id": "task_1", "object": "video", "status": "queued"}
    client = FakeClient(post_response=result)

    assert await CdpEngine(client=client).generate_video(prompt) == result
    assert client.posts == [("/v1/videos", {"prompt": prompt})]


# --- lifecycle ----------------------------------------------------------------


async def test_close_is_safe_without_creating_a_production_client() -> None:
    from muse_cli_bridge.engines.cdp import CdpEngine

    engine = CdpEngine(client=FakeClient())
    await engine.close()  # must not raise and must not touch an injected client


# --- production ASGI client (no injected fake) --------------------------------


async def test_production_client_enters_lifespan_and_serves_real_request(
    tmp_path: Any, monkeypatch: Any
) -> None:
    """Drive a real request through create_app + ASGITransport with its lifespan.

    No fake client is used: the engine must build the in-process client itself,
    enter the FastAPI lifespan (so services are initialized), serve ``/healthz``
    with 200, and exit the lifespan on ``close()``.
    """
    from muse_cli_bridge.engines import cdp as cdp_module

    import muse2api.app as app_module
    from muse2api.config import Settings

    settings = Settings(_env_file=None, data_dir=tmp_path / "data", driver="mock")
    monkeypatch.setattr(app_module, "get_settings", lambda: settings)

    real_create_app = app_module.create_app
    observed = {"entered": 0, "exited": 0}

    def create_app_with_lifespan_spy(*args: Any, **kwargs: Any) -> Any:
        app = real_create_app(*args, **kwargs)
        real_lifespan = app.router.lifespan_context

        def lifespan_context(app: Any) -> Any:
            context = real_lifespan(app)

            class Spy:
                async def __aenter__(self) -> Any:
                    observed["entered"] += 1
                    return await context.__aenter__()

                async def __aexit__(self, *exc: Any) -> Any:
                    observed["exited"] += 1
                    return await context.__aexit__(*exc)

            return Spy()

        app.router.lifespan_context = lifespan_context
        return app

    monkeypatch.setattr(app_module, "create_app", create_app_with_lifespan_spy)

    engine = cdp_module.CdpEngine()  # deliberately no injected client
    client = await engine._get_client()
    response = await client.get("/healthz")

    assert response["status_code"] == 200
    assert response["ok"] is True
    assert observed["entered"] == 1
    assert observed["exited"] == 0

    await engine.close()
    assert observed["exited"] == 1


# --- Step 5: offline smoke test of the real app factory ------------------------


def test_smoke_create_app_with_mock_driver_is_importable_offline() -> None:
    from muse2api.app import create_app
    from muse2api.config import Settings

    app = create_app(Settings(_env_file=None, driver="mock"))
    assert app is not None
    assert app.title == "MuseBridge"


@pytest.mark.parametrize("method", ["generate_image", "generate_video"])
def test_media_methods_accept_one_positional_argument(method: str) -> None:
    """MCP calls ``await call(prompt)`` -- no keyword-only or extra args."""
    import inspect

    from muse_cli_bridge.engines.cdp import CdpEngine

    signature = inspect.signature(getattr(CdpEngine, method))
    positional = [
        name
        for name, param in signature.parameters.items()
        if param.kind in (param.POSITIONAL_ONLY, param.POSITIONAL_OR_KEYWORD)
        and param.name != "self"
    ]
    assert positional == ["prompt"]
