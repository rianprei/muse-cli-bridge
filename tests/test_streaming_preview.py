"""Offline tests for the live preview and activity stream."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path

from muse_cli_bridge.engines import noise as mod
from muse_cli_bridge.models import ChatRequest


async def _collect(aiter):
    return [item async for item in aiter]

def _run(coro):
    return asyncio.run(_collect(coro))


def _engine(tmp_path: Path, replies: list[bytes]) -> mod.NoiseEngine:
    transport = mod.NoiseTransport()

    async def request(method, body=None, query=None, timeout=None):
        assert replies, f"unexpected request {method}"
        return replies.pop(0)

    transport._request = request  # type: ignore[method-assign]
    engine = mod.NoiseEngine(cookie_path=tmp_path / "cookies.txt", transport=transport)
    engine._connected = True
    return engine


def test_history_partial_events_stream_as_deltas_then_final(tmp_path: Path) -> None:
    mod._CHAT_STREAM_INTERVAL = 0.01
    mod._CHAT_STREAM_IDLE = 0.05
    partial = {
        "seq": 20,
        "event_name": "message.assistant",
        "display_text": "Só estou",
        "payload": {},
    }
    grown = {
        "seq": 20,
        "event_name": "message.assistant",
        "display_text": "Só estou respondendo",
        "payload": {},
    }
    done = {
        "seq": 20,
        "event_name": "message.assistant",
        "display_text": "Só estou respondendo agora",
        "payload": {"status": "completed"},
    }
    def hist(rows):
        return json.dumps({"ok": True, "result": {"chat_events": rows}}).encode()
    act = json.dumps({"ok": True, "result": {"days": []}}).encode()
    # The loop polls activity after every history read; keep that order.
    engine = _engine(tmp_path, [
        hist([]), b"{}", hist([partial]), act, hist([grown]), act, hist([done]), act,
    ])
    chunks = _run(engine.chat(ChatRequest(messages=[{"role": "user", "content": "hi"}])))
    deltas = [c.text for c in chunks if c.kind == "text_delta"]
    finals = [c for c in chunks if c.kind == "final"]
    assert "".join(deltas).startswith("Só estou respondendo")
    assert len(finals) == 1
    assert finals[0].text == "Só estou respondendo agora"
    assert finals[0].data == {"seq": 20}


def test_activity_rows_are_time_filtered_and_bounded(tmp_path: Path) -> None:
    import time

    now_ms = int(time.time() * 1000)
    recent = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    raw = json.dumps({"result": {"days": [{
        "activities": [
            {"type": "web_search", "title": "Searched: offers", "status": "success", "timestamp": recent},
            {"type": "file_updated", "title": "Updated 1 file", "status_title": "Unzipping extractor", "timestamp": "2020-01-01T00:00:00Z"},
        ]
    }]}}).encode()
    rows = mod._activity_rows(raw, now_ms - 2000)
    assert len(rows) == 1
    assert rows[0]["type"] == "web_search"
    assert rows[0]["title"] == "Searched: offers"
