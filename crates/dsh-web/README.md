# dsh-web

Rust-порт web-инструментов харнессы (`packages/web/`): модельные инструменты
`web_search` и `web_fetch`, шов провайдеров (`ctx.web`) и сами провайдеры.
Инструменты регистрируются в `dsh_tools::ToolRegistry` через
`WebTools::register` (порядок TS: сначала `web_search`, затем `web_fetch`) и
выполняются через стандартный `ToolPipeline`, поэтому durable-события
`tool/call` → `tool/result` пишутся по контрактам `dsh-protocol` без
web-специфичного кода в контуре (model-visible ⟺ logged).

Ошибки типизированы (`WebError`) и несут TS-словарь кодов (`WEB_*`);
структурная идентичность ошибки на `tool/result` — `{name: "WebError", code}`,
как в golden-фикстурах. Невалидные аргументы модели — `ToolArgsError`/
`INVALID_ARGS`, как в остальных tool-crate'ах.

## Инструменты

### `web_search`

Поиск в сети (`tool-web/src/search.ts`). Аргумент — `queries` (1..10 непустых
строк; дубликаты схлопываются после проверки лимита). Один запрос сохраняет
точный результат провайдера; несколько выполняются конкурентно и сливаются
round-robin по рангу с дедупликацией по URL и капом `searchMaxResults`
(по умолчанию 10; признак `truncated` при обрезке). Текст результата — порт
`formatSearchOutput`: предупреждение о недоверенном контенте, список источников
`- [title](url) — summary (date)`, пометка об обрезке и инструкция цитировать
URL. Summary источника нормализуется (схлопывание пробелов) и обрезается до
`searchSummaryMaxChars` (по умолчанию 800, с маркером `…`).
`presentation_meta` — структурированные источники без summary, флаг
`truncated` и `answer` при наличии (`searchMetaFromValue`).

### `web_fetch`

Загрузка страницы по URL (`tool-web/src/fetch.ts`). Аргумент — непустой `url`.
Нек-2xx ответ — результат, а не ошибка (статус в `statusCode`). Текст — порт
`computeFetchOutput`: заголовок `Fetched <url> (HTTP <status>)`,
предупреждение, конвертированное тело и футер `(Content truncated. …)`; общий
кап `fetchMaxOutputChars` (по умолчанию 200 000) применяется и к источнику
конвертации, и к полному выводу. `presentation_meta` — `{url, statusCode,
truncated}` с «эффективным» `truncated` из того же рендера (`fetchMetaFromValue`).

HTML → text: минимальный конвертер (`html.rs`), а НЕ порт turndown. Сохранены:
страж глубины вложенности (`exceedsConversionDepth`, 512 — верный порт),
удаление `script`/`style`/`noscript`/`template`/`iframe`/`object`/`embed` и
скрытых элементов (`hidden`, `aria-hidden="true"`, inline
`display:none`/`visibility:hidden|collapse`), блочная структура, заголовки
`#`-стиля, элементы списка `- `, fenced-блоки `pre`, markdown-ссылки,
декодирование основных entity. Не воспроизводится GFM turndown (таблицы в
GFM-форме, emphasis-маркеры, reference-links) — таблицы рендерятся ячейками
через ` | `, inline-выделение отбрасывается. Неконвертируемый (слишком
глубокий) HTML заменяется фиксированным маркером `[HTML content omitted:
unable to convert safely.]`, как в TS.

## Провайдеры

Шов `WebProviders` — порт `WebRuntime` (`packages/web/web`): реестр с
отклонением дубликатов (`WEB_DUPLICATE_PROVIDER`) и выбор провайдера на момент
вызова: сконфигурированный id (поле конфига, иначе `$DSH_WEB_SEARCH_PROVIDER` /
`$DSH_WEB_FETCH_PROVIDER`) → `WEB_PROVIDER_CONFIGURED_MISSING` /
`WEB_PROVIDER_CONFIGURED_UNAVAILABLE`; без id — ровно один usable-провайдер;
иначе `WEB_PROVIDER_AMBIGUOUS` / `WEB_PROVIDER_UNAVAILABLE`. Шов принуждает
`maxResults` на пути обратно (`capSources`). Не портировано: route-based
предпочтение DeepSeek-провайдеров (в Rust-ядре нет LLM-маршрутов), Remote-
листинг провайдеров, локализованные описания.

