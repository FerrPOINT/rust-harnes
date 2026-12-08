# dsh-llm

LLM-шов Rust-ядра DeepSeek Harness: контракт провайдера, адаптер DeepSeek,
provider-owned retry-политика, сборка потока в сообщение и token meter. Порт
пакетов `packages/llm/llm`, `packages/llm/llm-deepseek`,
`packages/llm/llm-retry`, `packages/llm/token-meter` (см. `docs/plans/PLAN.md`,
задача T1.3).

## Что портировано

- `provider` — шов адаптера: трейт `LlmProvider` (`prepare_call` валидирует
  конфиг и материализует adapter-defaults до любого I/O; `stream` отдаёт
  `ChunkStream`), одноразовый `PreparedLlmCall` с owner-токеном (чужой prepared
  call — `INVALID_PREPARED_CALL`), `LlmRequest`, `ChunkStream` (Drop гасит
  producer-task).
- `deepseek` — адаптер официального API (`deepseek-official`):
  - `config` — `DeepSeekConfig::resolve` (единый явный шаг resolve, TS-сообщения
    валидации), каталог моделей (`default_models`: deepseek-flash,
    deepseek-v4-pro), `messages_api_root` (base + `/v1`, без дублирования),
    env-fallback `DEEPSEEK_BASE_URL`/`DEEPSEEK_API_KEY`, пустой ключ трактуется
    как отсутствующий (`MISSING_CREDENTIAL` на запросе).
  - `serialize` — история → wire: developer-сообщения → system-updates
    (text/tool_addition/tool_removal), in-history system updates,
    pairing tool_call/tool_result с ошибками, effort→`thinking`/`output_config`,
    passthrough temperature/stop/tools.
  - `wire` — serialize-only типы запроса Messages.
  - `replay` — `ReplayBlock` с native-подписями thinking; `read_replay`
    валидирует конверт и громко логирует degrade (cross-model подписи не
    переносятся).
  - `transport` — классификация HTTP- и in-band ошибок в provider-neutral
    коды, `retry_after_ms` (число или HTTP-date), `provider_request_id`.
  - `sse` — SSE-парсер + `decode_frame` (in-band `error` → классифицированная
    ошибка).
  - `translate` — события Messages → `StreamChunk` с кумулятивным usage,
    stop_reason→`FinishReason`, refusal→`CONTENT_REFUSED` после биллинга usage,
    проверка tool-arguments (кроме max-tokens усечения).
  - `engine` — cancellable read loop поверх `ByteSource`: per-read idle
    timeout и `CancellationToken` в одном select; терминальные `ABORTED`/
    `TIMEOUT`/`TRANSPORT`.
  - `mod` — `DeepSeekProvider`: reqwest-транспорт без редиректов, заголовки
    (`anthropic-version`, `x-api-key`, `anthropic-beta` при tool-changes,
    session/compact маркеры), материализация defaults в `prepare_call`.
- `error` — `LlmError` с provider-neutral кодами (`codes`), классификаторы
  `is_quota_exceeded_error`/`is_context_window_exceeded_error`, маппинг в
  `LlmFailure` и обратно.
- `retry` — `resolve_retry_policy` (normal/always), `ResolvedRetryPolicy`
  (`decide`, `local_delay`, `policy_key`).
- `assembler` — `BlockAssembler`: единственный канонический алгоритм сборки;
  max-tokens усечение выбрасывает tool-calls и согласованно подрезает replay
  entries; `interrupted_blocks` — единственная безопасная проекция обрыва.
- `assistant_stream` — компактная запись потока попытки: accumulator,
  валидирующий `expand_assistant_stream`, читатели (`stream_usage`,
  `last_assistant_stream_chunk`), `assemble_assistant_stream`.
- `attribution` — публичный `User-Agent` (`AppIdentity`), `launch_suffix`.
- `meter` — `estimate` (фиксированная плотность 4 символа/токен + overheads) и
  `turn_usage` (`derive_turn_token_usage`: точный fold durable lifecycle-событий
  попыток; недоказуемость → `None`).

## Ключевое решение: Messages, а не OpenAI chat-completions

Формулировка T1.3 в PLAN.md называет «OpenAI-совместимый chat-completions».
Фактический TS-провайдер `packages/llm/llm-deepseek` работает по протоколу
**Anthropic Messages** поверх SSE: `POST {api_root}/messages` с заголовками
`anthropic-version: 2023-06-01`, `x-api-key`, `accept: text/event-stream`, и
событиями `message_start`/`content_block_*`/`message_delta`/`message_stop`
(base по умолчанию `https://api.deepseek.com/anthropic`). Карточка устарела;
порт следует фактическому провайдеру, который является источником истины
(`llm-deepseek/src/{config,serialize,sse,translate,transport,replay}.ts`).

