# muse-bridge-http proxy layer (mitmproxy-inspired, pure Rust)

The HTTP brain proxy (`muse-cli-bridge serve --http 127.0.0.1:8765`,
DeskDive `openai-compat` -> Noise/Muse) borrows mitmproxy's *concepts*,
ported to Rust in `crates/bridge-server/src/proxy.rs` + `http.rs`.
No Python mitmproxy runs in the path; the bridge stays 100% Rust.

## What came from mitmproxy, and where it landed

| mitmproxy | here |
| --- | --- |
| Flow (request/response pair, inspectable) | Every request is a redacted **flow**: `flow_id` (= `x-request-id`, echoed as `x-flow-id`), method, path, status, duration, request/response bytes, model, tool-call count, stream flag, classified error. Metadata only — never body, prompt, key or cookie. |
| Flow dump file (`mitmdump -w`) | JSONL flow log, rotated at 5 MiB (one generation, `flows.jsonl.1`), mode 0600. |
| Flow list / filter UI | `GET /v1/proxy/flows?limit=N` (scope `models`): newest-first redacted flows from an in-memory ring (100). No filter language; `jq` on the JSONL covers it. |
| Event log | Structured journal line per completed flow (`bridge http request_id=... error=<class|->`) plus the JSONL record. Streaming flows are recorded when the body completes or the client disconnects, so duration/tool-calls are real. |
| Options (`--set`) | Env options, read once at startup (table below). |
| Client replay (`-C`) | `POST /v1/proxy/replay/{flow_id}` (scope `chat`) — **only** for flows captured under explicit debug. |
| Server replay (`-S`), intercept/modify, addons/hooks | **Not ported, on purpose.** This is an authenticated local brain path; in-flight mutation, canned responses or plugin code would break the auth/redaction invariants. Hook points are the flow record, metrics and error classification. |
| Error handling | Classified errors (`auth`, `scope`, `bad_request`, `not_found`, `brain_busy`, `timeout`, `upstream`, `unavailable`, `server`, `client`) in flows/health; client-facing bodies stay fixed and secret-free, OpenAI-shaped (Anthropic-shaped on `/v1/messages`). |

## Endpoints

- `GET /health`, `GET /v1/health` — uptime, requests total/error,
  latency avg/p95 (last 512 flows), in-flight count, last classified
  error, engine health, proxy options, and the dedicated-session
  indicator (`configured` from `MUSE_BRIDGE_BRAIN_SESSION_NAME`,
  `persisted`/`active` from the session file's existence — the id is
  never read or exposed). Auth: `health` scope, or `models` so the
  existing DeskDive key (`models,chat`) works unchanged. 503 when the
  engine reports unavailable; the metrics body is still returned.
  Note: the health flow itself is recorded after its body completes,
  so totals lag by the in-flight health request.
- `GET /v1/proxy/flows?limit=N` — redacted recent flows (scope `models`).
- `GET /healthz` — gateway health: breaker state, inflight/max,
  requests/errors, draining, dedicated-session indicator. Auth:
  `health` scope (or `models`, as above). Always 200; read `ok` /
  `breaker` in the body.
- `GET /metrics` — Prometheus text: gateway RED + saturation
  (`muse_proxy_*`) plus HTTP flow totals (`muse_http_*`). Auth:
  `health` scope (or `models`).
- `GET /v1/flows` — gateway turn flows (scope `models`): shape,
  timings, chunk kinds, retries; same flow id as the HTTP flow.
- `POST /v1/flows/{id}/replay` — synthetic server replay (scope
  `chat`): deterministic SSE from the recorded chunk-kind shape,
  offline, no content was ever stored.
- `POST /v1/proxy/replay/{flow_id}` — client replay (scope `chat`).
  Forced non-streaming, same brain gate + deadline, response shaped
  like the original surface, `x-replay-of` header set. Without a
  debug capture: `409` with code `replay_unavailable`.

## Brain gate, timeout, retry

DeskDive sends one brain request at a time, so the gate defaults to
**1 concurrent** chat/messages request (streaming holds its permit
until the stream ends). A concurrent request queues up to
`MUSE_BRIDGE_PROXY_QUEUE_TIMEOUT_SECS` (default 15), then gets
`429` `{"error":{"code":"brain_busy","type":"rate_limit_error",...}}`
with `Retry-After: 2` — DeskDive can show/retry that instead of
piling onto the dedicated session. No automatic retry is done
server-side: re-sending a brain prompt is the client's decision.

