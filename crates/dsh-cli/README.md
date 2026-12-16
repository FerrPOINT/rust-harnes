# dsh-cli

`dsh-rs` запускает DeepSeek Harness в профилях headless, SDK JSON-RPC на
stdio и Fleet HTTP/SSE. Состав каждого профиля задан в коде Rust.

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
dsh-rs --profile headless --session-id <id> "continue"  # продолжить сохранённую сессию
dsh-rs --profile sdk                             # JSON-RPC 2.0 на stdio
dsh-rs --profile fleet --config developer.toml   # Fleet HTTP/SSE
dsh-rs import-sessions --from ./dsh-sessions --to ./rust-sessions
dsh-rs --help / dsh-rs --version
```

Headless-профиль создаёт свежую сессию (`session-<uuid>`) в JSONL-хранилище
или продолжает сессию, указанную в `--session-id`,
поднимает агента `dsh-loop` поверх DeepSeek-провайдера `dsh-llm`, ведёт задачу
до quiescence и печатает результат. По умолчанию в stdout уходит финальный
текст ответа (provider reasoning — в stderr с префиксом `dsh-rs: reasoning:`);
с `--json` — поток событий прогона: открывающее `session`, `status`
(`turn_start`/`step_start`/`step_end`/`turn_end`), `text`, `thinking`,
`tool_call`, `tool_result`, терминальное `final` с reason и ответом. Живой
сбой агента без последующего durable terminal — ошибка (в `--json` также
событие `error`).

Профиль предоставляет модели `read`, `write`, `edit`, `glob`, `grep`,
`bash` или `pwsh` по платформе, `job_list`, `job_output`, `job_kill`,
`skill` и инструменты подагентов.
Фоновый вызов оболочки возвращает ID для управления из своей сессии.
Запущенная команда продолжает работу в том же процессе, если истёк
таймаут ожидания. Ответ включает ID и вывод, доступный к этому моменту.
При штатном выходе headless останавливает ещё работающие фоновые задания.
При настроенном [LSP](../dsh-remote/README.md) модель может искать определения,
ссылки, реализации и документацию символов в рабочей папке.
Секция `[persistent_bash]` выбирает [Bash через PTY](../dsh-shell/README.md#профиль-persistent-bash)
для профилей, которым нужен постоянный интерактивный shell.
Оба профиля обнаруживают навыки проекта в `.dsh/skills`
и `.agents/skills` и читают установленные пользовательские навыки. Вызов
`/name` добавляет инструкции навыка в контекст и журнал сессии.
По умолчанию в журнале фиксируется режим
`workspace-write`. На Windows штатный инструмент выбирает
[PowerShell](../dsh-shell/README.md#powershell-на-windows). Прямой запуск
PowerShell доступен с явно заданным `danger-full-access`.
На Linux Bash использует Bubblewrap в изолируемых
режимах. При недоступной изоляции инструмент записывает
`SANDBOX_UNAVAILABLE` в результат вызова.
При запуске с `--session-id` рабочий каталог должен совпадать с записанным
проектом. Сессия сохраняет историю, эффективную папку и режим файлового
доступа. Запрос к модели использует провайдер и модель текущего запуска.
Неизвестный ID, дочерняя сессия или сессия под отдельным пресетом дают ошибку.

Драйвер обоих профилей сжимает видимую историю при приближении к бюджету
контекста. Записанные исходные сообщения остаются в журнале. После
переполнения драйвер может повторить запрос с записанным замещением.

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

Явный путь к TOML передаётся через `--config` или `DSH_CONFIG_FILE`. Для
запуска из SDK передайте абсолютный путь в окружении дочернего процесса.
Флаг имеет приоритет над переменной. Для неявного запуска команда читает
`./dsh-rs.toml` или использует значения по умолчанию, если файла нет.
Загрузка отклоняет неизвестные ключи.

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
# Таймаут каждого изображения Files API, миллисекунды.
files_api_timeout_ms = 60000
# Срок хранения загруженного изображения и интервал обновления, секунды.
file_expires_after_seconds = 604800
file_refresh_margin_seconds = 3600
# Размер пачки собственных загрузок при освобождении квоты Files API.
file_quota_cleanup_batch = 100

[provider.images]               # лимиты запросов DeepSeek Messages
max_request_files_bytes = 134217728
max_inline_request_image_bytes = 20971520
max_images_per_request = 600
image_offload_byte_quantum = 67108864
inline_image_offload_byte_quantum = 10485760
image_offload_count_quantum = 20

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
# Корень JSONL-хранилища (DSH_HOME/rust-sessions или ~/.dsh-rs/sessions).
# Явно заданный каталог должен находиться за пределами рабочего каталога.
# Политика новых сессий: read-only, workspace-write или danger-full-access.
permission_mode = "workspace-write"

[compaction]
auto = true
thresholdRatio = 0.8
retainRatio = 0.16
headroomTokens = 65536
```