## Осознанные решения

- **Отмена не коммитит частичное состояние.** Отменённый вызов завершается
  терминальным `ABORTED`; накопленные дельты остаются у потребителя в
  `BlockAssembler`, чей `interrupted_blocks()` — единственный безопасный
  продукт обрыва.
- **`PreparedLlmCall` одноразовый и привязан к инстансу.** Owner-токен
  (`instance_id`) отклоняет prepared call чужого провайдера до сети.
- **Собственный SSE-парсер** (~100 строк): воспроизводит семантику
  `eventsource-parser`, на которую опирается TS (CRLF/LF/lone CR, strip BOM,
  comment-строки, multi-`data` через `\n`, dispatch только по пустой строке с
  data, незавершённый хвост — не событие). Готовые crate'ы не дают такой
  точности по lone CR/BOM без обёрток, поэтому зависимость не добавлена.
- **Retry-политика принадлежит провайдеру.** `policy_key` байт-совместим с
  `JSON.stringify` TS-ключей в golden-сессиях (сортировка кодов, короткие
  escapes, JS-рендеринг чисел). Запись событий `llm/retry`/`llm/retry-started` —
  собственность agent loop; здесь только политика и детерминированная
  арифметика задержек (random инжектируется).
- **Ошибки typed по `LlmFailure`**: политика читает только `code`, сообщения —
  диагностика. В `INVALID_TOOL_ARGUMENTS` текст ошибки парсинга — от serde_json
  вместо V8-формулировок TS (диагностический текст, не контракт).
- **Без `unwrap`/`expect` вне тестов**; статические regex-классификаторы
  компилируются через `panic!`-helper (build-time инвариант).
- Новые зависимости: `regex` (классификаторы ошибок), `tokio-util`
  (`CancellationToken`) — обе MIT/Apache-2.0.

## Не входит (deferred)

- Image/Files-API pipeline: блоки Image/File громко падают
  `UNSUPPORTED_CONTENT` (wire-модель `image` сохранена для полноты протокола).
- Model listing/discovery, account/OAuth, api-extensions (request extensions).
- Cordis plugin surface (`LlmRuntime` registry, событийная запись llm-retry):
  consumers держат инстанс провайдера per route.

## Открытый live-gate

Live e2e против реального DeepSeek API не выполнен: в среде задачи нет ключа.
Сетевой приёмочный прогон остаётся открытым gate на интеграционной вехе.

## Проверка

```bash
cargo fmt --all -- --check
cargo clippy -p dsh-llm --all-targets -- -D warnings
cargo test -p dsh-llm
```

Все тесты без сети:

- `tests/sse_translate.rs` — фрейминг SSE (CRLF/LF/lone CR, BOM, comments,
  byte-split), `decode_frame`, транслятор (text turn, reasoning+tool_call с
  подписями, empty/refusal/max-tokens, malformed-матрица).
- `tests/assembler.rs` — сборка блоков, max-tokens drop + replay pruning,
  interrupted blocks, stragglers, unknown block.
- `tests/assistant_stream.rs` — упаковка accumulator, snapshot-форма,
  round-trip expand, ошибки валидации, assemble-equivalence.
- `tests/retry.rs` — resolve defaults/валидации с путями, golden `policy_key`,
  матрица `decide` (retry/pass, provider retry-after, always-mode), jitter.
- `tests/cancel.rs` — отмена до/во время потока, idle timeout, transport и
  in-band ошибки, обрыв до `message_stop`.
- `tests/config.rs` — resolve (base_url, thinking/effort, числовые границы,
  каталог, retry-путь, empty key), `messages_api_root`, классификация
  `provider_error` (матрица кодов), `retry_after_ms`, `provider_request_id`.
- `tests/provider.rs` — материализация defaults, отклонение effort/route,
  owner-привязка prepared call, `MISSING_CREDENTIAL`.
- `tests/serialize.rs` — wire-форма, system updates, developer tool-changes,
  pairing-ошибки, replay подписей, effort/max_tokens precedence.
- `tests/turn_usage.rs` — fold lifecycle (single attempt, retry-flow,
  необязательные buckets, противоречия → `None`) и estimate-хэвристики.
