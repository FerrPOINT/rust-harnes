# dsh-protocol

Rust-модели wire-контрактов DeepSeek Harness — единственный источник типов для
фазы 1 переноса (см. `docs/plans/PLAN.md`).

## Что портировано

Типы извлечены не из TS-кода напрямую, а из машиночитаемых схем `contracts/`
(задача T0.1), которые, в свою очередь, переписаны из пакетов
`packages/sdk/protocol`, `packages/session/session-format*`,
`packages/core/session`, `packages/llm/llm`, `packages/llm/llm-retry` и др.
(`x-source` каждой схемы указывает TS-источник).

- `events` — union `SessionEvent` из 65 дискриминаторов
  (`contracts/session-events/index.json`, физический конверт
  `{type, seq, time, data, ignorable?, surfaceOp?, sourceEventSeqs?}`).
- `session` — header-строка лога (`SessionHeader`), открытая запись
  `plugin:*` (`PluginRecord`), диспетчер строки лога (`SessionRecord`,
  `parse_session_record`) с typed-ошибкой `UnsupportedVersion` для v0–v3.
- `message` — `Message`, `ContentBlock`, `MessageSource`, `TokenUsage`,
  вложения (`contracts/common/message.json`).
- `llm` — `LlmFailure`, `LlmCallConfig`, `ToolSchema`, `FinishReason`,
  `StreamChunk`, `AssistantStreamRecord` (`contracts/common/llm.json`).
- `user_questions` — словарь AskUserQuestion (`contracts/common/user-questions.json`).
- `jsonrpc` — конверты JSON-RPC 2.0 и params/result всех 16 методов
  (`contracts/jsonrpc/`).

## Осознанные решения

- **Branded ids — строковые newtype без валидации.** TS-бренды — plain
  strings; golden-фикстуры содержат плейсхолдеры `{{...}}`, поэтому `uuid`
  неприменим. Валидация — дело владеющего сервиса (по контракту).
- **Открытые union'ы сохраняют payload.** `ContentBlock`, `MessageSource`,
  `FinishReason`, `TurnEndReason` merge-extensible: неизвестные kind/type
  десериализуются в вариант `Unknown(serde_json::Value)` без потери данных.
  Известный тег с нарушенной схемой — ошибка, а не fallback.
- **Неизвестный тип события — ошибка десериализации** (`unknown variant`),
  согласно `index.json`; `plugin:*` — отдельный открытый вариант
  `PluginRecord`, разводимый на уровне строки лога.
- **`seq`/`time` обязательны** (физический формат v4). Golden-фикстуры их не
  содержат; нормализация (`contracts/NORMALIZATION.md`) выполняется ридером
  или тестом до десериализации, не типом.
- **Envelope конверта не различает surface/log-only события статически**:
  `surfaceOp`/`sourceEventSeqs` — `Option` на общем конверте; обязательность
  `surfaceOp` у surface-событий — уровень схемы, а не типа.
- **`number` схем → `i64`, измеренные длительности → `f64`.** Счётчики в
  корпусе целочисленные (это сохраняет JSON-эквивалентность round-trip);
  дробные в корпусе наблюдаются только у `durationMs`-семейства и внутри
  непрозрачных `plugin:*`-payloads.
- **`version`/`kind`/`const`-поля**: строковые константы — одновариантные
  enum (`const_string!`), числовые константы (`version: 1|2`) — `u64`
  (serde не выражает числовой `const`).
- **Чтение v0–v3 не реализовано**: это задача T1.1 (миграции). Здесь —
  громкая typed-ошибка с номером версии.

## Проверка

```bash
cargo test -p dsh-protocol
```

- `tests/fixtures_v4.rs` — все `fixtures/**/*.v4.jsonl`: каждая строка
  парсится, self-round-trip и JSON-эквивалентность нормализованному входу;
  покрытие всех 65 типов + header + plugin (4 типа, не наблюдаемые в
  корпусе, покрыты синтетическими строками по схемам).
- `tests/versions.rs` — все старые поколения (`session.jsonl`, `*.v1–v3`)
  дают `UnsupportedVersion { found, expected: 4 }`.
- `tests/jsonrpc.rs` — конверты и вариантные result-типы JSON-RPC.