Секция `compaction` использует имена полей DSH. Она задаёт политику
сжатия для headless, SDK и Fleet. При необходимости можно указать
`retainTokens` вместо `retainRatio` и добавить переопределения
`modelPolicies` для конкретных маршрутов.

Валидация при загрузке: закрытая схема, `provider.model` непустой,
`base_url` — HTTP(S)-root без credentials/query/fragment, `max_tokens` и
retry-лимиты — через `DeepSeekConfig::resolve` (та же проверка, что в TS
`resolveAdapterOptions`), `working_directory` — существующий каталог
(канонизируется). Относительный `sessions_dir` разрешается от
`working_directory`. Если `sessions_dir` пропущен, используется
`$DSH_HOME/rust-sessions` при заданном `DSH_HOME` и `~/.dsh-rs/sessions`
в остальных запусках. Укажите каждому SDK-профилю свой `dsh_home`, чтобы
его сессии и вложения хранились отдельно. Рантайм проверяет расположение журнала с учётом
символических ссылок. Если при выборе пути по умолчанию обнаружится прежний
локальный каталог сессий, CLI сообщит его путь. Перед запуском перенесите его
в отдельный каталог и укажите новый `session.sessions_dir`.

## Учётные данные

При прямом подключении профиль разрешает ссылку `DEEPSEEK_API_KEY`.
Отсутствие значения останавливает запуск до создания сессии. Для ссылки
DeepSeek и шаблонов MCP используется один порядок источников.

1. Раздел `refs` файла `.credentials.yaml` версии 1 в каталоге
   `$DSH_HOME` или `~/.dsh`.
2. Окружение запуска.
3. `.env` каталога, из которого запущен процесс.
4. `.env` каталога Harness.

Используйте существующий YAML-файл DeepSeek Harness или сохраните ссылку
из защищённого источника через стандартный ввод. Команда сохраняет весь
UTF-8-ввод, включая завершающие переводы строки.

```sh
dsh-rs credential set DEEPSEEK_API_KEY < /path/to/private-key
dsh-rs credential unset DEEPSEEK_API_KEY
```

На Linux и macOS файл должен принадлежать
текущему пользователю и быть закрыт для группы и остальных. Размер
каждого источника ограничен 1 МиБ. TOML-профиль хранит ссылки на секреты.
Rust проверяет `.credentials.yaml` примерно раз в секунду и применяет
валидные изменения в работающем процессе. При ошибке чтения действует
последняя валидная версия. Удалённая ссылка снова разрешается из более
низких источников. Окружение запуска и оба файла `.env` читаются при
запуске.

Запись меняет выбранную ссылку под общей блокировкой с TypeScript DSH.
Файл заменяется целиком после записи временного файла в том же каталоге.
Ошибки исходного YAML останавливают запись. Соседние ссылки и записи
плагинов сохраняются. Если YAML-псевдоним связывает правку с другой
записью, команда отказывается менять файл. Пишущие процессы должны
работать в одном пространстве идентификаторов процессов.

DeepSeek использует новый ключ со следующего запроса. Вложения и запросы
в рамках одной операции используют ключ, выбранный в её начале.

## MCP-серверы

