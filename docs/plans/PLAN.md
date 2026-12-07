# План: переписывание DeepSeek Harness с TypeScript на Rust

Дата: 2026-12-07. Источник фактов: локальный клон `C:\git\wmt-gitlab\deepseek-harness`
(shallow, v0.2.3-alpha.4, срез от 2026-12-05).

## 1. Контекст и цель

DeepSeek Harness (DSH) — агентный harness «всё — плагин» на TypeScript поверх
vendored-фреймворка Cordis. ~1,77 млн строк TS/TSX в `packages/` + `apps/`,
62 группы пакетов, приложения CLI / Electron desktop / Web, Python SDK.

Цель: получить Rust-ядро, которое обслуживает существующие контракты DSH
(JSON-RPC SDK, формат сессий) и постепенно замещает TS-рантайм, не трогая
GUI-клиенты, SDK-клиентов и непортированные плагины.

### Выбранный механизм

**Strangler за JSON-RPC SDK-границей, с форматом сессий как acceptance-оракулом.**

- Rust-ядро реализует протокол `packages/sdk/protocol` и формат
  `packages/session/session-format*`. Клиенты (TS SDK, Python SDK, web,
  desktop) подмены не замечают.
- Записанные snapshot-сессии репозитория (`snapshots/`, keyless replay) —
  готовый регрессионный набор для Rust-ядра без API-ключа.
- Непортированные TS-плагины временно живут в Node-sidecar за тем же
  JSON-RPC (пакет `packages/sdk` уже является таким сервером).

Рассмотренные альтернативы:

| Вариант | Вердикт |
|---|---|
| Полный rewrite «всё сразу» (~1,77M строк) | Отклонён: client 446k + experimental 400k + apps 161k не являются ядром и не окупаются |
| Сначала WASM-плагины (wasmtime) | Отклонено как первый шаг: плагинная модель — следствие, а не предпосылка; сначала нужен работающий loop |
| Транспиляция TS→Rust инструментами | Отклонена: Cordis-идиомы (declaration merging, эффекты) не переводятся механически |

Осознанные ограничения (фиксируем как решения, не как пробелы):

- Runtime-переустановка плагинов и HMR конфига в Rust-ядре **не
  воспроизводятся**: композиция профилей становится статической сборкой
  фичей + конфиг-файлом. Это главная потеря; её принимаем.
- `packages/experimental` (400k) и `apps/desktop` Electron (49k) не
  входят в объём никогда; `client`/`apps/web` — не входят в объём портирования,
  они потребители RPC.
- Один актуальный контракт на каждой границе: Rust-ядро либо обслуживает
  протокол, либо нет; параллельных «упрощённых режимов» не создаём.

## 2. Карта исходника (что читаем)

Слои по реальным пакетам (строки TS, без node_modules/lib):

| Слой | Пакеты | Строк |
|---|---|---|
| Протокол | `sdk/protocol`, `sdk/client`, `sdk/server` (12k); `session/session-format*` + миграции v0→v4 | ~25k |
| Ядро | `core/agent`, `core/agent-loop`, `core/tools`, `core/system-prompt`, `core/session*`, `core/scope` (59k); `session/*` (68k); `llm/*` (47k) | ~174k |
| Загрузка | `boot/*` (40k), `bundle/*` (6k), `preset` (3k) | ~49k |
| Инструменты | `fs` 21k, `shell` 18k, `subprocess` 17k, `mcp` 15k, `sandbox` 12k, `compaction` 10k, `web` 11k, `skill` 9k, `ssh` 7k, `terminal` 6k, `lsp` 6k, прочие мелкие | ~140k |
| Граница | `apps/cli` 19k, `sdk` server | ~31k |
| Вне объёма | `client` 446k, `experimental` 400k, `apps/web` 93k, `apps/desktop` 49k, `python` 9k | ~997k |

Ключевые документы-спецификации (читать перед кодом соответствующей задачи):

- `docs/architecture.md` — turn flow, события, core-пакеты.
- `docs/cordis-primer.md` — семантика эффектов/waterfall (для перевода, не для копирования).
- `packages/core/agent-loop/README.md` — ordering гарантии loop.
- `docs/subsystems/*.md` — по одному на подсистему.
- `snapshots/AGENTS.md` — правила replay-фикстур.

## 3. Целевая структура Rust-workspace

Новый репозиторий (рабочее имя `dsh-rs`), cargo workspace:

