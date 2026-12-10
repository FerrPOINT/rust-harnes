# dsh-loop

Rust-перенос `@deepseek-ai/dsh-agent-loop` (`packages/core/agent-loop`) вместе с
`packages/core/agent`: драйвер одного полного хода агента — очередь входящих
сообщений, границы turn/step, admission системного промпта, снимок
runtime-контекста, журналирование request header/context, попытки
assistant-стрима с ограниченными повторами и упорядоченный batch вызовов
инструментов с откатом при отмене. Спецификация — read-only TS-источник и
`docs/subsystems/agent-loop.md` апстрима.

Объём фазы T1.5 — **один полный turn без compaction и subagents**; обе
подсистемы сознательно не переносятся (см. «Осознанные решения»).

## Что портировано

- `driver` — `AgentLoop`/`Agent` (`agent.ts`, `driver.ts`): фабрика агентов,
  serial-диспетчер `agent/created` (create() разрешается после доставки
  уведомления подписчикам), `followup`/`steer`/`cancel`/`shutdown`, ожидание
  активной работы при shutdown (`when_idle`), границы `turn/start`–`turn/end`
  с причинами `completed`/`error`/`aborted`, откат захваченного inbox при
  отмене с `keep_inbox`.
- `inbox` — `ReactLoopInbox` (`inbox.ts`): durable-команды
  `splice`/`replace`/`remove`/`clear` над очередями next-turn/next-step,
  claim/return_claims с журналированием `agent/inbox/spliced` (включая
  outcome canceled/discarded), константа `SPLICE_END`.
- `session` — `LoopSession` (`session.ts` драйвера): проверенный append в
  JSONL-хранилище `dsh-session` и folds состояния — inbox, model, retry,
  request_header, request_context, surface, sections, runtime_retained, title.
- `model` — `AgentModel`/`ModelFold`: выбор провайдера/модели, pending →
  used-переход, no-op при повторном выборе действующей пары.
- `prompt` — трейты `SystemPromptService`/`PromptAssembly`, `RenderedSection`,
  admission секций (`system_updates`, `SystemUpdateIntent`) и журналирование
  `system/message` со снимком секций.
- `runtime_context` — проекция runtime-контекста (`runtime-context.ts`):
  первый снимок, skip при совпадении, replace-форма, cleared-форма, экранирование
  `</system-reminder>` в текстах секций.
- `attempt` — одна попытка assistant-стрима: сборка запроса из folds
  (model-visible ⟺ logged), прохождение чанков, журналирование
  `assistant/message` и `assistant/attempt`.
- `retry` — `RetryFold` + `install_llm_retry`: ограниченные повторы по
  resolved-политике провайдера (`dsh-llm`), журналирование задержек.
- `batch` — `execute_tool_batch` (`batch.ts`): группы concurrency-safe вызовов
  с `DEFAULT_MAX_PARALLEL_TOOL_CALLS`, сериализация exclusive-инструментов,
  результаты в порядке модели, синтетический `ABORTED_BEFORE_DISPATCH` для
  незапущенных вызовов при отмене.
- `repair` — `ToolCallRecovery`: восстановление незакрытых tool calls
  предыдущего хода перед новым запросом к модели.
- `title` — fallback-заголовок сессии: 5 слов / 40 байт, срез по границе
  code-point, очистка ANSI/controls; установка через observer на
  `request/context` (коммитится ровно один раз).
- `events` — `AgentChannels`: emitter/serial/waterfall каналы наблюдения и
  перехвата (`created`, `pre_step`, activity cancel и др.) поверх `dsh-events`.
- `error` — `LoopError` (thiserror), включая `Aborted`.

## Осознанные решения

- **Async вместо Effect.** Очередь inbox и отправка событий — `async fn` на
  tokio; синхронный TS-интерфейс с Promise не воспроизводится.
- **`refreshContext` = повторная сборка.** Вместо инкрементального refresh
  assembly собирается заново тем же `SystemPromptService`; folds фиксируют
  результат.
- **Fallback title через observer.** В TS тайминг установки title опирался на
  удачный `defer`; здесь observer на `request/context` коммитит заголовок
  однократно и детерминированно.
- **Без `deepFreeze` и `toolHistory`.** Неизменяемость обеспечивается
  владением/клонированием Rust; история инструментов читается из session-лога.
- **Пути scheduler failure отсутствуют.** Pipeline в Rust типизированно
  тотален на своих стадиях, поэтому TS-ветки восстановления после сбоя
  планировщика не имеют counterpart'а.
- **`{{system}}` в replay-сравнении — wildcard.** Тексты секций системного
  промпта — забота будущего system-prompt crate; gate фиксирует состав,
  имена и порядки секций, а не их текст.
- **Compaction и subagents не перенесены.** Это отдельные подсистемы плана;
  точки интеграции (retained runtime context, границы turn) уже заложены.
- **Не перенесены также**: resume/fork сессий, notice о смене модели,
  jobs-подсистема (fixture-инструмент логирует пару `job/registered` +
  `job/settled` напрямую), provider-режим генерации title.

## Проверка

```bash
cargo test -p dsh-loop
```

20 тестов: unit-покрытие inbox/folds/runtime-context/title/batch/driver (16) и
replay-гейт четырёх golden-сессий `fixtures/session/` (`text-turn`,
`tool-call-turn`, `parallel-tool-calls`, `empty-response-retry-current`):
записанные стримы воспроизводятся mock-провайдером, итоговый session-лог
сравнивается с golden-файлом с нормализацией `seq`/`time`, timestamp-полей
(по присутствию), длин `dt` и плейсхолдеров `{{cwd}}`/`{{tools}}`/`{{system}}`/
`{{name:N}}`.
