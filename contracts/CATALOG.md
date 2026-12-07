# CATALOG — извлечённые контракты DeepSeek Harness (T0.1)

Дата извлечения: 2026-12-07. Источник: локальный клон `C:\git\wmt-gitlab\deepseek-harness` (v0.2.3-alpha.4, срез 2026-12-05).

Все схемы — JSON Schema draft 2020-12. Общие типы — в `common/`, подключены относительными `$ref`. `$id` каждого файла — URL `https://dsh-rs.invalid/contracts/<путь>`, зеркалящий layout, так что относительные ссылки корректно резолвятся и от файловой системы, и от `$id`. Каждая схема события содержит `x-source` (TS-файл:строка), `x-confidence`, при необходимости `x-notes`.

## Сверка с каталогом формата

- Дискриминаторов в `KNOWN_SESSION_EVENT_TYPES` (packages/core/session/src/known-event-types.ts:22): **65**
- Схем событий в `session-events/<ns>/<name>.json`: **65**
- Служебные схемы рядом: `session-events/session-header.json` (header-строка лога, не SessionEvent) и `session-events/plugin-record.json` (открытый вариант `plugin:*`).
- Расхождений: нет.

Уровни уверенности: `exact` — структура переписана из актуального TS-типа (все 65 событий и все методы). Поля, где сам TS-тип открыт (`unknown`, `JsonValue`, merge-extensible union), помечены в notes — это точное отражение контракта, а не догадка. Миграции v0→v4 (packages/session/session-format-v*-to-v*) исторические payload-ы не схематизируют: схемы описывают текущую логическую v4-модель (`SESSION_FORMAT_VERSION = 4`), чтение старых версий — задача T1.1.

## События сессии (session-events/)

Конверт события: `{type, seq, time, data, ignorable?}` + для поверхностных событий (`system/message`, `developer/message`, `user/message`, `assistant/message`, `tool/result`) обязательный `surfaceOp` и опциональный `sourceEventSeqs` (у `assistant/message` `sourceEventSeqs` запрещён). `session-events/index.json` — дискриминированный union всех типов.

