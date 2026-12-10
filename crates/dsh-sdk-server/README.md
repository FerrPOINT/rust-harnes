# dsh-sdk-server

Rust-перенос JSON-RPC SDK-сервера DeepSeek Harness
(`packages/sdk/server` — `@deepseek-ai/dsh-sdk-jsonrpc-server`) вместе со
строчным транспортом `packages/sdk/protocol` (`JsonRpcLineTransport`).
Сервер обслуживает newline-delimited JSON-RPC 2.0 поверх stdio и — как
расширение порта — поверх WebSocket (RFC 6455).

Спецификация — read-only TS-источник и `contracts/`; формат сессий —
golden-фикстуры `fixtures/sdk/`.

## Состав

- `transport` — `JsonRpcPeer`: классификация кадров (id+method = запрос,
  id = ответ, method без id = уведомление), корреляция ответов, исходящие
  запросы с id вида `req_<uuid>`, один writer-task на транспорт. Битые строки
  молча игнорируются (ошибок `-32700`/`-32600` нет, как в TS).
- `server` — `SdkServer`: восемь методов, жизненный цикл сессий (ленивое
  создание на первое обращение), уведомления `session.event`/`session.status`,
  мемоизированный `shutdown`.
- `approval` — мост `approval/request`: глобальный `tools/pre-execute`-хук,
  разрешающий `ask`-решения пайплайна через подключённого клиента; без
  включённого `approvalRequests` решение проходит дальше по водопаду и
  пайплайн отклоняет вызов с идентичностью `APPROVAL_UNAVAILABLE` (паритет TS
  без approval-сервиса).
- `prompt` — `SdkSystemPrompt`: секция `harness:identity` и контексты
  `working-directory:current`, `sandbox:policy`, `approval:policy`.
- `working_directory` — per-session рабочие каталоги: `ensure` с восстановлением
  на исходный каталог, `set` с лексической нормализацией путей (без
  canonicalize, как `path.resolve` в TS) и model-visible уведомлением.
- `composition` — `SdkComposition`: хранилище сессий, провайдеры по id,
  общий `ToolRegistry`.
- `replay` — `ReplayProvider` и загрузчик replay-скриптов
  (`{"streams": [[record, ...], ...]}`) для детерминированного гейта.
- `websocket` — RFC 6455 сервер (см. «Расширение: WebSocket»).
- `bin/dsh-sdk-server` — CLI: `--sessions <dir>` (по умолчанию
  `.dsh-sdk/sessions`), `--listen <addr>` (WebSocket вместо stdio),
  `--replay <file>` (replay-провайдер вместо живого DeepSeek).

## Методы и коды ошибок

Клиентские методы: `initialize`, `session/prompt`, `session/query`,
`session/resume`, `session/wait`, `session/working-directory/get`,
`session/working-directory/set`, `shutdown`. Серверный вызов:
`approval/request`. Уведомления: `session.event`, `session.status`.

Все ошибки — `-32603` с текстом TS verbatim (`TypeError`/`Error.message`
исходника): валидация параметров, `SDK server is not initialized`,
`SDK server is shutting down`,
`unknown DeepSeek Harness SDK runtime method: {method}` и пр. Порядок
проверок повторяет TS-диспетчер: сначала валидация параметров на уровне
диспетчера, затем guard инициализации внутри метода.

`shutdown` отвечает, затем транспорт закрывается; завершение stdin
обрабатывается как graceful shutdown. Процесс завершается явным
`process::exit(0)` (паритет TS): блокирующий stdin-поток tokio иначе
удерживает runtime.

## Отступления от TS (осознанные)

- **D1. Нет skill-каталога.** Skills-сервис не портирован; сообщение
  каталога не эмитится. Гейт выкидывает эти строки golden.
- **D2. `system/message` — только turn/step.** В TS 15 секций системного
  промпта (персона, инструменты и пр. из Cordis-окружения); портированная
  композиция собирает одну секцию `harness:identity`. Гейт фиксирует
  координаты сообщения, не состав секций.
- **D3. Нет `tools` в `request/header`.** Реестр инструментов портированной
  композиции пуст; ключ `{{tools}}` golden не сравнивается (присутствие
  необязательно).