Inside that gate sits the gateway resilience layer (`gateway.rs`,
design record in `PROXY.md`): circuit breaker (5 consecutive
transport failures -> open 30s -> half-open single probe; 4xx and
client cancels count as neither) and bulkhead (default 4 inflight,
30s queue, then `503` + `Retry-After`) are checked *before* the
brain gate so an open circuit fails fast instead of queueing;
effective concurrency is the tighter of the two gates. Retry is
pre-accept only: an engine `503` before any chunk retries at most
twice under a 20%-of-requests budget (min 3) with jittered backoff;
after any chunk there is never a replay, and a dedicated-session
failure (an error chunk, not a 503) is never retried. First-byte
(180s) and idle-between-chunks (90s) timeouts run inside the total
deadline; SSE gets a `: ping` heartbeat every 15s that does not
mask a dead upstream (the idle clock keeps running). Request
bodies are capped at 8 MiB by default.

Each brain request has a **total deadline**
(`MUSE_BRIDGE_PROXY_TIMEOUT_SECS`, default 600) covering queue wait,
engine start and streaming. Buffered expiry: `504` code
`brain_timeout`. Streaming expiry: an SSE error frame, then close.

## Options (env, read at startup)

| env | default | meaning |
| --- | --- | --- |
| `MUSE_BRIDGE_PROXY_DEBUG` | off | `1` enables replay capture (below). |
| `MUSE_BRIDGE_PROXY_TIMEOUT_SECS` | 600 | total brain deadline (1..3600). |
| `MUSE_BRIDGE_PROXY_QUEUE_TIMEOUT_SECS` | 15 | gate queue wait before 429 (0..600). |
| `MUSE_BRIDGE_PROXY_MAX_CONCURRENT` | 1 | concurrent brain requests (1..16). |
| `MUSE_BRIDGE_FLOWS_PATH` | `~/.config/muse-cli-bridge/flows.jsonl` | flow log path; `off` disables the file (ring/metrics stay). |
| `MUSE_BRIDGE_PROXY_REPLAY_DIR` | `~/.config/muse-cli-bridge/replay` | debug capture dir (only used with debug on). |
| `MUSE_PROXY_MAX_INFLIGHT` | 4 | bulkhead cap (1..64). |
| `MUSE_PROXY_QUEUE_WAIT_SECS` | 30 | bulkhead queue wait before 503 (0..300). |
| `MUSE_PROXY_FIRST_BYTE_SECS` | 180 | first-chunk timeout (1..1800). |
| `MUSE_PROXY_IDLE_SECS` | 90 | idle-between-chunks timeout (1..1800). |
| `MUSE_PROXY_TOTAL_SECS` | 900 | gateway total timeout (1..7200); effective total is the earlier of this and `MUSE_BRIDGE_PROXY_TIMEOUT_SECS`. |
| `MUSE_PROXY_HEARTBEAT_SECS` | 15 | SSE heartbeat interval (1..120). |
| `MUSE_PROXY_BODY_CAP_BYTES` | 8388608 | request body cap (1 KiB..64 MiB). |

## Debug replay capture (off by default)

Replay needs the request body, and the body is the prompt — so
capture exists **only** with `MUSE_BRIDGE_PROXY_DEBUG=1` set
explicitly in `serve.env`. Captures are per-flow JSON files
(`<flow_id>.json`, mode 0600, dir 0700), capped at 1 MiB each and
50 files (oldest pruned). Turn debug off and delete the replay dir
when done debugging; nothing is captured while it is off, and the
flow log stays redacted either way.

Typical debug loop:

```sh
# in serve.env: MUSE_BRIDGE_PROXY_DEBUG=1  (then restart the unit)
curl -s -H "Authorization: Bearer $KEY" localhost:8765/v1/proxy/flows?limit=5
curl -s -X POST -H "Authorization: Bearer $KEY" localhost:8765/v1/proxy/replay/<flow_id>
```

## Limits

- `request_bytes` comes from the parsed body on chat/messages, else
  `Content-Length` (chunked non-chat requests may record `null`).
- Client replay covers chat/messages captures only; server replay
  is the synthetic chunk-shape SSE above. No CLI replay, intercept
  or addon system (see table).
- Upstream is the injected `ChatEngine` (Noise/Muse); there is no
  configurable upstream proxy hook, and none was invented.
- Metrics are in-memory since process start; the JSONL is the
  durable record.
