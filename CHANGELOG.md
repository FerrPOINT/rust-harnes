# Changelog

Все заметные изменения этого проекта фиксируются в этом файле.

Формат — [Keep a Changelog 1.1](https://keepachangelog.com/ru/1.1.0/),
версионирование — [SemVer](https://semver.org/lang/ru/).

## [Unreleased]

### Added

- План переписывания DeepSeek Harness на Rust с декомпозицией на задачи
  сабагентов (docs/plans/PLAN.md).
- Скелет cargo workspace: 9 crate'ов `dsh-*`, гейты fmt/clippy/test.
- Контракты `contracts/`: 65 типов SessionEvent + header + plugin-record,
  JSON-RPC поверхность; проверены на golden-корпусе (фаза 0, T0.1).
- Golden-корпус `fixtures/`: 59 сценариев, 4071 событие, форматы v0-v4
  (фаза 0, T0.2).
- Crate `dsh-protocol`: типы SessionEvent/SessionRecord/JSON-RPC по контрактам
  (T1.0).
- Crate `dsh-events`: типизированные домены событий, Emitter/Serial/Waterfall
  (T1.2).
- Crate `dsh-tools`: scoped registry, guarded pipeline, approval seam,
  golden-replay по фикстурам (T1.4).
- Crate `dsh-llm`: DeepSeek provider (Anthropic Messages поверх SSE),
  retry-политика, BlockAssembler, meter estimate/turn_usage (T1.3).
  Live e2e против реального API — открытый gate (нет ключа в среде).
- Crate `dsh-session`: JSONL/SQLite store-бэкенды, миграции v0→v4,
  проекции inbox/stats/turn-outline (T1.1). Gate: 29 тестов, 88 legacy
  fixtures мигрированы (1938 событий), 66 v4 fixtures round-trip.
- Crate `dsh-loop`: turn/step драйвер (claim → pre-step → prepareCall →
  stream → tool calls → step/end), durable inbox, batch tool calls,
  retry/repair/title, serial `agent/created`, shutdown-wait (T1.5).
  Gate: 20 тестов, replay 4 golden-сессий. Compaction/subagents — открытые
  задачи следующих этапов.
- Crate `dsh-sdk-server`: JSON-RPC SDK-сервер (stdio + WebSocket RFC 6455),
  8 методов sdk-профиля с ленивым созданием сессий, уведомления
  `session.event`/`session.status` в порядке коммита, approval-мост,
  replay-провайдер, коды ошибок идентичны TS (T2.1). Gate: 21 тест +
  контрактный replay `snapshots/sdk` через stdlib python-клиент (26 проверок).
  Отступления D1–D12 зафиксированы в README crate; live-прогон против
  провайдера — открытый gate.
- Crate `dsh-snapshot-parity`: порт нормализаторов session-snapshot
  (normalize.ts, redactSessionSnapshotIds) и раннер replay записанных
  sdk-снапшотов против реального бинаря dsh-sdk-server по stdio JSON-RPC
  (T2.2). Корпус фазы 2 (multi-turn, serial-created,
  session-title-after-turn) проходит с задокументированными oracle-drops
  D1–D5/D12/P1–P4; полный корпус разблокируется инструментами фазы 3.
- Crate `dsh-cli`: бинарь `dsh-rs` — профили headless (один прогон задачи
  через dsh-loop + dsh-llm, текстовый и `--json` вывод) и sdk (stdio
  JSON-RPC через публичный API dsh-sdk-server), validated TOML-конфиг
  (deny_unknown_fields, fails loud), exit codes 0/1/2 (T2.3). Без Cordis
  plugin loader — сознательное упрощение. Gate: 8 unit + 8 e2e против
  loopback SSE мок-модели; live API — ручной открытый gate.
- Crate `dsh-fs`: модельные fs-инструменты read/write/edit/glob/grep
  (порт packages/fs tool-fs + tool-fs-search), policy границы workspace
  (fails loud), bounded read-окна, Myers diff, детерминированный порядок
  glob/grep, spill-хуки; регистрация через публичный API dsh-tools (T3.1).
  Gate: 48 тестов, golden replay TS-снапшотов fs-read/write/edit/
  delete-recreate/glob-sampling. Открыто: observation-policy, apply_patch,
  sandbox escalation, remote environments.
- Crate `dsh-shell`: persistent bash-инструмент (порт packages/shell +
  subprocess): request/spec split, маркерный протокол `bash --norc` на
  scope, bounded stream capture с двухуровневым spill, таймауты через
  kill+пересоздание, словарь ошибок и рендеринг идентичны TS (T3.2).
  Gate: 35 тестов, golden replay bash-tool-turn и bash-spill. Открыто:
  sandbox escalation (T3.8), background jobs, remote environments.
- Crate `dsh-todo-plan-goal`: todo_write с parallel-политикой, plan fold
  (stateVersion 5) с трейтом PlanReviewer, строгий goal fold с CAS-мутациями
  и авторитетом хода из лога; 5 инструментов через dsh-tools registry (T3.3).
  Gate: 36 тестов, побайтовый golden replay todo-write, plan-review (все три
  исхода) и goal-rounds. Открыто: команды /plan и /goal, goal-round-драйвер
  (интеграция agent-loop), секции системного промпта.
- Crate `dsh-mcp`: MCP-клиент — stdio и streamable-http транспорты,
  handshake 2025-06-18, tools/list с пагинацией, McpTool-адаптация в
  dsh-tools registry (mcp__<server>__<name>), McpManager с двухфазным
  connect и откатом namespace (T3.4). Собственный минимальный JSON-RPC
  клиент (rmcp недоступен офлайн). Gate: 32 теста на loopback fixtures,
  golden tool-schemas из snapshots/sdk/mcp-manager. Открыто: reconnect
  supervisor, OAuth, валидация structuredContent по outputSchema.
- Crate `dsh-compaction`: стратегии compaction-basic (resolve конфига с
  TS-инвариантами, выбор диапазона с защитой системной головы и балансом
  tool-пар, побайтовое обрамление summary, shrink-проверка) и
  tool-result-pruner (бюджеты threshold/head/tail, Unicode-safe резка);
  токены — эвристика dsh-llm (T3.5). Gate: 39 тестов, golden replay
  manual-compact (span 8..11) и minimal-image-compaction (span 5..6).
  Интеграция в dsh-loop — отдельная задача координатора.
- Crate `dsh-web`: модельные web-инструменты web_search/web_fetch (порт
  packages/web) с выбором провайдера — deepseek-search-api (QPS 5/с,
  merge/dedup), deepseek-fetch-api и plain http (лимиты 5 MiB/100k chars/
  30s/5 same-origin редиректов). Регистрация всегда; без креда — вызов
  падает WEB_PROVIDER_CREDENTIAL_MISSING до отправки запроса; приоритет
  credential: literal api_key → env → ошибка (T3.6). Gate: 40 тестов,
  golden web-search-endpoint-guidance (byte-compare) и
  web-fetch-transport-failure (WEB_FETCH_CONNECTION_INTERRUPTED).
  Открыто: Messages provider, billing, turndown GFM, классификация errno.
- Crate `dsh-skill`: загрузка SKILL.md, discovery по семи корням
  (ранги 100–600, сортировка (rank, providerOrder, localOrder), first-wins),
  типизированные ошибки SKILL_*, модельный инструмент skill и функции
  каталога с sha256-digest (T3.7). Минимальный YAML-парсер frontmatter
  вместо serde_yaml (отсутствует в lockfile) — подмножество YAML 1.2 core,
  остальное отклоняется громко. Gate: 66 unit + golden replay
  session/skill-load (байт-в-байт). Открыто: Cordis scope layers, кэш
  каталога и skills/change, watchers, non-local environments, слушатели
  agent/pre-step (гейт dsh-loop), presentCall, AbortSignal.
