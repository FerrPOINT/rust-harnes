# dsh-events

Typed-инфраструктура событий Rust-ядра DeepSeek Harness — перенос режимов
диспетча Cordis (`docs/architecture.md`, раздел «Events»;
`docs/event-producer-consumer.md`) на статически разделённые домены
(задача T1.2 плана `docs/plans/PLAN.md`).

Домен — параметр типа каждого канала, поэтому слушатели и диспетчеры разных
доменов не смешиваются никогда: ошибка компиляции, а не runtime.

## Что портировано

Три режима диспетча Cordis и RAII-отписка:

| Cordis (TS) | Здесь |
|---|---|
| `ctx.emit` | `Emitter::dispatch` — все наблюдатели по порядку регистрации, awaited, ошибки агрегируются в `EmitError` после завершения всех |
| `ctx.serial` | `Serial::dispatch` — строго по порядку, awaited; первый `Ok(Some(_))` останавливает цепочку (bail-значение) |
| `ctx.waterfall` | `Waterfall::dispatch` + явный `Next::call`: around-middleware, первый зарегистрированный — outermost |
| `ctx.effect()` / disposer | `Subscription` — RAII-страж: `Drop` отписывает |

Слушатель — реализация трейта (`EmitListener`, `SerialListener`,
`WaterfallListener`) или замыкание через `on_fn`. Терминальная операция
waterfall передаётся в `dispatch` вместе с аргументами.

Домены (`dsh_events::domains`):

- `Session` — durable-факты сессии, вещаются после commit; готовая обёртка
  `SessionEventBus` над `Emitter<Session, SessionEvent, Err>`
  (`broadcast` — observe-only по контракту).
- `Agent` — живые события агента: наблюдение (`agent::Emitter`),
  упорядоченное awaited-уведомление (`agent::Serial`, контракт
  `agent/created` / `agent/turn-stopping`), перехват (`agent::Waterfall`,
  контракт `agent/pre-step` / `agent/request-error`).
- `Capability` — швы политик и адаптеров (`fs/*`, `tools/*`, `telemetry/*`),
  те же три режима (`capability::{Emitter, Serial, Waterfall}`).

## Осознанные решения

- **Гонка отписки — snapshot + per-entry флаг.** Диспетч работает по
  снапшоту списка; каждая запись несёт атомарный флаг `removed`. Отписанный
  до своей очереди слушатель пропускается (в waterfall — прозрачно
  делегирует дальше, как `hook.removed` в Cordis); уже идущий вызов
  завершается. Регистрация во время диспетча действует со следующего
  диспетча.
- **`emit` awaited и последователен вместо fire-and-forget.** В Cordis
  `ctx.emit` не ждёт слушателей; здесь проекции обязаны settle до
  продолжения, поэтому `dispatch` await'ит всех и агрегирует ошибки.
  Осознанное расхождение с TS, зафиксировано в плане.
- **«`next()` вызван повторно» — ошибка типа, а не runtime.** `Next::call`
  поглощает `self`: двойной вызов не компилируется. Пропуск `next()`
  (return без вызова) — штатный short-circuit, как в Cordis.
- **Замыкания — `Fn(...) -> BoxFuture` вместо async-closures.** На
  закреплённом toolchain 1.88 именование `CallRefFuture`/`CallOnceFuture`
  нестабильно (`async_fn_traits`), поэтому адаптеры принимают HRTB-замыкания,
  возвращающие `BoxFuture` (`Box::pin(async move { ... })`).
- **Отклонено как неимеющее потребителя (план §1):** HMR и runtime-переустановка
  плагинов, `parallel` и `bail` (bail — sync-частный случай `serial`),
  `prepend`/`once`. Scope-фильтрация не входит в crate: это дело dsh-scope,
  шины инстанцируются per-scope.

## Проверка

```bash
cargo test -p dsh-events
```

- `tests/waterfall.rs` — порядок обёртки, мутация аргументов, замена
  результата, short-circuit, typed-ошибка, typed-отмена, удаление середины
  цепочки во время диспетча, пустая цепочка.
- `tests/serial.rs` — порядок, bail-значение, аборту ошибки.
- `tests/emit.rs` — все наблюдатели вызываются, агрегация ошибок после
  завершения всех.
- `tests/subscription.rs` — отписка во время диспетча (emit/serial),
  регистрация со следующего диспетча, drop канала раньше стража.
- `tests/session_bus.rs` — `SessionEventBus` на реальном `SessionEvent`
  из `dsh-protocol`.