Портированные провайдеры (`packages/web/web-deepseek-api`,
`packages/web/web-fetch-http`):

| Провайдер | id | Ключ |
|---|---|---|
| DeepSeek Search API | `deepseek-search-api` | `DEEPSEEK_API_KEY` (или literal в конфиге) |
| DeepSeek Fetch API | `deepseek-fetch-api` | `DEEPSEEK_API_KEY` (или literal) |
| Локальный HTTP(S) | `http` | не нужен |

- **DeepSeek Search API** — POST `{base}/search` с `{query, count:
  min(count, maxResults), need_content: false}`; ответ маппится портом
  `mapSearchResponse`. Rate-limit 5 QPS (окно в одну секунду) — порт
  `waitForRequestSlot`.
- **DeepSeek Fetch API** — POST `{base}/fetch` с `{url}`; ответ `{content}` →
  текстовое тело со `statusCode: 200` (API не сообщает статус цели).
- **Локальный HTTP(S)** — валидация URL (только http/https, без credentials,
  ≤ 2048 символов), только same-origin редиректы (≤ 5 хопов), кап тела
  (5 МиБ по объявленной длине — `WEB_FETCH_TOO_LARGE`; переполнение стрима
  обрезается с `truncated`), кап декодированного текста (100 000 символов),
  таймаут 30 с (`WEB_FETCH_TIMEOUT`), классификация content-type и charset
  (UTF-8; lossy по умолчанию и fatal для «битой» декларации с utf-8-меткой,
  как в TS). Транспортные сбои классифицируются в таксономию
  `WEB_FETCH_*` (DNS, refused, timeout, certificate, interrupted, unreachable,
  network error).

**Политика редиректов креденциальных провайдеров** (каноническое правило
`packages/web/AGENTS.md`): запрос с credential не следует ни одному редиректу
— ответ 3xx завершает вызов ошибкой до обращения к цели (регрессионный тест
доказывает, что цель не контактировалась). Локальный провайдер следует только
same-origin редиректам с повторной полной валидацией цели.

## Конфигурация и ключи

`WebToolsConfig` — все поля с TS-дефолтами; `validate()` громко отклоняет
неположительные лимиты до регистрации (`assertPositiveInteger` TS).
`WebTools::new()` — DeepSeek Search API для поиска и локальный `http` для
fetch; `WebTools::with_providers` — собственный шов (например, добавить
`deepseek-fetch-api`; без явного `fetch_provider` два usable-провайдера дают
`WEB_PROVIDER_AMBIGUOUS`).

Credential DeepSeek-провайдеров читается на каждый вызов: literal
`DeepSeekApiConfig::api_key` имеет приоритет, иначе переменная окружения из
`api_key_env` (по умолчанию `DEEPSEEK_API_KEY`). Литерал — расширение для
тестов и embedding; предпочтителен env-reference, чтобы секрет не попадал в
конфигурационные файлы (guidance TS). Endpoint по умолчанию
`https://api.deepseek.com/v1/tools` (`/search` и `/fetch` добавляются);
`base_url` обязан быть HTTP(S) URL без credentials — иначе громкая ошибка
конфигурации при построении.

**Поведение без ключей**: инструменты остаются зарегистрированными; вызов
завершается типизированной ошибкой `WEB_PROVIDER_CREDENTIAL_MISSING` с
текстом `missingMessage` правила `api-key` (имя reference и recovery), без
сетевого запроса — fails loud, не молчаливый skip.

## События

Инструменты — обычные `dsh_tools::Tool`; pipeline сам пишет `tool/call` и
`tool/result`. Успех: контент — один text-блок формата TS, meta — replayable
проекция. Ошибка: контент `Error: <message>`, `error` —
`{name: "WebError", code: "WEB_*"}`. Отмена (cancel token) маппится в
`WebError`/`WEB_ABORTED` на уровне вызова провайдера, как в TS.

## Тесты

Все тесты работают только против loopback fixture-сервера
(`tests/common/mod.rs`, в стиле dsh-mcp): статические ответы, редиректы,
задержки, обрыв соединения; запросы записываются для проверки заголовков и
политики «цель редиректа не контактировалась». Покрытие:

- search: happy path (каноничное значение, текст, meta, форма запроса и
  Bearer-заголовок), multi-query merge (round-robin, дедуп, кап и
  `truncated`), схлопывание дублей, отсутствие ключа, отклонение редиректа,
  HTTP 401/500 с endpoint-guidance, невалидный ответ, таймаут, валидация
  аргументов, кап summary;
- fetch: HTML-страница (рендер, meta), text verbatim, 404 как результат,
  неподдерживаемый/отсутствующий content-type, политика URL (схема,
  credentials, длина), same-origin и cross-origin редиректы, кап хопов,
  отсутствующий Location, редирект на ftp, `WEB_FETCH_TOO_LARGE`, кап
  символов с футером, таймаут, обрыв соединения, connection refused, правила
  charset (lossy/fatal/unsupported), DeepSeek Fetch API (happy path, нет
  ключа), выбор провайдера (ambiguous, configured-missing, порядок
  регистрации);
- выбор через `$DSH_WEB_FETCH_PROVIDER`: дочерний процесс того же test-бинаря
  с переменной окружения (паттерн dsh-mcp stdio-fixture; `std::env::set_var`
  не используется — в edition 2024 это `unsafe`);
- golden: см. ниже.

Тесты selection предполагают, что `DSH_WEB_SEARCH_PROVIDER` /
`DSH_WEB_FETCH_PROVIDER` в окружении прогона не установлены (как тесты
`DSH_SNAPSHOTS_ROOT` в соседних crate'ах).

## Golden-покрытие

Web-релевантные записи есть в закоммиченных `fixtures/` (checkout
`DSH_SNAPSHOTS_ROOT` не нужен; SKIP не требуется):

- `session/web-search-endpoint-guidance` — полное сравнение envelope (message,
  `{name: "WebError", code: "WEB_PROVIDER_ERROR"}`, meta) байт в байт; порт
  fixture-сервера подставляется в текст endpoint-guidance.
- `session/web-fetch-transport-failure` — точное сравнение структурной
  идентичности ошибки (`WEB_FETCH_CONNECTION_INTERRUPTED`); текст сообщения
  сравнивается до конца summary класса сбоя, потому что суффикс-деталь
  runtime-специфичен (undici `UND_ERR_SOCKET` vs цепочка ошибок
  reqwest/hyper). Байтовое сравнение детали невозможно принципиально и
  осознанно не делается.

## Портировано / не портировано

Портировано: шов выбора провайдеров; оба инструмента с форматированием,
лимитами и replayable meta; провайдеры `deepseek-search-api`,
`deepseek-fetch-api`, `http`; страж глубины и минимальный HTML→text;
политика редиректов; QPS-лимитер; словарь кодов `WEB_*`.

Осознанно не портировано (открытые гейты):

- **Провайдер `web-search-deepseek`** (`deepseek-official`, Messages API с
  native `web_search_20250305`) — требует Anthropic-совместимого wire-формата и
  LLM-маршрутов; кандидат для отдельной задачи.
- **Account-credential (sign-in)** — в Rust-ядре нет сервиса аутентификации
  DeepSeek; отправляется только API-ключ. Соответственно billing-правила
  `auto`/`account` и `WEB_PROVIDER_MISCONFIGURED`-источники маршрутов не
  возникают (код сохранён в словаре).
- **`ori_question`** — у провайдера нет доступа к сессии; событие
  `web/deepseek-search-llm-request` (recordRequest) также не портировано.
- **Route-based preference** провайдеров (`deepseek-official` на
  deepseek-маршрутах) — нет LLM-маршрутов.
- **Tool-call timeout policy** — пайплайн не принуждает таймаут определения;
  вместо него у провайдеров собственный `request_timeout` (30 с), у fetch —
  `WEB_FETCH_TIMEOUT`, у search — `WEB_PROVIDER_ERROR` «timed out».
- **Turndown GFM** — см. раздел про `web_fetch`; таблицы/emphasis минимальны.
- **Классификация транспорта по errno** — undici даёт системные коды
  (`ECONNRESET`, …), reqwest — цепочку ошибок; коды и summary сохранены,
  маркер `(SYSCODE)` и текст детали runtime-специфичны.
- **Cordis-механика, system-prompt секции, UI-проекции** сверх replayable
  `meta` — как в остальных tool-crate'ах.

## Gate

```bash
cargo fmt -p dsh-web -- --check
cargo clippy -p dsh-web --all-targets --locked -- -D warnings
cargo test -p dsh-web --locked
```