```
dsh-rs/
  crates/
    dsh-protocol/      # модели JSON-RPC + SessionEvent (serde tagged enums)
    dsh-session/       # append-only лог, SQLite+JSONL persistence, проекции
    dsh-events/        # typed events, waterfall middleware
    dsh-llm/           # provider seam, стриминг, retry, token meter
    dsh-tools/         # tool registry, ToolStep, guarded execution
    dsh-loop/          # agent loop (turn/step)
    dsh-sdk-server/    # JSON-RPC server (совместим с sdk profile)
    dsh-cli/           # clap CLI (headless)
    dsh-bridge/        # Node-sidecar для непортированных TS-плагинов
  contracts/           # извлечённые JSON Schema + golden-файлы (из T0.1)
  fixtures/            # golden-сессии (из T0.3)
```

Соответствие TS→Rust-идиом (справочник для всех агентов):

| Cordis/TS | Rust |
|---|---|
| `ctx.effect()` / реверсибельные регистрации | RAII: `Drop` на handle регистрации |
| Typed events + declaration merging | `serde(tag=...)` enum; exhaustive `match` вместо `assertNever` |
| Waterfall (`next()`) | middleware-цепочка (tower-стиль), явный `next` вызов |
| `ctx.<service>` | трейт + `Arc<dyn Trait>` в `Context`-структуре |
| llm/stream чанки | `tokio` + `async-stream`, SSE через `reqwest` + `eventsource` |
| SessionEvent JSON | `serde_json`, branded ids — newtype с `Serialize` |
| SQLite (монотонная `SCHEMA_VERSION`) | `sqlx` + миграции, те же файлы миграций |
| MCP | официальный `rmcp` crate |

## 4. Задачи для сабагентов

Формат карточки: цель, источник (что читать), зависимости, результат,
проверка (gate), размер (S <1 дня, M 1–3 дня, L >3 дней для одного агента).

### Фаза 0 — фундамент (строго до остальных)

**T0.1 Извлечение контрактов** — M
- Цель: машиночитаемый контракт протокола и сессий.
- Источник: `packages/sdk/protocol`, `packages/session/session-format`,
  `session-format-catalog`, миграции v0→v4, `docs/subsystems/session.md`.
- Результат: `contracts/` — JSON Schema каждого SessionEvent-дискриминатора
  и каждого JSON-RPC метода (request/response/error), `contracts/CATALOG.md`.
- Gate: schema валидирует все golden-файлы из T0.3 (прогон валидатором).

**T0.2 Golden-корпус сессий** — M
- Цель: эталонные данные для регрессии.
- Источник: `snapshots/session`, `snapshots/sdk`; keyless replay
  (`pnpm run test:snapshot`).
- Результат: `fixtures/` — 20+ реальных session-логов (JSONL+SQLite),
  covering: простой turn, tool calls, compaction, отмена, retry, ошибки.
- Gate: каждый файл проходит валидацию схемами T0.1; инвентарь в
  `fixtures/INDEX.md` (что покрывает каждый файл).

**T0.3 Скелет Rust-workspace** — S
- Результат: cargo workspace по §3, CI: `cargo fmt --check`, `clippy -D warnings`,
  `cargo test`, `cargo deny`. MSRV и toolchain pin.
- Gate: CI зелёный на пустых crate'ах.

### Фаза 1 — ядро (после T0.1/T0.2; T1.1–T1.4 параллельны)

**T1.1 `dsh-session`: персистентность** — L
- Источник: `session/session-persistence*`, `session-format-*-to-*`,
  `core/session-store`, `session/session-projection`.
- Результат: append/read лога, SQLite+JSONL бэкенды, чтение миграций
  v0→v4 (только чтение старых версий, пишем всегда текущую), проекции
  (inbox, stats, turn-outline).
- Gate: round-trip всех golden-файлов: прочитал → записал → байтовый/JSON
  эквивалент событий; чтение каждой старой версии из фикстур.

**T1.2 `dsh-events`: события и waterfall** — M
- Источник: `docs/architecture.md#events`, `docs/event-producer-consumer.md`,
  `vendor/cordis` (семантика, не код).
- Результат: трейты emitter/listener, waterfall с явным `next`, serial
  listeners, отписка через Drop.
- Gate: юнит-тесты порядка/отписки/short-circuit waterfall.

