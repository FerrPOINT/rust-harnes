# dsh-mcp

Rust-порт MCP-клиента харнессы (`packages/mcp/mcp-client`): подключение к
внешним MCP-серверам, обнаружение их инструментов и регистрация в
`dsh_tools::ToolRegistry` как обычных инструментов. Модель вызывает их через
стандартный `ToolPipeline`, поэтому durable-события `tool/result` пишутся по
контрактам `dsh-protocol` без какого-либо MCP-специфичного кода в контуре
(model-visible ⟺ logged).

Точки входа:

- `ServerConfig` — валидируемая конфигурация одного сервера;
- `McpClient` — одно поколение соединения (handshake, `tools/list`,
  `tools/call`, `ping`, `close`);
- `McpTool` — адаптация одного перечисленного инструмента в `dsh_tools::Tool`;
- `McpManager` — жизненный цикл набора серверов (connect / health /
  disconnect) поверх registry.

Ошибки типизированы (`McpError`) и несут TS-словарь кодов (`MCP_TIMEOUT`,
`MCP_SERVER_UNAVAILABLE`, `MCP_TOOL_ERROR` и т.д.); для tool-path ошибок
`McpError::to_tool_failure` выдаёт каноничный `ToolFailure` с
`{name: "McpToolError", code}` — именно эту структурную идентичность видит
`tool/result`.

## Транспорты

Портированы оба транспорта TS mcp-client (`transport.ts`):

- **`stdio`** — дочерний процесс (`command`/`args`/`env`/`cwd`),
  newline-delimited JSON-RPC 2.0 поверх stdin/stdout. Окружение ребёнка —
  очищенное (`env_clear`) плюс явный `env` конфига; это строже, чем TS
  (`scrubbedParentEnv` + `env`), т.к. родительское окружение не наследуется
  вовсе. stderr сервера уходит в `tracing::debug`. `close` закрывает stdin,
  ждёт выход в пределах `closeTimeoutMs`, затем `SIGKILL`.
- **`streamable-http`** — один POST с JSON-RPC сообщением на endpoint; ответ —
  `application/json` либо `text/event-stream` (SSE: читаем события до
  ответа с нашим `id`). Заголовки `Mcp-Session-Id` (выдаётся на `initialize`,
  переотправляется дальше) и `MCP-Protocol-Version` (после handshake)
  поддерживаются. `close` — best-effort `DELETE` сессии (405 не ошибка).
  Автономный GET event-stream (server→client запросы) не открывается.

Handshake: `initialize` (`protocolVersion` пинован `2025-06-18`, ответ сервера
принимается verbatim), затем `notifications/initialized`. Запросы сервера к
клиенту (sampling/roots/…) не поддерживаются — на stdio отвечаем `-32601`.

## Конфигурация

`ServerConfig` — enum с тегом `transport` (`"stdio"` / `"streamable-http"`),
camelCase-поля как в TS-схеме, serde-дефолты равны TS-константам
(`toolCallTimeoutMs` 60000, `closeTimeoutMs` 5000, `maxInstructionBytes`
32768). `ServerConfig::validate` — единственная точка разрешения:
несоответствие `serverName` шаблону `[A-Za-z0-9_-]{1,32}`, пустая `command`,
невалидный или не-http(s) `url`, нулевые таймауты — громкая типизированная
ошибка до любого подключения. `McpManager::connect_all` валидирует весь
список (включая дубликаты имён) до первого подключения.

Обращение к отсутствующему серверу (`health`, `status`, `call_tool`,
`disconnect`) — типизированный `McpError::UnknownServer`, не молчаливый
пропуск.

## Адаптация инструментов

Каждый инструмент сервера регистрируется под публичным именем
`mcp__<serverName>__<rawName>` (`public_tool_name` — детерминированная функция
идентичности; при потерях нормализации к контракту DeepSeek — 64 символа,
`[A-Za-z0-9_-]` — добавляется 12 hex-символов SHA-256 от
`serverName\0rawName`). Сырым именем сервер отвечает только на проводе
(`tools/call`); публичное имя не парсится.

Синхронизация двухфазная, как `syncTools` в TS: сначала полный список
строится без касания registry (дубликат сырого имени, не-объектный
`inputSchema`, коллизия публичных имён — ошибка без побочек), затем
регистрация; конфликт с чужой регистрацией в namespace откатывает всё
поколение до нуля инструментов (`MCP_TOOL_REGISTRATION_FAILED`).

