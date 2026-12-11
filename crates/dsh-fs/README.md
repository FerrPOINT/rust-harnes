# dsh-fs

Rust-порт модельных файловых инструментов TypeScript-харнессы:
`read`/`write`/`edit` из `@deepseek-ai/dsh-tool-fs`
(`packages/fs/tool-fs`) и `glob`/`grep` из `@deepseek-ai/dsh-tool-fs-search`
(`packages/fs/tool-fs-search`). Инструменты регистрируются напрямую в
`dsh_tools::ToolRegistry` через `FsTools::register` и выполняются через
guarded `ToolPipeline`; approval-seam принадлежит pipeline и от этого crate
ничего не требует.

## Граница workspace

Все пять инструментов разрешают пути модели относительно одного корня
`WorkspacePolicy`: корень канонизируется при создании `FsTools`
(несуществующий или не-каталог — громкая ошибка конфигурации), относительный
путь присоединяется к корню и лексически нормализуется, абсолютный выигрывает
над корнем (как `path.resolve` в TS). Нормализованный результат вне корня
завершается `FS_OUTSIDE_ROOT` — запасной базы нет. Симлинки при этом не
канонизируются: проверка лексическая, поэтому симлинк, указывающий за корень,
формально проходит проверку (та же граница, что у TS `processPath`).

Показ путей различается по инструментам, как в TS: `read`/`write`/`edit`
отображают абсолютный путь (`<root>/file`), а `glob`/`grep` — относительный к
корню workspace (`toWorkdirRelative`).

## Конфигурация

`FsToolsConfig` — развёрнутые крышки плагина (дефолты равны TS-константам):

- `read_limit` (2000), `read_max_line_length` (2000), `read_max_bytes`
  (50 KiB) — окно чтения;
- `glob_max_results` (100), `sample_over_cap_glob_results` (false) — inline-
  страница glob и режим round-robin выборки по top-level записям;
- `grep_max_matches` (250), `grep_max_line_bytes` (2000) — страница grep и
  превью строки;
- `search_meta_max_bytes` (64 KiB) — крышка сериализованного search `meta`;
- `spill_root` — корень хранилища полных результатов; `None` отключает
  сохранение, и футер over-cap сообщает, что полный результат не сохранён
  (поведение TS без смонтированного `spillStore`).

## Спилл полных результатов

Over-cap результаты `glob`/`grep` сохраняют полный отсортированный список в
`tools/post-execute` хуке (два `Registration` на вход `register`): модель
получает усечённую страницу с локатором `Full ... stored at: <path>` и
подсказкой восстановления. Ошибка сохранения не превращает успешный поиск в
ошибку — футер сообщает о несохранённом остатке.

## Тесты

Cargo запускается только в закреплённом контейнере `rust:1.88.0-bookworm`:

```bash
MSYS_NO_PATHCONV=1 docker run --rm -v "$(pwd):/src" -w /src \
  -v rust-harnes-cargo:/usr/local/cargo -v rust-harnes-target:/src/target \
  rust:1.88.0-bookworm bash -c "cargo test -p dsh-fs --locked"
```

Golden-тесты двух уровней:

- `tests/golden_fixtures.rs` — зафиксированные в этом репозитории сессии
  (`fixtures/session/parallel-tool-calls`, `fixtures/web/changed-files-turn`,
  `fixtures/acp/fs-escalation-approved`);
- `tests/golden_snapshots.rs` — записанные сессии TS-харнессы
  (`deepseek-harness/snapshots/session/fs-*`). Расположение checkout —
  переменная `DSH_SNAPSHOTS_ROOT` либо соседний `deepseek-harness` рядом с
  rust-harnes; без checkout тесты печатают SKIP и проходят (конвенция
  dsh-snapshot-parity). В контейнере checkout подключается отдельным
  mount: `-v <deepseek-harness>:/deepseek-harness -e
  DSH_SNAPSHOTS_ROOT=/deepseek-harness/snapshots`.

Сравнение — по durable-проекции `tool/result`: текст сообщения, структурная
идентичность ошибки (`FsError`/`SearchError`/`ToolArgsError` + код) и `meta`;
`{{cwd}}` в golden подставляется корнем тестового workspace, локатор спилла
токенизируется.

## Сознательные упрощения порта

- **Без Cordis-плагинной механики**: регистрация через публичный API
  `dsh-tools` registry; spill — через `on_post_execute` хуки pipeline.
- **ripgrep-subprocess заменён in-process обходом**: те же правила
  (скрытые и игнорируемые файлы включены, VCS-хранилища `.git`/`.svn`/`.hg`/
  `.bzr`/`.jj`/`.sl` отсекаются, симлинки не разыменовываются), совпадение
  glob — семантикой gitignore-glob (`globset`, тот же движок ripgrep), regex —
  crate `regex` (диалект ripgrep). Недетерминированный порядок rg заменён
  стабильным: glob — по mtime (новые первыми, тай-брейк по пути), grep — по
  возрастанию имён при обходе.
- **Чтение целиком в память**: TS-стриминг существует только для ограничения
  памяти на бэкендах с неизвестным размером; окно и крышки байт сохранены.
- **Запись без staging**: TS публикует через приватный temp-каталог и rename
  (атомарность, Win32 ACL); порт пишет напрямую, создавая родительские
  каталоги, с теми же модельными исходами.
- **Файлы с невалидным UTF-8 в grep пропускаются** (TS оставляет строку-
  заглушку; маршрут заглушки не портирован).

## Не портировано (открытые гейты)

- Observation-policy чтения перед записью (`FS_NOT_OBSERVED`/`FS_STALE_VERSION`,
  waterfall `fs/write-intent`) — фикстура `fs-policy-reject`.
- Sandbox escalation (`sandbox_permissions`/`justification` как рекламируемые
  поля схемы и проверка режима) — фикстуры `fs-weaker-mode`,
  `fs-same-mode-empty-justification`. Открытый корень схемы параметров эти
  поля терпит и игнорирует.
- Инструмент `apply_patch` — фикстуры `apply-patch-*`.
- Удалённые execution-environments (`env.ripgrep` через `ctx.environments`).
- Чтение изображений (`read` image-ветка), guidance-секции системного промпта,
  UI presentation-проекции (`presentCall`/`presentResult`) сверх replayable
  `meta`.
- Бэкенд спилла `dsh-spill-local` как отдельный сервис; здесь — локальная
  запись файлов в `spill_root`.
