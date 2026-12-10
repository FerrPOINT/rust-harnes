# dsh-cli

Бинарь `dsh-rs` — граница Rust-ядра DeepSeek Harness: one-shot headless-прогон
задачи и SDK JSON-RPC сервер на stdio. Порт TS `apps/cli` (точнее, профилей
`headless` из `packages/bundle/headless` и `sdk` из
`packages/bundle/sdk-app`) по PLAN.md §4 T2.3.

Вместо композиции плагинов через `cordis.yml` — статическая компоновка
workspace-crate'ов (`dsh-loop`, `dsh-llm`, `dsh-session`, `dsh-sdk-server`)
плюс один валидируемый TOML-конфиг. Некорректная конфигурация падает при
загрузке, до старта сессии и сети.

## Сборка

```bash
cargo build -p dsh-cli          # бинарь target/debug/dsh-rs
cargo install --path crates/dsh-cli
```

## Команды

```bash
dsh-rs --profile headless "run the tests"     # ответить на одну задачу и выйти
echo "run the tests" | dsh-rs --profile headless   # задача из stdin (или аргумент `-`)
dsh-rs --profile headless --json "run the tests"   # NDJSON-поток событий прогона
dsh-rs --profile sdk                             # JSON-RPC 2.0 на stdio
dsh-rs --help / dsh-rs --version
```

Headless-профиль создаёт свежую сессию (`session-<uuid>`) в JSONL-хранилище,
поднимает агента `dsh-loop` поверх DeepSeek-провайдера `dsh-llm`, ведёт задачу
до quiescence и печатает результат. По умолчанию в stdout уходит финальный
текст ответа (provider reasoning — в stderr с префиксом `dsh-rs: reasoning:`);
с `--json` — поток событий прогона: открывающее `session`, `status`
(`turn_start`/`step_start`/`step_end`/`turn_end`), `text`, `thinking`,
`tool_call`, `tool_result`, терминальное `final` с reason и ответом. Живой
сбой агента без последующего durable terminal — ошибка (в `--json` также
событие `error`).

SDK-профиль обслуживает тот же состав, что бинарь `dsh-sdk-server` (crate
`dsh-sdk-server`, его публичный `SdkServer` поверх `SdkComposition`):
восемь методов JSON-RPC, уведомления `session.event`/`session.status`,
`approval/request`. stdout принадлежит исключительно JSON-RPC; после
`shutdown`/конца stdin процесс завершается явным `exit(0)` (паритет TS —
блокирующий stdin-поток tokio иначе удерживает runtime).

### Коды завершения

| Код | Значение |
|---|---|
| 0 | успех: headless-завершил turn с reason `completed`; sdk — отработал shutdown |
| 1 | runtime: ошибка конфига, отсутствует credential, сбой прогона, turn с reason ≠ `completed` |
| 2 | usage: грамматика clap и межполевые проверки (задача у sdk-профиля, пустая задача и т.п.) |

## Конфигурация (`dsh-rs.toml`)

Без `--config` читается `./dsh-rs.toml`, если файл существует; иначе —
документированные умолчания. Схема закрытая (`deny_unknown_fields` на всех
секциях), неизвестные ключи — ошибка загрузки.

```toml
[provider]
# Messages API root; fallback: $DEEPSEEK_BASE_URL, затем публичный API.
base_url = "https://api.deepseek.com/anthropic"
# Модель (default "deepseek-flash").
model = "deepseek-flash"
# Усилие reasoning: "off" | "low" | "high" | "max" (опционально).
reasoning_effort = "high"
# Кап output-токенов на запрос: положительное safe-integer (опционально).
max_tokens = 256000

[provider.retry]                # политика retry провайдера (опционально)
mode = "normal"                 # "normal" | "always"
max_retries = 5                 # режим normal
retryable_codes = ["RATE_LIMIT_EXCEEDED"]   # режим normal (опционально)
initial_delay_ms = 500          # начальный backoff
max_delay_ms = 10000            # потолок backoff
jitter_ratio = 0.1              # симметричный jitter

[session]
# Рабочий каталог сессии (default: текущий каталог процесса).
working_directory = "."
# Корень JSONL-хранилища (default: <working_directory>/.dsh-rs/sessions).
sessions_dir = ".dsh-rs/sessions"
```

