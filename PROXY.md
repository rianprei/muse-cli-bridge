# Melhor proxy pro nosso objetivo — DeskDive -> Muse

Estudo de 10 agentes (2026-12-25), números verificados ao vivo no GitHub.
Veredito central: nenhum proxy pronto serve — nosso upstream é Noise com
tradução semântica OpenAI-compat <-> Muse, não HTTP pass-through.
Base certa: axum/hyper próprio (Rust puro), padrões portados abaixo.

## Ranking dos 10 repositórios (referência, não dependência)

| # | Repo | Stars | Licença | Veredito |
|---|---|---|---|---|
| 1 | cloudflare/pingora | 28.510 | Apache-2.0 | S-tier arquitetura: fases, Inflight RAII, retry pré-primeiro-byte. Crate reprovada (TLS C, upstream HTTP) |
| 2 | mitmproxy/mitmproxy | 48.072 | MIT | S-tier design/debug: flow, hooks, server replay. Python fora do caminho |
| 3 | envoyproxy/envoy | 29.458 | Apache-2.0 | Topo resiliência: bulkhead, retry budget, outlier, RED. xDS/LB overkill |
| 4 | haproxy/haproxy | 7.086 | GPL-2.0 | Padrão-ouro timeouts/orçamentos/histerese. Só ideias (GPL) |
| 5 | nginx/nginx | 34.650 | BSD-2 | Semântica SSE: buffering off, idle != total, abort propaga |
| 6 | caddyserver/caddy | 80.473 | Apache-2.0 | Plano de controle: config atômica, admin, logs redigidos, retry disciplinado |
| 7 | traefik/traefik | 66.180 | MIT | Middleware declarativo, circuit breaker, token bucket por key |
| 8 | plabayo/rama | 1.324 | MIT/Apache-2.0 | Melhor framework Rust embutível, pré-1.0; não adotado |
| 9 | elazarl/goproxy | 6.786 | BSD-3 | Handler componível, allowlist dura, CONNECT negado |
| 10 | openresty/openresty | 14.256 | BSD-2 bundle | Fases/hooks como desenho; Lua fora |

Fora do top-10: sozu (AGPL, crypto C), linkerd2-proxy (melhor código
Tower p/ estudar), ferron (jovem/RC), river (morto), squid/tinyproxy
(forward proxy, GPL, superfície errada), hyper-proxy (categoria errada).

## O que foi implementado (crates/bridge-server/src/gateway.rs + http.rs)

- Bulkhead Envoy: max_inflight=4, fila 30s, depois 503 + Retry-After.
- Circuit breaker Traefik/Envoy: 5 falhas de transporte -> open 30s ->
  half-open com 1 probe; sucesso fecha. Cliente/cancel não conta.
- Retry só pré-aceite (engine 503), máx 2, budget Envoy <=20% (mín 3),
  backoff full jitter teto 5s. Nunca após chunk. Sem hedging.
- Timeouts HAProxy/NGINX separados: first-byte 180s, idle 90s,
  total 900s, fila 30s. Heartbeat SSE `: ping` 15s sem mascarar
  upstream morto (idle continua valendo).
- SSE NGINX/Caddy: flush por chunk, Cache-Control no-cache,
  no-transform, X-Accel-Buffering: no, sem compressão/cache.
- Flow mitmproxy redigido: anel de 128, só forma/tempos/contagens/
  chunk_kinds — nunca prompt, key ou args. GET /v1/flows.
- Server replay mitmproxy: POST /v1/flows/{id}/replay emite SSE
  sintético determinístico da forma gravada, offline, sem conteúdo.
- Admin Caddy endurecido: GET /healthz, GET /metrics (Prometheus RED +
  saturação + muse_http_* do flow log), atrás da admin-key existente
  (healthz/metrics na classe health, satisfeita por scope models;
  /v1/flows scope models; replay sintético scope chat), loopback-only.
  Body cap 8 MiB. Graceful shutdown com drain flag.
- Config env MUSE_PROXY_* (MAX_INFLIGHT, QUEUE_WAIT_SECS,
  FIRST_BYTE_SECS, IDLE_SECS, TOTAL_SECS, HEARTBEAT_SECS,
  BODY_CAP_BYTES), tudo bounded.

## Limites honestos

- "Melhor do mundo" = melhor desenho conhecido pro objetivo, medido
  localmente (bench de overhead com upstream fake), não benchmark
  contra Pingora/Envoy em produção.
- Retry pressupõe que engine.stream() Err 503 = turno não aceito;
  se um engine futuro enviar antes de errar 503, revisar.
- Breaker conta falha ao fim do stream (status>=500), não por TTFT.
- Sem HTTP/2 downstream, sem idempotency-key dedup, sem reload de
  config em runtime — avaliados e cortados por custo/benefício local.

## Integração (merge na main, 2026-12-25)

Mergeado na main reconciliando com o proxy.rs da frente DeskDive:
proxy.rs continua dono do flow HTTP de toda request (JSONL,
/health + /v1/health, /v1/proxy/flows, client replay debug-only,
brain gate 1 concorrente/15s -> 429 brain_busy, deadline total
600s -> 504 brain_timeout); gateway.rs é a camada de resiliência
dentro dele (breaker/bulkhead checados antes do brain gate pra
falhar rápido, retry pré-aceite, first-byte/idle dentro do
deadline, heartbeat, turn flow com o MESMO flow id do flow HTTP,
/healthz, /metrics, /v1/flows, replay sintético). Concorrência
efetiva = a menor das duas; total efetivo = o menor dos dois.
Falha de sessão dedicada chega como chunk de erro (não 503), então
nunca é retentada. Detalhe operacional: docs/proxy.md.
