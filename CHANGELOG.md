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