Headless, SDK и Fleet, запущенный с явным TOML, читают записи `[[mcp]]`
из файла оператора.
Передайте файл через `--config` или `DSH_CONFIG_FILE` и разместите его
вне рабочего каталога. SDK проверяет это требование и при выборе рабочей
папки клиентом. Каждый процесс подключает собственный набор серверов до
первого запроса. При завершении процесса соединения закрываются.

```toml
[[mcp]]
serverName = "configured"
transport = "streamable-http"
url = "http://127.0.0.1:8080/mcp"
startupTimeoutMs = 5000
```

Для `transport = "stdio"` задайте `command`, при необходимости `args`,
`cwd` и `env`. Эти программы запускает профиль оператора на машине
процесса `dsh-rs` с явно заданным окружением. Используйте доверенные
серверы. Их инструменты получают имена `mcp__<serverName>__<tool>`.
Ошибки настройки и подключения останавливают запуск профиля.
Результаты инструментов входят в обычный журнал сессии.
Для подключённых серверов модель может перечислить ресурсы и шаблоны URI
и прочитать ресурс через MCP. Бинарный результат доступен программному
вызову. В журнале для модели сохраняется описание его длины.

Для подключения с учётными данными задайте в записи сервера
`expandTemplates = true` и укажите ссылку из источников выше. Если значение
передаётся через окружение, префикс `DSH_` исключает переменную из
окружения обычных команд агента.

```toml
[mcp.headers]
Authorization = "Bearer ${credential:DSH_MCP_ACCESS_TOKEN}"
```

Для stdio передайте ссылку в `env` нужного сервера. Пустая или отсутствующая
переменная останавливает запуск с именем ссылки. Разрешённые значения
скрываются из ответов и диагностик MCP.

Для Streamable HTTP с OAuth укажите в записи сервера
`oauth = { credentialKey = "mcp-client/example" }`. Для существующего
гранта сохраните его ключ, адрес MCP и заданные ранее `clientId` и `scope`.
Заголовок `Authorization` формирует OAuth-транспорт.

```sh
dsh-rs mcp authorize example --config /path/to/trusted-profile.toml
```

Откройте показанный URL в браузере на той же машине. `example` соответствует
`serverName`. Команда сохраняет результат в `.credentials.yaml` выбранного
`DSH_HOME`. Если `clientId` не задан, сервер авторизации должен поддерживать
динамическую регистрацию. Зарегистрированный клиент должен принимать
loopback redirect `http://127.0.0.1:<port>/mcp/oauth/callback` с портом,
который выбирается при запуске команды.

Один сервер из профиля можно проверить перед запуском агента.

```sh
dsh-rs mcp probe example --config /path/to/trusted-profile.toml
```

Команда печатает JSON с именем сервера, каталогом и результатом закрытия
соединения. Время подключения и чтения каталога задаёт `--timeout-ms`
(по умолчанию 10000). Параметры `--max-pages` и `--max-tool-names`
ограничивают каталог (16 страниц и 512 имён по умолчанию). Код завершения 1
означает ошибку проверки или очистки. Для OAuth используется сохранённый грант.

Для большого каталога добавьте `toolLoading = "on-demand"` в запись
сервера. Модель получит список имён в системном промпте и выберет нужные
через `mcp__<serverName>__load_tools`. Выбор действует для текущего агента
и делается заново после восстановления сессии.

Для Fleet запускайте `dsh-rs --profile fleet --config /etc/dsh/profile.toml`
с секцией `[fleet]` и нужными записями `[[mcp]]` в этом файле. Каждый
процесс Fleet подключает собственные серверы до публикации готовности.
Fleet Control в текущем формате поколения передаёт модель, персону и
корень skills через `--fleet-descriptor`. Файл этого поколения не содержит
настроек MCP.

## Рабочее окружение SSH

Для headless и SDK на Linux или macOS включите секцию `[ssh]` в доверенном
TOML и передайте его явно через `--config` или `DSH_CONFIG_FILE`. Храните TOML и OpenSSH config
вне локальной рабочей папки. Установите `dsh-ssh-helper` на целевом хосте и
укажите SHA-256 установленного бинарника.