**T1.3 `dsh-llm`: провайдеры и стриминг** — L
- Источник: `llm/llm` (vocabulary + seam), `llm/llm-deepseek`,
  `llm/llm-retry`, `llm/token-meter`, `docs/subsystems/llm-streaming.md`.
- Результат: `LlmProvider` трейт, DeepSeek-адаптер (SSE-стриминг, tool
  calls), retry-политика, подсчёт токенов. Модель ошибок = typed errors.
- Gate: контрактные тесты на записанных SSE-потоках (без сети);
  отмена стрима по `tokio::CancellationToken` корректно завершается.

**T1.4 `dsh-tools`: реестр и pipeline** — M
- Источник: `core/tools`, `core/tool-registry-native`, `docs/subsystems/tools.md`.
- Результат: scoped registry, ToolStep, pre/execute/post pipeline,
  guard-политика (approval seam).
- Gate: юнит-тесты scoping и pipeline-порядка по golden tool/result событиям.

**T1.5 `dsh-loop`: agent loop** — L (критический путь)
- Источник: `core/agent`, `core/agent-loop` (+ его README — ordering),
  turn flow из `docs/architecture.md`.
- Зависимости: T1.1–T1.4.
- Результат: turn/step драйвер: claim → pre-step → prepareCall → stream →
  tool calls → step/end; откат при отмене (ничего не коммитится); serial
  `agent/created`; shutdown ждёт активную работу.
- Gate: replay golden-сессий из T0.2: событийный след Rust-loop совпадает
  с эталоном (допускается нормализация timestamps/ids по таблице
  нормализаторов из snapshots/).

### Фаза 2 — граница

**T2.1 `dsh-sdk-server`** — L
- Источник: `packages/sdk/server`, `sdk/protocol`, `sdk/client`,
  `snapshots/sdk`.
- Результат: JSON-RPC over stdio/WebSocket, все методы sdk-профиля,
  идентичные коды ошибок.
- Gate: существующий TS SDK-клиент и Python SDK (из `python/`) проходят
  свои smoke-сценарии против Rust-сервера без изменений.

**T2.2 Snapshot-parity gate** — M
- Результат: раннер, прогоняющий `snapshots/sdk` + `snapshots/session`
  против Rust-ядра; отчёт о parity по каждой фикстуре.
- Gate: 100% parity по выбранному корпусу (список фиксируется в плане
  приёмки фазы 2).

**T2.3 `dsh-cli`** — M
- Источник: `apps/cli`, профили `headless`/`sdk`.
- Результат: `dsh-rs --profile headless "task"` и `--profile sdk`;
  конфиг-файл профиля (упрощённый cordis.yml → один validated TOML/YAML,
  misconfiguration fails loud).
- Gate: e2e: одна реальная задача headless с мок-моделью и одна —
  с DeepSeek API (manual gate с ключом).

### Фаза 3 — инструменты (параллельные ленты, каждая независима)

Каждая задача: порт одного пакета по образцу T1.4, с тестами из
соответствующих golden-событий `tool/call`→`tool/result`.

| ID | Пакет-источник | Размер |
|---|---|---|
| T3.1 | `fs` (чтение/запись, guard путей) | M |
| T3.2 | `shell` + `subprocess` (request/spec split — шаблон explicit resolve) | L |
| T3.3 | `todo`, `plan`, `goal` (мелкие, можно одной задачей) | M |
| T3.4 | `mcp` (клиент на `rmcp`) | M |
| T3.5 | `compaction` (контекстное сжатие) | M |
| T3.6 | `web` (search/fetch tools) | M |
| T3.7 | `skill` (загрузка навыков) | S |
| T3.8 | `sandbox` (process confinement; платформенно — отдельная квалификация) | L |
| T3.9 | `ssh`, `terminal`, `lsp` | L |

### Фаза 4 — сосуществование и мост

**T4.1 `dsh-bridge`: Node-sidecar** — L
- Цель: непортированные TS-плагины продолжают работать.
- Результат: Rust запускает `dsh --profile sdk-minimal` (Node) как
  subprocess, проксирует tool-вызовы по JSON-RPC; lifecycle: запуск,
  health, остановка, таймауты.
- Gate: сквозной сценарий: Rust-loop вызывает TS-only tool (например,
  `browser-use`) через мост; события в логе идентичны прямому вызову.

