# dsh-tools

Rust-перенос `@deepseek-ai/dsh-tools` (`packages/core/tools`): scoped-реестр
инструментов и guarded execution pipeline для фазы 1 переноса
(см. `docs/plans/PLAN.md`). Спецификация — read-only TS-источник и
`docs/subsystems/tools.md` апстрима.

Crate владеет только реестром и pipeline; конкретные инструменты
(filesystem, shell, …) живут в своих crate'ах, batch/PTC-планировщик — в
agent loop (T1.5).

## Что портировано

- `tool` — `ToolDefinition` (`contracts.ts`) как трейт `Tool`:
  `name`/`description`/`parameters`/`defer_loading`, `execute`,
  `render`/`presentation_meta`, `is_concurrency_safe`,
  `project_content`/`finalize_content`; регистрационная валидация
  (`assertToolDefinition`: непустое имя, резерв `run_code`) и проекция схемы
  (`projectToolSchema` — на wire уходят только четыре поля).
- `registry` — contribution routing `ToolsService` (`index.ts`), плоский
  `ToolEntries` (`entries.ts`) и `NativeToolRegistry`
  (`native-registry.ts`): глобальный слой + per-scope слои по parent-цепочке
  (ближний scope shadow'ит дальний), RAII-хэндл `Registration` (порт
  disposer'ов `ctx.effect()`), live-read inclusions через трейт `ToolSource`
  с детекцией циклов, `ToolRestriction` (allow/deny пересекаются по цепочке
  и не маскируют собственные вклады scope), монотонные guard'ы, scoped policy
  hooks. Ошибки композиции громкие: `DuplicateName` (глобальный вариант
  сообщения подсказывает per-agent scope), `InvalidToolComposition` с
  описаниями конфликтующих определений, цикл включений, резерв `run_code`.
  `replace_local_tools` атомарно заменяет выбранные инструменты одного
  владельца в указанной области. Дочерние области этот набор не наследуют.
- `step` — `ToolStep` (`step.ts`): freeze-снимок declarations шага модели;
  `declares` — identity-проверка (тот же `Arc`), поэтому замена/удаление
  инструмента между шагами даёт `UNKNOWN_TOOL`, а повторные вызовы того же
  снимка работают.
- `pipeline` — `ToolExecutionPipeline` (`pipeline.ts`): стадии
  prepare/dispatch/complete, waterfalls `pre-execute`/`execute`/`post-execute`
  с typed-решениями (`PreToolDecision`, `PostToolDecision`), approval seam
  (`ApprovalService` + `ApprovalRequest`), guard'ы после policy, dispatch-time
  recheck захваченного определения, создание success через `render` +
  `presentation_meta` + `concludes_turn`, merge deferred-контекстов (тела
  перед result-owned), канонические исходы отмены `ABORTED` /
  `ABORTED_BEFORE_DISPATCH` (сохраняют additionalContexts),
  `project_content` до post-execute, `finalize_content` ровно один раз для
  каждого исхода, `tools/result` observers.
- `result`/`error` — `ToolExecutionResult` (success/failure), `ToolFailure`
  и коды/имена ошибок (`error-codes.ts`, `contracts.ts`): `UNKNOWN_TOOL`,
  `INVALID_TOOL_COMPOSITION`, `TOOL_CONTEXT_UNAVAILABLE`, `APPROVAL_*`,
  `ABORTED`, `ABORTED_BEFORE_DISPATCH`; формы сообщений совпадают с
  golden-фикстурами (`Error: {message}`, `unknown tool "X"`,
  `the user rejected tool "X"` и т.д.).
- `hooks` — словарь hook'ов (`events.ts`, `pipeline.ts`): waterfall-решения
  и `next`-континуации (`PreExecuteNext`/`ExecuteNext`/`PostExecuteNext`),
  deny-решение с опциональной structured-идентичностью, `block` с
  corrective-feedback, `accept` с XOR-заменой (`PostReplacement` — content
  или value на type level).
- `cancel` — `CancelToken` (роль `AbortSignal`): плоский флаг + `Notify`,
  клоны делят состояние.
- `scope` — `ScopeId` (порт `ScopeKey`-объектов; владелец цепочки — реестр)
  и `SourceId` для детекции циклов включений.

## Осознанные решения

- **PTC.** Шаг с программной поверхностью объявляет `run_code`. Вызовы
  из программы разрешаются по захваченным на этом шаге инструментам и
  повторно проверяются по текущему реестру. Они проходят через ту же
  политику исполнения, что обычные вызовы. Профиль владеет средой языка
  и событиями вложенных вызовов.
- **Batch/параллелизм — T1.5.** `batch.ts` и `DEFAULT_MAX_PARALLEL_TOOL_CALLS`
  принадлежат agent loop; pipeline уже выставляет staged
  prepare/dispatch/complete, а `is_concurrency_safe` — в трейте.
- **Schema DSL не перенесён** (`schema.ts`, `defineTool`, `validateArgs`,
  `ToolArgsError`, output-валидация `validateJsonSchemaValue`,
  `ToolOutputError`): по контракту TS инструмент сам валидирует свои args;
  `render`/`presentation_meta` тотальны по сигнатуре Rust, значения уже
  lossless JSON по типу `serde_json::Value`, поэтому каналы ошибок
  проекторов и snapshot/freeze из TS конструктивно невозможны.
- **Signal replacement/fuse не перенесён.** В Rust drop future уже
  кооперативная отмена в следующей await-точке; `CancelToken` — один флаг,
  wrapper'ы получают его read-only и оборачивают `next` (например,
  `tokio::time::timeout`).
- **WeakMap canonical-токены не перенесены.** Нормализация wrapper-authored
  success повторно вызывает `render` — проекция чистая и идемпотентная, по
  контракту; следствие — счётчик `render` может быть больше, чем в TS
  (поведение результата совпадает).
- **Panics hook'ов не содержатся**, кроме `tools/result` observers
  (`catch_unwind` + `tracing::warn`, outcome неизменен). Typed-сигнатуры
  hook'ов не имеют канала ошибки — TS-catch в waterfalls соответствует
  bug-панике в Rust.
- **Observers синхронные** (`Fn`), не async: это уведомление, а не
  трансформация; Promise-реjection из TS отображается в contained panic.
- **Unscoped restriction запрещена типом**: `restrict` принимает `ScopeId`,
  поэтому отдельной ошибки нет. Пустой фильтр, резерв `run_code` и
  `allow`-имена вне inherited-набора — громкие ошибки.
- **Не перенесены также**: `setRoot`/root-выборка, environment registries,
  system-prompt guidance sections, `tools/change` emit, `displayReason`,
  `AgentToolRegistry` (`agent-tools.ts` — принадлежит agent crate),
  `presentation.ts` (UI-словарь).

## Проверка

```bash
cargo test -p dsh-tools
```

47 тестов: семантика реестра, порядок стадий pipeline, approval seam,
freeze-снимки шага и replay golden-конвертов `tool/result` из
`fixtures/session/hook-cc-pretool-ask`, `fixtures/sdk/tool-error-details`,
`fixtures/session/tool-call-turn` (message, structured error, meta — verbatim).
