# bridge-acp-inbox — Frente D (itens 7+8) pro muse-cli-bridge

Crate Rust puro, drop-in no workspace de `rianprei/muse-cli-bridge`.
Deps: só `serde`/`serde_json` (já existem no workspace). Sem rede, sem
listener, sem segredo em log, audit append-only.

## 7. ACP (Agent Client Protocol) — `src/acp.rs`

Servidor de agente JSON-RPC 2.0 newline-delimited sobre stdio, o transporte
que Zed e JetBrains falam com agentes externos. Superfície v1:

- `initialize` — negocia `protocolVersion` (min cliente/1), anuncia
  `loadSession: false` (honesto, não fingido), `embeddedContext: true`,
  imagem/áudio `false`, `agentInfo: muse-cli-bridge`.
- `session/new` — exige `cwd` absoluto existente; `mcpServers` aceito no
  handshake mas **nunca spawnado** (comando vindo do editor é decisão do
  host, não automática). Retorna `sessionId` + modos de permissão.
- `session/prompt` — achata blocos `text`/`resource`/`resource_link`,
  streama `session/update` (`agent_message_chunk`, `tool_call`), responde
  `stopReason: end_turn|cancelled`.
- `session/cancel` — notificação; turno em espera de permissão rejeita e
  fecha `cancelled`; cancel antes do prompt consome o próximo turno.
- `session/set_mode` — `read-only` | `ask` | `auto`.
- `session/request_permission` (servidor→editor) — no modo `ask`, escrita/
  exec pede `allow_once`/`reject_once`; respostas fora de ordem e outras
  mensagens durante a espera são enfileiradas, não perdidas.

Ferramentas confinadas ao cwd da sessão (`src/tools.rs`): canonicaliza
(symlink incluso), bloqueia `..`, absoluto fora do cwd e symlink-escape;
re-resolve após `mkdir` contra corrida de symlink; caps de 512 KiB
leitura/escrita. Este crate nunca spawna processo — exec é gate
(`check_execute`) pro host prover.

O trabalho de modelo fica atrás de `PromptHandler` — o bridge pluga o
backend Muse real ali. `EchoHandler` é só smoke-test de wiring e diz isso
na resposta. `DelegatingHandler` adiciona prompts
`delegate <agente> <idempotency-key>: <payload>` e `inbox stats`.

Zed (`settings.json`), depois de ligar o subcomando no bridge:

```json
{ "agent_servers": { "Muse CLI Bridge": {
  "command": "muse-cli-bridge", "args": ["acp", "--mode", "ask"] } } }
```

## 8. Inbox assíncrona — `src/inbox.rs`

Delegação entre agentes, at-least-once entrega / exactly-once enqueue:

- `enqueue(key, from, to, payload)` — idempotente: mesma key+payload
  retorna a mensagem original (`deduplicated: true`); mesma key com
  payload diferente = `IdempotencyConflict`, nunca sobrescreve.
- `claim(agent, lease_ttl, max)` — lease com token (urandom 128-bit);
  só o dono do token faz `ack`/`nack`/`extend_lease` (heartbeat).
- Lease expirado volta pra pending sozinho (sweep preguiçoso em toda
  operação) — agente crashado não trava a fila.
- `nack(delay, erro)` — requeue com backoff; estourando `max_attempts`
  (default 5) vai pra dead-letter.
- Persistência: JSON único, escrita atômica tmp+rename+fsync (+fsync do
  diretório no Unix). Arquivo corrompido = erro alto, nunca reset
  silencioso. Single-writer suportado (daemon do bridge); payload/token
  redigidos em `Debug`, fora do audit, `get`/`list` nunca devolvem token.

## Audit — `src/audit.rs`

`AuditSink` append-only (`FileAudit` JSONL, sem API de truncate/delete).
Eventos só com ids/kinds — prompt, payload e token nunca entram.

## CLI (vira subcomando do bridge)

```
bridge-acp-inbox acp [--mode read-only|ask|auto] [--inbox <db>] [--audit <file>]
bridge-acp-inbox inbox --db <path> enqueue --from A --to B --key K --payload P
bridge-acp-inbox inbox --db <path> claim --agent B [--ttl 120] [--max 1]
bridge-acp-inbox inbox --db <path> ack|nack --id ID --token T [--delay S]
bridge-acp-inbox inbox --db <path> list [--agent B] | stats
```

## Integração no muse-cli-bridge

1. Mover este dir pra `crates/bridge-acp-inbox`, adicionar aos `members`
   do workspace e trocar as deps por `serde.workspace = true` /
   `serde_json.workspace = true`.
2. Subcomando `acp` no binário: `AcpServer::new(stdin, stdout, handler)`
   com o handler real do backend Muse (substituindo `EchoHandler`),
   `--audit` apontando pro audit existente do bridge.
3. Inbox atrás do daemon (single-writer): comandos `inbox.*` no protocolo
   do bridge chamando `Inbox` com o db em `~/.local/share/muse-cli-bridge/`.

## Créditos / referências

Protocolo: Agent Client Protocol (Zed Industries + JetBrains,
agentclientprotocol.com). Formato de implementação inspirado nos agentes
ACP abertos citados na tarefa (yodeput/mused, BrokkAi/muse-acp — MIT/Apache);
nenhum código copiado, implementação original neste crate.

## Verificação

`cargo test` 11/11 (8 unit + 3 integração ACP), `cargo clippy
--all-targets -- -D warnings` limpo, `cargo fmt --check` limpo, smoke do
binário release: enqueue dedup, claim→ack→stats e handshake ACP stdio.