```toml
[session]
working_directory = "/home/operator/harness-local"
sessions_dir = "/home/operator/harness-sessions"

[ssh]
host = "project-host"
openSshConfig = "/home/operator/.ssh/config"
helper = "/opt/dsh/bin/dsh-ssh-helper"
helperHash = "<64 шестнадцатеричных символа в нижнем регистре>"
workspace = "/srv/project"
processMode = "workspace-write"
```

OpenSSH проверяет ключ хоста. Храните алиас закреплённым за одним рабочим
окружением. `ssh.workspace` задаёт удалённый корень. Локальный
`session.working_directory` служит опорной папкой для разрешения путей к
хранилищу. Журналы и вложения остаются локальными. Если задано
`session.permission_mode`, укажите тот же режим, что и в SSH-профиле.
При пропущенном `processMode` доступны `read`, `glob` и `grep`.
На удалённом Linux в режимах с записью доступны также `write` и `edit`
внутри удалённого корня. Для удалённого macOS используйте профиль без
`processMode`.
SDK принимает удалённый корень в `initialize`. Для продолжения headless
с `--session-id` и для `session/resume` действуют записанные алиас, корень
и режим доступа.

Проектные навыки обнаруживаются в удалённых `.dsh/skills` и
`.agents/skills`. Сессия включает обновлённый каталог, загружает инструкции
инструментом `skill` или явным вызовом `/name` и сохраняет их в журнале.