| Дискриминатор | Файл схемы | TS-источник | Уверенность | Примечание |
|---|---|---|---|---|
| `turn/start` | `session-events/turn/start.json` | `packages/core/session/src/types.ts:281` | exact |  |
| `turn/end` | `session-events/turn/end.json` | `packages/core/session/src/types.ts:290` | exact |  |
| `step/start` | `session-events/step/start.json` | `packages/core/session/src/types.ts:292` | exact |  |
| `step/end` | `session-events/step/end.json` | `packages/core/session/src/types.ts:294` | exact |  |
| `user/message` | `session-events/user/message.json` | `packages/core/session/src/types.ts:302` | exact | surface; Data is a full UserMessage; producer kind is merge-extensible (see common/message.json messageSource). |
| `developer/message` | `session-events/developer/message.json` | `packages/core/session/src/types.ts:304` | exact | surface; headerSeq required exactly when tool additions are present. |
| `system/message` | `session-events/system/message.json` | `packages/core/session/src/types.ts:322` | exact | surface |
| `assistant/message` | `session-events/assistant/message.json` | `packages/core/session/src/types.ts:333` | exact | surface; Assistant surface events carry no sourceEventSeqs (stream embeds the provider record). |
| `assistant/attempt` | `session-events/assistant/attempt.json` | `packages/core/session/src/types.ts:347` | exact |  |
| `tool/call` | `session-events/tool/call.json` | `packages/core/session/src/types.ts:353` | exact |  |
| `tool/result` | `session-events/tool/result.json` | `packages/core/session/src/types.ts:367` | exact | surface; error allowed only when message.isError is true; meta is tool-owned but JSON-serializable. |
| `request/header` | `session-events/request/header.json` | `packages/core/session/src/types.ts:382` | exact |  |
| `request/context` | `session-events/request/context.json` | `packages/core/session/src/types.ts:394` | exact | RequestContext — packages/core/session/src/types.ts:247. |
| `session/end-seed` | `session-events/session/end-seed.json` | `packages/core/session/src/types.ts:419` | exact |  |
| `compaction/start` | `session-events/compaction/start.json` | `packages/compaction/compaction/src/types.ts:24` | exact |  |
| `compaction/summary` | `session-events/compaction/summary.json` | `packages/compaction/compaction/src/types.ts:34` | exact | Intersection with a rawOutput/llmStreamCall union; llmStreamCall is true iff rawOutput required. |
| `compaction/end` | `session-events/compaction/end.json` | `packages/compaction/compaction/src/types.ts:72` | exact |  |
| `compaction/prune` | `session-events/compaction/prune.json` | `packages/compaction/compaction/src/types.ts:82` | exact |  |
| `agent/inbox/spliced` | `session-events/agent/inbox/spliced.json` | `packages/core/agent/src/types.ts:110` | exact |  |
| `model/selection` | `session-events/model/selection.json` | `packages/core/agent/src/types.ts:121` | exact | ModelSelection — packages/core/agent/src/types.ts:79. |
| `tool/ptc-dispatch-start` | `session-events/tool/ptc-dispatch-start.json` | `packages/core/tool-registry-ptc/src/types.ts:45` | exact | arguments is JSON-normalized unknown (PtcDispatchStartEventData, types.ts:12). |
| `tool/ptc-dispatch` | `session-events/tool/ptc-dispatch.json` | `packages/core/tool-registry-ptc/src/types.ts:61` | exact | PtcDispatchEventData — types.ts:21. |
| `deliverables/presented` | `session-events/deliverables/presented.json` | `packages/deliverables/tool-present/src/types.ts:15` | exact |  |
| `workspace/changes` | `session-events/workspace/changes.json` | `packages/deliverables/workspace-changes/src/types.ts:106` | exact |  |
| `feedback/record` | `session-events/feedback/record.json` | `packages/feedback/command-feedback/src/types.ts:40` | exact | FeedbackRecord — both members optional. |
| `feedback/message-put` | `session-events/feedback/message-put.json` | `packages/feedback/message-feedback/src/types.ts:56` | exact |  |
| `feedback/message-delete` | `session-events/feedback/message-delete.json` | `packages/feedback/message-feedback/src/types.ts:58` | exact |  |
| `goal/change` | `session-events/goal/change.json` | `packages/goal/goal/src/domain.ts:66` | exact |  |
| `action-cards/decision` | `session-events/action-cards/decision.json` | `packages/interaction/action-cards/src/types.ts:71` | exact | data is ActionCardFields (Record<string, JsonValue>), kind-defined. |
| `command/run` | `session-events/command/run.json` | `packages/interaction/commands/src/types.ts:105` | exact | CommandSourceMap currently declares only {kind:'user'} (merge-extensible). |
| `command/done` | `session-events/command/done.json` | `packages/interaction/commands/src/types.ts:112` | exact |  |
| `permission/preset` | `session-events/permission/preset.json` | `packages/interaction/permission-presets/src/index.ts:61` | exact |  |
| `approval/asked` | `session-events/approval/asked.json` | `packages/interaction/user-approval/src/types.ts:44` | exact |  |
| `approval/decided` | `session-events/approval/decided.json` | `packages/interaction/user-approval/src/types.ts:55` | exact |  |
| `approval/policy` | `session-events/approval/policy.json` | `packages/interaction/user-approval/src/index.ts:41` | exact |  |
| `job/registered` | `session-events/job/registered.json` | `packages/jobs/jobs/src/types.ts:59` | exact |  |
| `job/settled` | `session-events/job/settled.json` | `packages/jobs/jobs/src/types.ts:64` | exact |  |
| `llm/retry` | `session-events/llm/retry.json` | `packages/llm/llm-retry/src/types.ts:9` | exact |  |
| `llm/retry-started` | `session-events/llm/retry-started.json` | `packages/llm/llm-retry/src/types.ts:11` | exact |  |
| `plan/mode` | `session-events/plan/mode.json` | `packages/plan/plan-mode/src/index.ts:59` | exact |  |
| `agent-preset/selected` | `session-events/agent-preset/selected.json` | `packages/preset/agent-preset-registry/src/session.ts:30` | exact |  |
| `sandbox/mode` | `session-events/sandbox/mode.json` | `packages/sandbox/sandbox-policy/src/session-mode.ts:33` | exact |  |
| `schedule/change` | `session-events/schedule/change.json` | `packages/schedule/schedule/src/types.ts:631` | exact | Historical: current releases neither append nor read these events into the Host task store. |
| `session-log-deepseek/delivery-accepted` | `session-events/session-log-deepseek/delivery-accepted.json` | `packages/session/session-log-deepseek/src/types.ts:119` | exact |  |
| `session/title` | `session-events/session/title.json` | `packages/session/session-title/src/index.ts:78` | exact |  |
| `session/title-llm-request` | `session-events/session/title-llm-request.json` | `packages/session/session-title-llm/src/index.ts:63` | exact |  |
| `working-directory/change` | `session-events/working-directory/change.json` | `packages/session/working-directory/src/index.ts:62` | exact | Deprecated: no current writer; superseded by workspace-root/change. |
| `workspace-root/change` | `session-events/workspace-root/change.json` | `packages/session/working-directory/src/index.ts:71` | exact |  |
| `subagent/catalog` | `session-events/subagent/catalog.json` | `packages/subagent/subagent/src/catalog.ts:52` | exact |  |
| `subagent/descriptor` | `session-events/subagent/descriptor.json` | `packages/subagent/subagent/src/descriptor.ts:38` | exact |  |
| `subagent/model-selection-policy` | `session-events/subagent/model-selection-policy.json` | `packages/subagent/tool-subagent/src/model-selection-state.ts:12` | exact | Historical: current releases neither append nor read it. |
| `team/mode` | `session-events/team/mode.json` | `packages/team/agent-team/src/types.ts:177` | exact |  |
| `team/member` | `session-events/team/member.json` | `packages/team/agent-team/src/types.ts:179` | exact | Historical roster value; new teammates are subagent catalog entries. |
| `team/task` | `session-events/team/task.json` | `packages/team/agent-team/src/types.ts:181` | exact |  |
| `team/message/queued` | `session-events/team/message/queued.json` | `packages/team/agent-team/src/types.ts:183` | exact | Historical mailbox enqueue. |
| `team/message/delivered` | `session-events/team/message/delivered.json` | `packages/team/agent-team/src/types.ts:185` | exact | Historical acknowledgement. |
| `todo/write` | `session-events/todo/write.json` | `packages/todo/tool-todo/src/types.ts:33` | exact | Whole-list snapshot; latest write wins. |
| `tool-workflow/run-start` | `session-events/tool-workflow/run-start.json` | `packages/workflow/tool-workflow/src/types.ts:47` | exact |  |
| `tool-workflow/agent-start` | `session-events/tool-workflow/agent-start.json` | `packages/workflow/tool-workflow/src/types.ts:52` | exact |  |
| `tool-workflow/agent-end` | `session-events/tool-workflow/agent-end.json` | `packages/workflow/tool-workflow/src/types.ts:57` | exact |  |
| `tool-workflow/run-end` | `session-events/tool-workflow/run-end.json` | `packages/workflow/tool-workflow/src/types.ts:62` | exact |  |
| `web/deepseek-search-llm-request` | `session-events/web/deepseek-search-llm-request.json` | `packages/web/web-search-deepseek/src/provider.ts:90` | exact | Exact secret-free Anthropic-format Messages request body. |
| `hook/invoked` | `session-events/hook/invoked.json` | `packages/experimental/hook-protocol/src/types.ts:19` | exact |  |
| `hook/result` | `session-events/hook/result.json` | `packages/experimental/hook-protocol/src/types.ts:31` | exact |  |
| `image/offload` | `session-events/image/offload.json` | `packages/compaction/compaction-image-offload/src/projection.ts:25` | exact | Message-projection event: imageIndexes nonempty, strictly increasing, depth-first. |

