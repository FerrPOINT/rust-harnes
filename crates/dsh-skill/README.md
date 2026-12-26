# dsh-skill

Rust-порт пакетов скиллов харнесса (`packages/skill/`): словарь типов и
ошибок, реестр-провайдеров с приоритетным слиянием, файловый discovery
SKILL.md, рендер каталога и модельный инструмент `skill`. Инструмент
регистрируется в `dsh_tools::ToolRegistry` через `SkillTools::register` и
выполняется стандартным `ToolPipeline`, поэтому durable-события
`tool/call` → `tool/result` пишутся по контрактам `dsh-protocol` без
skill-специфичного кода в контуре (model-visible ⟺ logged).

Ошибки типизированы (`SkillError`) и несут TS-словарь кодов (`SKILL_*`);
структурная идентичность ошибки на `tool/result` — `{name: "SkillError",
code}`, как в golden-фикстурах. Невалидные аргументы модели —
`ToolArgsError`/`INVALID_ARGS`, как в остальных tool-crate'ах.

## Модель и реестр

Порт `packages/skill/skill` (`index.ts`): `SkillSummary` (invocation-neutral
карточка), `SkillDefinition` (карточка + тело), `SkillCandidate` (карточка +
ранг + locator провайдера), политика вызова `SkillInvocationPolicy`
(`userInvocable`/`modelInvocable`, по умолчанию оба разрешены).

`SkillRegistry` сливает каталоги провайдеров и runtime-регистраций:

- имя провайдера уникально; имя `runtime` зарезервировано под runtime-скиллы
  (`SkillRegistryError`, fails loud при регистрации);
- runtime-скиллы (`SkillRegistry::register`) валидируются при регистрации
  (имя, непустое описание), ранг `RUNTIME_RANK` (250); одноимённые —
  first-wins с предупреждением, дубликат получает no-op handle;
- порядок слияния кандидатов — `(rank, порядок регистрации провайдера,
  локальный порядок провайдера)`; при одинаковом имени побеждает первый,
  остальные отбрасываются с предупреждением;
- сбой провайдера пропускает его с предупреждением и помечает снимок
  неполным (`SkillCatalogSnapshot::complete == false`); невалидный кандидат —
  громкая ошибка всего lookup;
- регистрации — RAII (`Registration`, порт `ctx.effect()` TS): drop снимает
  ровно свою регистрацию.

## Файловый провайдер

`FileSystemSkillProvider` (порт `packages/skill/skill-filesystem`) читает
корни в порядке приоритета:

| Корень | Источник | Ранг |
|---|---|---|
| `<project>/.dsh/skills` | `project-dsh` | 100 |
| `<project>/.agents/skills` | `project-agents` | 200 |
| runtime-регистрации | `runtime` | 250 |
| `custom_skill_dirs` (в порядке конфига) | `custom` | 300 |
| `<dsh_home>/skills` | `user-dsh` | 400 |
| `<agents_home>/skills` | `user-agents` | 500 |
| `bundled_skill_dir` | `bundled` | 600 |

Корень проекта определяется по ближайшему `.git` между текущей папкой
и исходной папкой сессии. Если `.git` отсутствует, используется текущая
папка. Проектные файлы читаются через открытый дескриптор рабочей папки.
Ссылки, ведущие за её пределы, недоступны проектным навыкам. В пользовательских,
дополнительных и комплектных корнях действуют права процесса.

В SSH-профиле тот же провайдер на helper читает проектные `.dsh/skills` и
`.agents/skills` внутри исходной удалённой рабочей папки. Каталог зависит
от текущего каталога сессии, а путь к ресурсам относится к удалённому хосту.
Для передачи действует ограничение в 8 МиБ на файл. CLI и SDK используют
общие правила видимости, загрузки по имени и вызова через `/name`.

Навык хранится в каталоге с `SKILL.md` или в плоском файле `<name>.md`.
Ресурсная папка содержит файл навыка. Битые ссылки, ошибочный frontmatter и
каталог `.system` в пользовательском корне DSH пропускаются. Ошибка чтения
доступного файла возвращает `SKILL_READ_FAILED`.

Frontmatter парсится минимальным YAML-парсером `yaml_min` (serde_yaml нет в
вендоренном lockfile): блочные mapping/sequence, literal/folded блоки с
chomping, quoted и типизированные plain-скаляры по YAML 1.2 core schema,
однострочные flow-коллекции, комментарии. Якоря/теги/директивы, табы и
многострочные quoted/flow — громкая ошибка: как в TS, файл с непарсящимся
frontmatter пропускается целиком, а не читается наполовину.