**T4.2 Конфиг/креды/телеметрия** — M
- Источник: `settings`, `credentials`, `telemetry`, `account`.
- Результат: чтение существующего Harness home (настройки, credentials
  файлы) без миграции данных; OpenTelemetry-экспорт.

## 5. Граф зависимостей

```
T0.1 ──┬─ T1.1 ─┐
T0.2 ──┼─ T1.2 ─┼─ T1.5 ── T2.1 ── T2.2 ── T2.3 ── T3.x ── T4.1
T0.3 ──┴─ T1.3 ─┘              └──────────── T4.2
       └─ T1.4 ─┘
```

- Параллельно после фазы 0: T1.1, T1.2, T1.3, T1.4 (4 агента).
- Критический путь: T0.1 → T1.1/T1.3 → T1.5 → T2.1 → T2.2.
- Фаза 3: до 5 агентов параллельно, каждому — отдельный crate-модуль
  внутри `dsh-tools` (один crate — один владелец в каждый момент).

## 6. Правила координации сабагентов

1. **Один crate — один агент в один момент.** Общие файлы
   (`Cargo.toml` workspace, `contracts/`) меняет только координатор.
2. **Контракт раньше кода**: сначала типы в `dsh-protocol` (через
   координатора), потом реализации. Изменение контракта = отдельная
   задача, обновляющая всех consumers в том же PR (pre-stable API:
   обновляем каждого потребителя, совместимость слоёв не плодим).
3. **Один актуальный контракт**: никаких fallback-адаптеров «под старый
   формат», кроме заявленного чтения старых session-версий (v0→v4) —
   это часть контракта, а не совместимость.
4. **Модель видно ⟺ залогировано**: любой input, уходящий в модель,
   обязан быть восстановимым из session-лога (наследуем правило DSH).
5. **Gate-first**: задача не считается выполненной без её gate;
   зелёные тесты не отменяют ревью соответствия спецификации.
6. **Ошибки — typed** (`thiserror`), misconfiguration fails loud на
   загрузке; пустых `catch`/молчаливых default нет.
7. Каждый агент оставляет `crates/<name>/README.md`: что портировано,
   из какого TS-пакета, что осознанно отклонено.

## 7. Риски

| Риск | Митигация |
|---|---|
| Скрытые зависимости пакетов через Cordis ctx (не видны в импортах) | T0.1 включает инвентарь `ctx.*` ключей из `docs/architecture.md`; при нехватке ключа — явная ошибка загрузки, не default |
| Snapshot parity не достижим из-за недетерминизма | Таблица нормализаторов из `snapshots/`; спорные фикстуры фиксируем как исключения с причиной |
| SSE-стриминг провайдеров отличается в деталях | Контрактные тесты на записанных потоках до сетевого кода |
| Sandbox/sandbox-платформенные различия (T3.8) | Отдельная квалификация; до неё sandbox остаётся в Node-sidecar |
| Cordis-семантика waterfall/эффектов понята неправильно | T1.2 стартует с пересказа семантики + тестов по `docs/cordis-primer.md`, ревью координатора до массового использования |
| Объём T1.5 (loop) растёт | Loop режется на подэтапы: сначала один turn без compaction/subagent, затем остальное; parity-фикстуры на каждый подэтап |

## 8. Открытые решения

1. **Хостинг dsh-rs**: новый репозиторий в FerrPOINT или вне организации?
   Влияет на CI и crate-реестр. Нужно решение до T0.3.
2. **Минимальный набор parity-фикстур** для T2.2: точный список из
   `snapshots/` выбирается в T0.2; от этого зависит gate фазы 2.
3. **Web/desktop остаются потребителями RPC** — подтверждено структурой
   (`client` чистый потребитель), но live-проверка откладывается до фазы 4.
4. **Node-sidecar — постоянный или временный?** Решается после T3.9 по
   фактическому остатку непортированных плагинов; план допускает оба
   исхода, удаление моста — отдельная задача с чисткой.

## 9. Критерии завершения фаз

- **Фаза 1**: Rust-loop воспроизводит событийные следы golden-сессий
  без сети.
- **Фаза 2**: существующие TS/Python SDK работают против Rust-сервера;
  CLI выполняет реальную headless-задачу.
- **Фаза 3**: каждый портированный tool проходит свои golden-события;
  непортированные работают через мост.
- **Фаза 4**: полный пользовательский сценарий (web UI → Rust core →
  модель → tools) без Node-ядра в основном пути; sidecar только для
  явно перечисленных плагинов.