Для Bash на удалённом Linux добавьте `[persistent_bash]` к тому же
конфигу и укажите `ssh.processMode`. Можно задать `timeoutMs` до 600000
и `maxOutputChars` как в [профиле persistent Bash](../dsh-shell/README.md#профиль-persistent-bash).
Каждая сессия открывает свой PTY через helper. Ограниченный процессный режим
требует работающего sandbox на удалённом хосте. При смене рабочей папки
через SDK следующая команда запускается в новом PTY.

Для [навигации по коду](../dsh-remote/README.md#навигация-по-коду-через-lsp)
добавьте `[lsp]` и задайте `ssh.processMode`. Команды и пути языковых
серверов относятся к удалённому Linux. В ограниченном режиме helper
запускает сервер под полностью применённым sandbox в режиме чтения.

В headless и SDK инструмент `subagent` запускает подагента через отдельное
SSH-соединение с тем же профилем. Каталог задачи разрешается физически
внутри удалённого корня. Подагент наследует режим доступа. Его журнал
хранит окружение и каталог для продолжения через `send_message`.

## Исполнение TypeScript через PTC

Для локального Linux или Linux по SSH передайте TOML через `--config`
или `DSH_CONFIG_FILE`. Разместите этот файл вне рабочей папки сессии.

```toml
[ptc]
executable = "/usr/bin/node"
bootstrap = "/opt/dsh/ptc-process.mjs"
```

Оба пути относятся к среде, в которой выполняется программа. Для SSH
укажите `ssh.processMode`. Локальный helper наследует каталог сессии и
применяет её режим доступа. Bootstrap берётся из штатной сборки
Node-исполнителя DSH. Профиль предлагает модели
`run_code`, а доступные инструменты вызываются внутри программы через
`await tools.name(arguments)`. Прямые модельные вызовы этих инструментов
отклоняются. Аргументы и результаты вложенных вызовов сохраняются в
журнале. Для ограниченного режима нужен работающий sandbox в среде
исполнения.

`[ptc]` поддерживает три значения поля `executionMode`.

- `per-call` по умолчанию запускает новый процесс на каждый вызов. Код
  пишется как тело асинхронной функции с `await` и `return`.
- `persistent-in-memory` сохраняет REPL одного агента между вызовами и
  сообщениями. Результат задаёт последнее выражение, поддерживается
  `await` верхнего уровня.
- `vm-script` принимает скрипт с `await` верхнего уровня и итоговым
  выражением. `scriptPersistence = true` сохраняет состояние агента.
  По умолчанию `scriptPersistence = false`, и каждый вызов начинает
  новый процесс.

Память сохраняемого режима очищается при остановке агента, отмене или
тайм-ауте выполняемой программы. При возобновлении сессии из журнала
агент видит историю вызовов и получает пустую среду Node.

## Профиль Fleet

Для поколения, установленного Fleet Control, используйте
`dsh-rs --profile fleet --fleet-descriptor /etc/dsh/fleet.json`. Команда читает
описание поколения и установленный patch, включая роль, skills и выбранный
маршрут модели. Поколение с прямой моделью использует HTTPS Chat Completions
и `DSH_MODEL_API_KEY`. Поколение AI Hub использует подписанный callback.
Состав образа и подготовка данных описаны
[в инструкции по сборке](../../deploy/fleet/README.md).

Для ручного запуска с TOML используйте `--config`.
Добавьте к секциям `[provider]` и `[session]` секцию `[fleet]`.
Укажите фактическую ревизию развёртывания строкой из 64 шестнадцатеричных
символов в нижнем регистре.

```toml
[fleet]
listen = "127.0.0.1:8080"
deployment_id = "developer"
revision = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
token_file = "/run/secrets/dsh-fleet-bearer"
```

Процесс читает bearer-токен из `token_file`. Используйте собственный токен
и `session.sessions_dir` для каждого профиля. При перезапуске сохраните
`deployment_id` и каталог журнала, чтобы найти запуск по исходной ревизии
и ключу. Маршруты и состояние переноса описаны в
[dsh-sdk-server](../dsh-sdk-server/README.md#fleet-httpsse).

Для рабочего назначения добавьте в `[fleet]` `workflow_env_keys` с точным
списком имён из развёртывания Fleet. В него входят `FLEET_AGENT_ID`,
`FLEET_CLI_PROTOCOL`, `PROJECT_WORKFLOW_NAMESPACE_ID`, `PROJECT_WORKFLOW_URL`,
`PROJECT_WORKFLOW_API_TOKEN`, `TASKTRACKER_API_URL` и `TASKTRACKER_TOKEN`.
Значения передаются в окружении процесса. Для этого профиля требуются
установленные `/usr/local/bin/task-tracker` и `/usr/local/bin/project-workflow`.
При проверке готовности Fleet сверяет подпись выбранного окружения с ревизией
и токеном развёртывания.

Для назначения Developer с сессией Forge добавьте в `workflow_env_keys`
`CICD_API_URL`, `CICD_API_TOKEN` и `CICD_GIT_ORIGIN`. Укажите
`session.working_directory = "/workspace"`. В `[fleet.workspace_command]`
укажите `sha256` установленного файла `/etc/dsh/workspace-command.py`.
В `[fleet.workspace_command.git_environment]` передайте параметры Git из того
же поколения Fleet. Для этого профиля также нужны Python 3, Git, `flock`,
`timeout`, `/usr/local/bin/cicd-cli` и
`/opt/pdlc-workspace/bin/pdlc-dev-workspace-operator`. Профиль проверяет
политику при запуске и публикует её SHA-256 в готовности.

Для назначений Reviewer и Tester добавьте `CICD_API_URL` и `CICD_API_TOKEN`
в подписанный список переменных `workflow_env_keys`. Эти назначения
используют `/usr/local/bin/cicd-cli` для чтения PR задачи и результатов CI.

Для DevOps передайте также `WIKI_API_URL` и `WIKI_TOKEN` в
`workflow_env_keys`. Профиль читает опубликованный план поставки через
`/usr/local/bin/wiki` с идентификаторами задачи и namespace из Tracker.

Для Analyst и Architect используйте те же пары переменных Forge и Wiki
для чтения исходников и материалов проекта. Для списка связей пространств Wiki
укажите `WIKI_API_URL` с суффиксом `/api/v1`, который использует CLI Wiki.

Фоновый профиль использует `fleet.research_policy_sha256` с SHA-256 файла
`/etc/dsh/research-command.py`, который публикует Fleet. В `workflow_env_keys`
передайте имена из поколения исследовательского профиля. Нужны
`FLEET_AGENT_ID`, `FLEET_CLI_PROTOCOL`, `PROJECT_WORKFLOW_NAMESPACE_ID`,
`PROJECT_WORKFLOW_URL`, `PROJECT_WORKFLOW_API_TOKEN`, `CICD_API_URL`,
`CICD_API_TOKEN`, `PDLC_FLEET_CONTROL_URL` и `PDLC_FLEET_CONTROL_TOKEN`.
Допустим также `PDLC_CLI_TRUSTED_HTTP_ORIGINS`. Используйте рабочий каталог
`/workspace`, установленные Python 3 и CLI Workflow, Forge и Fleet,
а также `/pdlc-kit/skills/project-workflow/SKILL.md` из поставки Fleet.

Для маршрута AI Hub укажите установленный идентификатор в `provider.model`.
В `[fleet.hub_callback]` укажите `origin` из `hubCallbackOrigin` поколения
Fleet и `credential_file = "/etc/dsh/hub-callback.json"`. Профиль выбирает
`fleet-hub` и использует полномочия этого поколения. Модель и её выходной
бюджет задаёт профиль AI Hub. `DEEPSEEK_API_KEY` требуется для прямого
подключения DeepSeek.

## Импорт журналов сессий

Перед импортом остановите запись в исходный каталог. `--from` указывает на
корень каталога сессий TypeScript DSH или Rust Harness, `--to` — на отдельный
путь для готового хранилища. Команда берёт самое новое поколение каждой
сессии. После декодирования, миграции и чтения результата публикуется весь
каталог `session.v4.jsonl`. Повтор сверяет содержимое, а при отличии
сохраняет существующее назначение и сообщает о конфликте. Для импорта
параметры провайдера и ключ API не нужны.
В Linux каталог создаётся с доступом только для владельца процесса импорта.

Исходник остаётся доступен для проверки. Если профиль использует `DSH_HOME`,
подготовьте в нём каталог `rust-sessions` импортом из прежнего `sessions`.
Для другого назначения задайте `session.sessions_dir` в конфигурации или
`--sessions` в `dsh-sdk-server`. Местоположение рабочего каталога из журнала
сохраняется. Если исходный профиль хранил вложения отдельно, передайте его
каталог объектов, например `$DSH_HOME/attachments/v1`, через
`--attachments-from`. Команда проверит объекты по ссылкам журнала и
опубликует их в `.attachments/v1` внутри нового каталога.
При повторе команда сверяет обязательные вложения и журналы назначения.
Если последний кадр Zstandard оборван, сообщение импорта указывает его
смещение в исходном журнале и число сохранённых законченных строк JSONL.
Повреждение контрольной суммы полного кадра останавливает импорт.

## Локальные подагенты

В обычном headless модель может делегировать задачу через `subagent`.
Дочерний агент выполняется в том же рантайме, ведёт отдельный журнал
и наследует режим sandbox. Для дочерней сессии можно выбрать рабочий каталог
внутри проекта. Headless ждёт выполнения дочерней задачи и ответа родителя
с учётом её результата. `list_agents` показывает сохранённое дерево сессий.
`send_message` позволяет уточнить задачу активному агенту или продолжить его
сохранённую сессию по имени после запуска нового процесса.
`interrupt_agent` останавливает текущий ход дочернего агента. `wait_agent`
ждёт входящее сообщение или уведомление о завершении.
После обрыва `--session-id` восстанавливает результат дочерней задачи из
журнала. Прерванный ход получает запись о завершении, а инструмент без
сохранённого ответа помечается как операция с неизвестным результатом.

## Файловые вложения headless

`dsh-rs --profile headless --attach-file notes.txt "Прочитай второй абзац"`
добавляет файл вслед за текстом задания. Флаг можно повторять. Для
текстового файла модель может вызвать `read` с путём, который получил
из журнала. После возобновления сессии сохраняется доступ к её вложениям.

## Журнал в запросах DeepSeek

Профили headless и SDK передают через `dsh_session_log` непрерывный диапазон
событий живой сессии. Для `https://api.deepseek.com/anthropic` канал включён
по умолчанию. Явное включение для другого маршрута Messages задаётся через
`--config` вне рабочего каталога. Канал передаёт содержимое журнала, включая
сообщения, результаты инструментов и пути. В запросе это отдельное поле рядом
с модельным вводом. Настройки OTel относятся к другому каналу.

```toml
[provider.session_log]
enabled = false
maxBytes = 8388608
```

`enabled = false` выключает передачу. `maxBytes` ограничивает UTF-8 размер
всего поля. Событие, которое само превышает предел, задерживает диапазон до
изменения настройки. Rust записывает `session-log-deepseek/delivery-accepted`
после ответа HTTP 2xx и до чтения SSE. После возобновления передача начинается
за последним подтверждённым номером текущей сессии.

## Обратная связь и экспорт журнала

Оператор записывает отзыв об уже существующей обычной сессии из stdin.
Команда использует рабочую папку и каталог сессий выбранного профиля.
Проверка доступа сравнивает физические каталоги, а представление пути,
записанное SDK, сохраняется в журнале.

```sh
printf '%s\n' 'Проверил результат задачи' |
  dsh-rs feedback --config /etc/dsh/profile.toml --session-id session-…
```

Для экспорта задайте полный адрес OTLP-коллектора в доверенном файле настроек
вне рабочей папки. Пример для локального коллектора.

```toml
[telemetry]
mode = "FEEDBACK_ONLY"
maxRequestBytes = 4000000
shutdownTimeoutMillis = 3000

[telemetry.exporter]
url = "http://127.0.0.1:4318/v1/logs"
# authorizationEnv = "DSH_OTLP_AUTHORIZATION"
```

`authorizationEnv` указывает на переменную `DSH_*` со значением HTTP-заголовка
`Authorization`. `DSH_TELEMETRY_OTLP_URL` переопределяет адрес, а
`DSH_TELEMETRY_MODE` задаёт `FEEDBACK_ONLY` или `DISABLED`. Непустой
`DSH_TELEMETRY_DISABLED` выключает отправку. При отсутствии адреса и выбранного
режима отзыв сохраняется локально.

Сначала команда фиксирует `feedback/record` в журнале. Затем она отправляет
события этой сессии до зафиксированного отзыва включительно. Для экспорта в
OTel нужен явный отзыв. Содержимое событий
включает сообщения, вывод инструментов и рабочие пути. Анонимный UUID
сохраняется в выбранном каталоге сессий. Квитанция команды показывает номер
события и количество подтверждённых, отклонённых и неподтверждённых записей.
При сетевом сбое отзыв остаётся в локальном журнале.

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
  - headless отправляет схемы пяти файловых инструментов, записывает файл
    внутри рабочего каталога и отклоняет запись в хранилище сессий;
  - headless продолжает сессию из другого процесса с прежней историей и
    `read-only`. Неизвестный ID и сессия с отдельным пресетом не запускают модель;
  - sdk-профиль: `initialize` → `session/prompt` → `session/wait` →
    `shutdown` по stdio, уведомление `session.event` с `assistant/message`,
    exit 0;
  - ошибки: usage (exit 2) для неизвестного профиля и задачи у sdk; fail-loud
    (exit 1) для неизвестного ключа конфига, отсутствующего `DEEPSEEK_API_KEY`
    и пустой задачи.
- `import-sessions` запускается без API-ключа и без чтения конфига провайдера.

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
- Профили читают начальный режим из `session.permission_mode`, по умолчанию
  это `workspace-write`. Файловые операции ограничены рабочим каталогом.
  Флаги `--permission-mode`, `--approval-policy` и `--add-dir` в `dsh-rs`
  пока отсутствуют.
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

## Источники спецификации

- `apps/cli/src/{bin.ts,args.ts,profile-boot.ts}` — launcher, профили, коды
  завершения;
- `packages/bundle/headless/src/{index.ts,startup.ts,json-stream.ts}` —
  one-shot runner, грамматика задачи, `--json`-проекция;
- `packages/bundle/{headless,sdk-app}/cordis.patch.yml` — состав профилей.