Тело скилла рендерится портом `renderSkillContent` — канонический блок
`<skill_content name="…">` с `<skill_resources>` (подсказка resource base:
каталог, URL, opaque-описание провайдера или отсутствие базы) и
`<skill_instructions>` с телом verbatim; имя и тексты подсказок
экранируются. Та же форма используется результатом инструмента и
`/name`-инъекцией.

## Инструмент `skill`

Порт `packages/skill/tool-skill`: модельный загрузчик скилла по имени.
Аргумент — `name` (строка из словаря имён). Имя вне словаря —
`ToolArgsError`/`INVALID_ARGS`; неизвестное или исключённое —
`SKILL_NOT_FOUND`; `modelInvocable: false` — `SKILL_NOT_MODEL_INVOCABLE`;
успех — канонический вывод `render_skill_content` (через `output.render`). `SkillToolsConfig::excluded_skills` исключает имена
из каталога инструмента (читаются как «не найден»). Отмена — `tokio::select!`
на `ctx.cancel_token()`. `presentCall` UI-проекция не портирована (как в
dsh-web).

Чистые функции каталога (`catalog.rs`, порт `catalog.ts`):
`catalog_source_entries` (проекция `skill-catalog` source с digest sha256 и
обрезкой описаний до `DEFAULT_CATALOG_DESCRIPTION_MAX_LENGTH`),
`render_catalog_message`/`render_catalog_update` (текст каталога для
system-prompt), `invocation_source_json`/`invoked_skill_names` (источник
`/name`-вызова), `incomplete_catalog_notice`. Слушатели `agent/pre-step`,
которые в TS подставляют эти сообщения в контур, не портированы — это гейт
интеграции с dsh-loop.

## Тесты

Unit-тесты в модулях: словарь имён и политика вызова, рендер тела и
каталога, таблица boolean-написаний frontmatter, CRLF и block-scalar,
discovery по корням (порядок, symlinks, `.system`, skip невалидных с
сохранением соседей, `SKILL_READ_FAILED`), слияние реестра (ранги,
first-wins, RAII, неполные наблюдения), инструмент (happy path, идентичность
ошибок TS, excluded, валидация конфига).

## Golden-покрытие

`tests/golden_skill_load.rs` реплеит TS-снапшот `session/skill-load`
(checkout `deepseek-harness`, переменная `DSH_SNAPSHOTS_ROOT`; без него —
SKIP по конвенции dsh-snapshot-parity): workspace-фикстура копируется во
временный каталог, сверяются durable-сообщение `user/message` с
`source.kind == "skill-catalog"` (entries и текст) и результат инструмента
для `call_skill_load` (с подстановкой `{{cwd}}`).

## Портировано / не портировано

Портировано: словарь типов и кодов `SKILL_*`; реестр с рангами, first-wins,
RAII-регистрациями и неполными наблюдениями; файловый discovery всех семи
источников; минимальный YAML-парсер frontmatter; `renderSkillContent`;
инструмент `skill`; чистые функции каталога (`catalog_source_entries`,
`render_catalog_message`, `invocation_source_json` и т.д.).

Осознанно не портировано (открытые гейты):

- **Cordis-механика и scope layers** — в Rust-ядре нет плагинного DI;
  реестр — один плоский.
- **Кэш каталога с revision-retry и событие `skills/change`** — каждый
  lookup собирает каталог заново; это свежее TS и дешевле на реальных
  размерах. Неполнота наблюдений при этом сохраняется и сообщается.
- **Watchers** (chokidar/watchFile, host-mutation invalidation) — без кэша
  не нужны.
- **`presentCall` UI-проекция** — как в остальных tool-crate'ах.
- **AbortSignal** — в Rust отмена это drop future; в инструменте —
  `tokio::select!` на cancel token.

CLI и SDK на каждом шаге публикуют каталог доступных модели навыков и
добавляют инструкции для явных пользовательских вызовов `/name`. Каталог
записывается в журнал при первом появлении, изменении или исчезновении из
видимой истории. При продолжении сессии тот же каталог берётся из журнала.

## Gate

```bash
cargo fmt -p dsh-skill -- --check
cargo clippy -p dsh-skill --all-targets --locked -- -D warnings
cargo test -p dsh-skill --locked
```