Вне списка KNOWN-дискриминаторов, в том же каталоге:

| Файл схемы | Назначение | TS-источник |
|---|---|---|
| `session-events/session-header.json` | Header-строка лога (`type: "session"`, `version: 4`, строка 0 файла). Физическая запись, в SessionEvent-union не входит | `packages/session/session-format-v3-to-v4/src/validation.ts:19` |
| `session-events/plugin-record.json` | Открытый вариант для `plugin:*`-записей (`plugin:worktree/created`, `plugin:worktree/entered`, `plugin:timeline/tree`, …): тип по шаблону `^plugin:`, `data` — любой JSON | `packages/core/session/src/types.ts:521` |

## JSON-RPC SDK (jsonrpc/)

Транспорт: newline-delimited JSON-RPC 2.0 поверх stdio (`JsonRpcLineTransport`, packages/sdk/protocol/src/transport.ts). id = string|number; запрос = id+method; ответ = id; нотификация = method. Битые строки молча игнорируются. Ошибки: -32601 (нет обработчика), -32603 (исключение обработчика, текст — в message).

| Метод | Направление | Файл | TS-источник |
|---|---|---|---|
| `initialize` | client-to-server | `jsonrpc/initialize.json` | `packages/sdk/protocol/src/types.ts:18` |
| `session/prompt` | client-to-server | `jsonrpc/session-prompt.json` | `packages/sdk/protocol/src/types.ts:71` |
| `session/query` | client-to-server | `jsonrpc/session-query.json` | `packages/sdk/protocol/src/types.ts:101` |
| `session/resume` | client-to-server | `jsonrpc/session-resume.json` | `packages/sdk/protocol/src/types.ts:123` |
| `session/wait` | client-to-server | `jsonrpc/session-wait.json` | `packages/sdk/protocol/src/types.ts:131` |
| `session/working-directory/get` | client-to-server | `jsonrpc/session-working-directory-get.json` | `packages/sdk/protocol/src/types.ts:137` |
| `session/working-directory/set` | client-to-server | `jsonrpc/session-working-directory-set.json` | `packages/sdk/protocol/src/types.ts:143` |
| `shutdown` | client-to-server | `jsonrpc/shutdown.json` | `packages/sdk/protocol/src/types.ts:224` |
| `approval/request` | server-to-client | `jsonrpc/approval-request.json` | `packages/sdk/protocol/src/types.ts:228` |
| `user-question/ask` | server-to-client (host) | `jsonrpc/user-question-ask.json` | `packages/sdk/protocol/src/types.ts:36` |
| `user-question.cancelled` | notification (server→client) | `jsonrpc/user-question-cancelled.json` | `packages/sdk/protocol/src/types.ts:52` |
| `session.event` | notification (server→client) | `jsonrpc/session-event.json` | `packages/sdk/protocol/src/types.ts:158` |
| `session.status` | notification (server→client) | `jsonrpc/session-status.json` | `packages/sdk/protocol/src/types.ts:166` |
| `session.query.completed` | notification (server→client) | `jsonrpc/session-query-completed.json` | `packages/sdk/protocol/src/types.ts:205` |
| `subagent.started` | notification (server→client) | `jsonrpc/subagent-started.json` | `packages/sdk/protocol/src/types.ts:174` |
| `subagent.finished` | notification (server→client) | `jsonrpc/subagent-finished.json` | `packages/sdk/protocol/src/types.ts:182` |