Семантика вызова: не-объектные аргументы модели заменяются на `{}` (сервер
сам отвечает предметной ошибкой параметров); `isError`-результат —
`MCP_TOOL_ERROR` с извлечённым текстом; успех — каноничное значение
`{"content": [...], "structuredContent"?}`. Модельная проекция (`render`) —
коалесценция текстовых блоков через `\n`; image/audio/resource/
resource_link — текстовые плейсхолдеры как в TS `extractText`. Отмена —
кооперативная через `CancelToken` пайплайна.

## Менеджер

`McpManager::new(registry, scope)` публикует инструменты в указанный scope
(`None` — глобальный слой). `connect` возвращает зарегистрированные публичные
имена; `startup_timeout_ms` ограничивает handshake + первичную синхронизацию.
Ошибка запуска не оставляет следов: клиент закрывается, частичные регистрации
откатываются. `disconnect` снимает ровно свой namespace и закрывает
транспорт; `health` — `ping` с call-таймаутом; `status` — снимок
`server_info`/версии протокола/имён инструментов.

## Тесты

Cargo запускается только в закреплённом контейнере `rust:1.88.0-bookworm`:

```bash
MSYS_NO_PATHCONV=1 docker run --rm -v "$(pwd):/src" -w /src \
  -v rust-harnes-cargo:/usr/local/cargo -v rust-harnes-target-owner:/src/target \
  rust:1.88.0-bookworm bash -c "cargo test -p dsh-mcp --locked"
```

- `tests/common/mod.rs` — in-process fixture-серверы: Streamable HTTP
  (порт `http-fixture.ts` на tokio, loopback 127.0.0.1; режимы JSON/SSE,
  сессии, isError, задержки) и stdio-сервер, перезапускающий тестовый бинарь
  с `DSH_MCP_STDIO_FIXTURE=1`.
- `tests/http_client.rs`, `tests/stdio_client.rs` — happy path
  initialize/list/call/ping/close на обоих транспортах, isError, JSON-RPC
  ошибки, недоступный сервер (`MCP_SERVER_UNAVAILABLE`), таймауты вызова и
  handshake (`MCP_TIMEOUT`), протухшая сессия (HTTP 404), вызов после close
  (`MCP_CONNECTION_CLOSED`).
- `tests/manager.rs` — регистрация namespace, сквозной вызов через
  `ToolPipeline`, идентичность ошибки в `tool/result`, откат при конфликте
  namespace, типизированный unknown-server, дубликаты, `connect_all`.
- `tests/config.rs` — валидация конфигурации.
- `tests/golden.rs` — golden-покрытие `snapshots/sdk/mcp-manager`:
  схемы `mcp__configured__ping`/`mcp__linear__ping` из
  `tool-schemas.expected.json` сверяются с проекцией
  `project_tool_schema` после реального connect к fixture. Корпус —
  `DSH_SNAPSHOTS_ROOT` либо соседний checkout `deepseek-harness`; без него —
  SKIP с причиной. Полный replay сессии — уровень dsh-loop/SDK-профиля и сюда
  не входит.

## Открытые гейты (сознательные упрощения порта)

- **Reconnect-супервизор** (`connection.ts`: bounded exponential backoff,
  замена поколения при протухшей HTTP-сессии) не портирован: обрыв
  обнаруживается следующим запросом как типизированная ошибка, повторный
  `connect` — явный. В TS reconnect есть именно на уровне mcp-client, поэтому
  это отставание от спецификации, зафиксированное явно.
- **OAuth, credential-шаблоны (`${credential:…}`), probe без монтирования**
  (`oauth*.ts`, `credentials.ts`, `probe.ts`) не портированы.
- **On-demand загрузка инструментов** (`tool-loading.ts`), **resources**
  (`resources/list`/`read`) и **GET event-stream** не портированы.
- **Валидация `structuredContent` по `outputSchema`** (в TS — AJV): crate
  `jsonschema` отсутствует в `Cargo.lock`, а внешняя сеть недоступна; схема
  сохраняется в `ListedTool::output_schema` verbatim для будущей проверки.
- **Image-адмиссия в durable attachments** не перенесена: image-блоки
  проецируются текстовым плейсхолдером (TS-поведение без attachment store).
- Версия протокола пинована (`2025-06-18`) вместо `versionNegotiation: 'auto'`;
  ответ сервера принимается и отражается в `MCP-Protocol-Version`.