- **D4. Нет секции `subagent:identity`.** Subagents не портированы; гейт
  удаляет секцию из golden runtime-context и пересобирает текст напоминания.
- **D5. Seq-ссылки по длине.** `messageSeqs`/`sourceEventSeqs` сравниваются
  по длине: golden пинит нумерацию исходной записи, а лишние записи порта
  (см. ниже) её сдвигают.
- **D6. Нет `subagent.*`, `query.completed`, user-question событий.** Нет
  соответствующих сервисов.
- **D7. `session/resume` отказывает громко.** `dsh-loop` не восстанавливает
  persisted-сессии; после полной TS-цепочки валидации существующая сессия
  получает `session/resume is not available in this port: ...`. Замещающая
  сессия не создаётся.
- **D8. Inline-изображения не принимаются.** Нет attachment store:
  `SDK image prompt requires an attachment store`; durable-ссылки на
  вложения проходят.
- **D9. `timeZone` без ICU.** Принимаются `UTC` и синтаксически валидные
  IANA `Area/Location`; алиасы не канонизируются.
- **D10. Процессная зона не сэмплируется.** Промпт без `timeZone`
  записывается без `clientTimeZone` (TS подставлял зону процесса).
- **D11. Пути — лексические.** Без разрешения symlink'ов (TS
  `fs.processPath` тоже не канонизирует).
- **D12. `replayState` — по присутствию.** В replay-прогоне replayState
  воспроизводится из записанного finish-чанка verbatim (pi-ai v2); живой
  адаптер пишет собственный конверт (deepseek-messages v1). Гейт сравнивает
  только наличие ключа.
- **Второй ход golden.** Авторский golden `max-tokens-continue` опускает
  `system/message`/`request/header`/`request/context` второго хода; порт
  пишет их на каждый вызов модели. Сравнение — упорядоченная подпоследовательность.
- **Approval при невалидном ответе.** TS бросает TypeError из callback и
  роняет ход; у pre-execute-хука нет канала ошибки, поэтому порт отклоняет
  вызов текстом того же TypeError.
- **Порядок уведомлений.** `session.event` уходят строго в порядке коммита
  (TS однопоточен): broadcast шины в Rust может гонять между продюсерами,
  поэтому сервер держит seq-упорядоченный буфер (`EventOrderer`).

## Расширение: WebSocket

TS-сервер говорит только stdio; WebSocket — расширение порта без эталона.
Контракт: один text-кадр = один JSON-RPC кадр (та же полезная нагрузка, что и
строка stdio), фрагментация собирается, ping/pong и close по RFC 6455,
маскировка клиента обязательна, битые handshake получают `400` и не занимают
слот. Один клиент: после завершения обслуженного соединения сервер
выключается (паритет EOF stdio).

## Проверка

```bash
cargo fmt -p dsh-sdk-server -- --check
cargo clippy -p dsh-sdk-server --all-targets --locked -- -D warnings
cargo test -p dsh-sdk-server --locked

cargo build -p dsh-sdk-server
python3 crates/dsh-sdk-server/tests/gate/sdk_gate.py
```

21 Rust-тест: транспорт (10), матрица протокольных ошибок через провод (5),
approval-потоки allowed-once/rejected/cancelled/disabled/invalid (5),
проводной replay golden `max-tokens-continue` со сверкой лога и
уведомлений (1). Python-гейт (stdlib, 26 проверок) гоняет реальный бинарь:
stdio-валидация, полный replay с golden-сравнением и self-consistency
уведомлений, `text-turn` finalResponse (`SDK snapshot OK`), resume через
перезапуск процесса, WebSocket handshake/методы, exit code 0.

## Открытые задачи

- `session/resume` заблокирован портированием восстановления сессий в
  `dsh-loop` (D7); снятие блокировки убирает отказ и включает полный путь.
- Approval-поток покрыт Rust-тестом с fixture-инструментом, не golden:
  `fixtures/sdk/approval` содержит plugin-записи вне портированной композиции.
- Живой (не replay) прогон против настоящего провайдера — ручной gate,
  требует credentials; контрактный gate детерминирован replay-скриптами.