## Общие типы (common/)

| Файл | Содержимое |
|---|---|
| `common/ids.json` | Branded ids (SessionId, SessionSeq, ToolCallId, …) — runtime-строки/числа |
| `common/json-value.json` | Рекурсивный JsonValue durable-границы |
| `common/message.json` | ContentBlock (7 видов), Message по ролям, MessageSource, attachments, TokenUsage |
| `common/llm.json` | LlmFailure, LlmCallConfig, ToolSchema, StreamChunk, FinishReason, AssistantStreamRecord |
| `common/user-questions.json` | AskUserQuestion item/answer/intent |

## Открытости и неоднозначности

1. **Merge-extensible union-ы** (`MessageSourceMap`, `ContentBlockMap`, `TurnEndReasonMap`, `FinishReasonMap`, `CommandSourceMap`): в репозитории ~30 plugin source-kind'ов; схемы перечисляют core-варианты и допускают открытый вариант `{kind: string}` — читатель обязан сохранять неизвестные.
2. **`unknown`/`JsonValue` поля**: `tool/ptc-dispatch(-start).arguments`, `tool/result.meta`, `ReplayEnvelope.*`, `action-cards/decision.data` — сознательно любой JSON.
3. **Исторические события** (схема точная, но текущие writer'ы не пишут): `working-directory/change`, `schedule/change`, `team/member`, `team/message/queued`, `team/message/delivered`, `subagent/model-selection-policy`. Дескриптор `subagent/descriptor` версионируется полем `version` (текущее — 3).
4. **Физическое кодирование**: контракт описывает логическое событие v4. Физический ряд JSONL v2+ (наследуется v4-кодеком) содержит `{type, seq, time, data, surfaceOp?}`; кодек требует плотный `seq` = позиции ряда (session-format-v1-to-v2/src/codec.ts), а `sourceEventSeqs` на диске кодируется диапазонами `[start, end]` (`encodeSeqRanges`). Golden-фикстуры `fixtures/` нормализованы (сняты `seq`/`time`, плейсхолдеры `{{...}}`, свёрнутый `header.tools`) — разметка корпуса и правила чтения описаны в [NORMALIZATION.md](NORMALIZATION.md). SQLite-представление и compact run-ы `SessionFormatEventRun` — в T1.1 по packages/session/session-persistence-*.
5. **Коды ошибок JSON-RPC**: сервер не выделяет предметных кодов — все исключения обработчиков уходят как -32603 с текстом; специальных data-полей на ошибках нет.
6. `compaction/summary`: пересечение объекта с union (rawOutput+llmStreamCall) — выражено через allOf/anyOf.

## Проверка (2026-12-07, фикс-пак по golden-корпусу)

- 89 JSON-файлов: синтаксически валидны; каждая схема проходит метасхему draft 2020-12 (jsonschema 4.26, `check_schema`); все `$ref` между файлами резолвятся (проверка существования документов и `$defs`).
- Golden-корпус `fixtures/`: все строки `session.v4.jsonl` — 66 файлов, 2029 строк (66 header-строк, 7 plugin-строк 3 типов, 64 различных типа событий) — валидируются с нормализацией из [NORMALIZATION.md](NORMALIZATION.md): **0 невалидных**.
- Плейсхолдерные хиты (подстановки корпуса, не нарушения): **276** = 70 × `"tools": "{{tools}}"` + 206 × имён инструментов в `data.header.tools` (сценарии sdk/plan-review, sdk/tool-error-details, session/advanced-toolchain, session/mcp-oauth-error, session/team-historical-records).
- Smoke-валидация 12 синтетических инстансов (включая сквозные refs из jsonrpc в session-events/index.json): OK.
- Не покрыты v4-файлами корпуса 4 типа (схемы опираются только на TS-типы): `schedule/change`, `subagent/model-selection-policy`, `web/deepseek-search-llm-request` (в корпусе есть только в v2/v3-файлах) и `working-directory/change` (отсутствует в корпусе полностью).

