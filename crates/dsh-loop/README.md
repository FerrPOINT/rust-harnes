# dsh-loop

Rust-перенос `@deepseek-ai/dsh-agent-loop` (`packages/core/agent-loop`) вместе с
`packages/core/agent`: драйвер одного полного хода агента — очередь входящих
сообщений, границы turn/step, admission системного промпта, снимок
runtime-контекста, журналирование request header/context, попытки
assistant-стрима с ограниченными повторами и упорядоченный batch вызовов
инструментов с откатом при отмене. Спецификация — read-only TS-источник и
`docs/subsystems/agent-loop.md` апстрима.

## Что портировано

- `driver` — `AgentLoop`/`Agent` (`agent.ts`, `driver.ts`): фабрика агентов,
  serial-диспетчер `agent/created` (create() разрешается после доставки
  уведомления подписчикам), `followup`/`steer`/`cancel`/`shutdown`, ожидание
  активной работы при shutdown (`when_idle`), границы `turn/start`–`turn/end`
  с причинами `completed`/`error`/`aborted`, откат захваченного inbox при
  отмене с `keep_inbox`. Драйвер и обслуживание занимают одну фазу агента:
  проверка, резервирование и подписка на завершение используют общую блокировку.
- `inbox` — `ReactLoopInbox` (`inbox.ts`): durable-команды
  `splice`/`replace`/`remove`/`clear` над очередями next-turn/next-step,
  claim/return_claims с журналированием `agent/inbox/spliced` (включая
  outcome canceled/discarded), константа `SPLICE_END`. Позиции вставки и
  удаления вычисляются из того же состояния, к которому применяется событие.
- `session` — `LoopSession` (`session.ts` драйвера): проверенный append в
  JSONL-хранилище `dsh-session` и folds состояния — inbox, model, retry,
  request_header, request_context, surface, sections, runtime_retained, title.
  При открытии сохранённого журнала восстанавливаются проекции, номер
  последнего хода и рабочий каталог. События восстановления записываются
  перед подключением агента. Для статуса и SSE активного запуска Fleet
  `LoopSession::committed_records` читает журнал под той же блокировкой,
  которую использует запись событий.
- `model` — `AgentModel`/`ModelFold`: выбор провайдера/модели, pending →
  used-переход, no-op при повторном выборе действующей пары.
- Режим планирования восстанавливается из `plan/mode`. Команда внутри
  открытого хода и согласованный ответ `exit_plan_mode` записывают выбор
  для следующего шага. Согласование привязано к вызову инструмента и
  сохраняется в `tool/result.meta.planReviewApproved`.
- `prompt` — трейты `SystemPromptService`/`PromptAssembly`, `RenderedSection`,
  admission секций (`system_updates`, `SystemUpdateIntent`) и журналирование
  `system/message` со снимком секций.
- `runtime_context` — проекция runtime-контекста (`runtime-context.ts`):
  первый снимок, skip при совпадении, replace-форма, cleared-форма, экранирование
  `</system-reminder>` в текстах секций.
- `attempt` — одна попытка assistant-стрима: сборка запроса из folds
  (model-visible ⟺ logged), прохождение чанков, журналирование
  `assistant/message` и `assistant/attempt`. Ошибка адаптера при чтении
  потока записывается как терминальный чанк попытки. Её код и данные
  определяют восстановление контекста и повтор запроса.
- `retry` — `RetryFold` + `install_llm_retry`: ограниченные повторы по
  resolved-политике провайдера (`dsh-llm`), журналирование задержек.
- `compaction` — сжатие истории по бюджету последнего маршрута перед
  шагом, ограниченный повтор после переполнения и явный вызов
  `Agent::compact` для свободной сессии. Драйвер сохраняет данные о
  вызове модели, замещающее сообщение и завершение операции. При
  восстановлении журнала результат определяется по записанному замещению.
  Перед суммаризацией драйвер укорачивает большие результаты инструментов.
  При смене модели драйвер проверяет бюджет нового запроса до записи
  нового маршрута. Резюме по умолчанию создаёт предыдущая модель.
- `image_offload` — проекция `image/offload` при чтении журнала. По
  запросу провайдера драйвер отмечает самые ранние изображения во входе
  и повторяет запрос. Для суммаризации он учитывает только изображения
  внутри её входного диапазона.
- `batch` — `execute_tool_batch` (`batch.ts`): группы concurrency-safe вызовов
  с `DEFAULT_MAX_PARALLEL_TOOL_CALLS`, сериализация exclusive-инструментов,
  результаты в порядке модели, синтетический `ABORTED_BEFORE_DISPATCH` для
  незапущенных вызовов при отмене.
- `repair` — `ToolCallRecovery`: фиксация незавершённых вызовов в живом ходе
  и при восстановлении после сбоя. Ход закрывается с теми фактами о вызове,
  которые успели попасть в журнал.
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
- **Подагенты** остаются в плане переноса.
- **Не перенесены также**: fork сессий, notice о смене модели,
  jobs-подсистема (fixture-инструмент логирует пару `job/registered` +
  `job/settled` напрямую), provider-режим генерации title.

## Проверка

```bash
cargo test -p dsh-loop
```

Тесты покрывают inbox, folds, runtime-context, title, batch, driver
и сжатие контекста. Replay-гейт воспроизводит четыре golden-сессии
`fixtures/session/` (`text-turn`,
`tool-call-turn`, `parallel-tool-calls`, `empty-response-retry-current`):
записанные стримы воспроизводятся mock-провайдером, итоговый session-лог
сравнивается с golden-файлом с нормализацией `seq`/`time`, timestamp-полей
(по присутствию), длин `dt` и плейсхолдеров `{{cwd}}`/`{{tools}}`/`{{system}}`/
`{{name:N}}`.