Валидация при загрузке: закрытая схема, `provider.model` непустой,
`base_url` — HTTP(S)-root без credentials/query/fragment, `max_tokens` и
retry-лимиты — через `DeepSeekConfig::resolve` (та же проверка, что в TS
`resolveAdapterOptions`), `working_directory` — существующий каталог
(канонизируется). Относительный `sessions_dir` разрешается от
`working_directory`.

**Credentials никогда не живут в файле.** API-ключ читается только из env
`DEEPSEEK_API_KEY`; его отсутствие — ошибка запуска (fails loud до старта
сессии), а не `MISSING_CREDENTIAL` в середине прогона. Поле `api_key` в
конфиге отклоняется схемой.

## Проверки и открытые гейты

Автоматический набор (`cargo test -p dsh-cli --locked`):

- unit-тесты конфига: закрытая схема, умолчания, fail-loud валидация;
- e2e против мок-модели (`tests/e2e.rs`): loopback HTTP/SSE-сервер эмитирует
  Anthropic Messages стрим; собранный `dsh-rs` запускается subprocess'ом с
  `DEEPSEEK_API_KEY=test-key` и `provider.base_url` мока:
  - headless `--json`: события stdout (`session`, `status`, `text`, `final` с
    `reason.kind == "completed"`), один запрос `POST /v1/messages` с моделью
    конфига, session JSONL содержит `user/message` задачи,
    `assistant/message` ответа и `turn/end` `completed`;
  - headless текстовый режим: stdout ровно финальный текст, exit 0;
  - sdk-профиль: `initialize` → `session/prompt` → `session/wait` →
    `shutdown` по stdio, уведомление `session.event` с `assistant/message`,
    exit 0;
  - ошибки: usage (exit 2) для неизвестного профиля и задачи у sdk; fail-loud
    (exit 1) для неизвестного ключа конфига, отсутствующего `DEEPSEEK_API_KEY`
    и пустой задачи.

**Открытый ручной gate — live e2e против реального DeepSeek API.** В среде
нет `DEEPSEEK_API_KEY`, поэтому живой прогон не автоматизируется. Ручная
квалификация: `DEEPSEEK_API_KEY=<key> dsh-rs --profile headless "say hello"`
с дефолтным конфигом — ожидается ответ модели в stdout и `turn/end`
`completed` в session JSONL.

## Отступления от TS CLI (осознанные)

- **Нет Cordis plugin loader**: `dsh plugin`, `--patch`,
  `--from-default-profile`, `--dump-config*`, layered env — не переносятся.
  Композиция статическая; один validated TOML заменяет дерево patch-слоёв.
- Профили — закрытое перечисление `headless`/`sdk`; аббревиатура
  `dsh <name>` как `--profile <name>` не реализована (указывайте флаг явно).
- **`--session-id` не перенесён**: `dsh-loop` не восстанавливает сохранённые
  сессии (та же граница зафиксирована в `dsh-sdk-server`), поэтому adoption
  невозможен без ложного обещания продолжения истории.
- Флаги `--permission-mode`/`--approval-policy`/`--add-dir` не перенесены:
  в портированной композиции нет approval/permission-presets/sandbox-policy
  сервисов; сессия стартует с preset `danger-full-access`, sandbox mode
  `danger-full-access` и approval policy `never` (как в `dsh-sdk-server`).
- `--json`-проекция без bounding (`boundJsonLine`: капы 8 КиБ на строку и
  32 КиБ на событие не портированы); остальной формат событий соответствует
  `packages/bundle/headless/src/json-stream.ts`.
- Persona-секция `deployment:persona-prefix` из cordis.patch.yml не портирована
  (как и в `dsh-sdk-server`): system prompt — `SdkSystemPrompt` с секцией
  `harness:identity` и контекстами `working-directory:current`,
  `sandbox:policy`, `approval:policy`; crate делит её с SDK-профилем, не
  дублируя реализацию.
- Отсутствие API-ключа — ошибка запуска (fails loud), тогда как TS сообщает
  `MISSING_CREDENTIAL` в момент запроса.
- Инструменты не подключены (порядок плана: фаза 3): registry пуст, tool-calls
  модели завершаются ошибкой «инструмент не найден» в логе сессии.

## Источники спецификации

- `apps/cli/src/{bin.ts,args.ts,profile-boot.ts}` — launcher, профили, коды
  завершения;
- `packages/bundle/headless/src/{index.ts,startup.ts,json-stream.ts}` —
  one-shot runner, грамматика задачи, `--json`-проекция;
- `packages/bundle/{headless,sdk-app}/cordis.patch.yml` — состав профилей.
