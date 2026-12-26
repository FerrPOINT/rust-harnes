# dsh-session

Персистентность сессий DeepSeek Harness на Rust: чтение и миграция физических
JSONL-логов (v0–v3 → v4), файловый JSONL-бэкенд и SQLite-бэкенд поверх общего
store-контракта, а также три fold-проекции по типизированному логу (inbox,
session stats, turn outline). Порт группы TS-пакетов `packages/session/*` по
[PLAN.md §4 T1.1](../../docs/plans/PLAN.md).

## Состав

| Модуль | Портированный TS-пакет | Назначение |
| --- | --- | --- |
| `migration` | `session-format`, `session-format-v0-to-v1`, `session-format-v1-to-v2`, `session-format-v2-to-v3`, `session-format-v3-to-v4` | Физические декодеры v0/v1 (включая packed assistant-chunk runs) и общий framing v2/v3/v4; adjacent-цепочка миграций на `serde_json::Value` с типизированным admission-gate `dsh-protocol` в конце; единая точка входа `load_jsonl_log`. |
| `store` | `session-persistence` (`index.ts`, `handle.ts`, `storage-contract.ts`) | Общий контракт: трейты `SessionStore`/`SessionHandle`, `SessionAccess`, `SessionSnapshot`, `CreateOptions`/`ParentSource`, общая create/append-валидация. |
| `jsonl` | `session-persistence-jsonl` | Штатное хранилище `root/<projectDir>/<encodeSegment(id)>/session[.vN].jsonl`. Открытие старого поколения на запись публикует `session.v4.jsonl` рядом с историческим файлом. |
| `import_jsonl_catalog` | Перенос в Rust | Офлайн-импорт обычных и сжатых JSONL вместе с объектами вложений. Журналы и обязательные объекты проверяются перед публикацией каталога. |

JSONL ждёт завершения записи пакета под блокировкой сессии, прежде чем
продвинуть курсор. Операции `flush` и `close` синхронизируют файл с диском.
| `sqlite` | `session-persistence-sqlite` | Упрощённая схема (`user_version` 1): `sessions` + `events` (append-only triggers), `application_id = 0x44535043` («DSPC»), WAL, одно соединение в пуле. |
| `projection` | `dsh-agent-loop` (`inbox.ts`, stateVersion 3), `session-stats` (stateVersion 1), `session-turn-outline` (stateVersion 2) | Три fold-проекции без registry-обёртки `ProjectionDefinition` (в crate нет change-feed): чистые `init`/`apply` над типизированным `SessionEvent`. |

Ошибки типизированы: `SessionError` (store/handle), `MigrationError`
(форматная цепочка), `projection::ProjectionError` (отказ fold).

`list_subagent_descendants` читает собственную часть журнала каждого родителя.
Локальная ветка открывается по сохранённой связи с родителем и времени
создания ребёнка. Список сохраняет порядок журнала и показывает диагностику
веток с недоступными или неподдерживаемыми данными.

JSONL и SQLite сохраняют записи неизвестных типов с `ignorable: true`:
исходные `data`, метаданные, номер и время. В поколении v4 тип сохраняется.
При миграции v3 → v4 незнакомый тип получает префикс `plugin:` по правилу DSH.
Такие записи относятся к журналу, а состояние сессии строится из известных
событий. Неизвестный обязательный тип прерывает чтение.

## Отступления от TS

Осознанные упрощения и различия порта относительно TS-пакетов:

- **SQLite без legacy-слоёв.** Портирована только текущая схема
  (`user_version = 1`) без таблиц segment/cold/derivations; записи хранятся как
  канонический типизированный JSON (как в TS `codec.ts`), а не в JSONL
  row-encoding. Файл с чужим `application_id` или `user_version > 1` открывается
  fail-closed (`FormatUnsupported`), файл с нашим id без схемы — `Corruption`.
- **Владение записью.** JSONL удерживает блокировку ОС по ID сессии в
  `root/.writers` с начала открытия до закрытия хэндла. Два процесса с одним
  каталогом сессий видят одну блокировку. `close` освобождает её даже при
  ошибке синхронизации, завершение процесса освобождает открытый дескриптор.
  SQLite использует локальные claims и транзакции SQLite.
- **Eager materialization.** `create` сразу пишет header (+ fork-историю),
  а не откладывает материализацию как TS.
- **Строгое recovery.** Восстанавливается только torn tail (обрыв хвоста без
  `\n`); хвост никогда не отдаётся читателю и лениво обрезается write-хэндлом
  перед первым append (с `tracing::warn`). Более глубокое восстановление TS
  не портировано.
- **Глубокая payload-валидация через типизированный gate.** Вместо
  per-field аудита TS-валидаторов v4-native admission делегирован typed gate
  `dsh-protocol` (`deny_unknown_fields`, типизированные enum'ы); аудиты уровня
  отношений (protected system head, lifecycle ordering) сохранены в цепочке.
- **UTF-16 slice по char boundary.** TS режет строки по UTF-16 code units
  (`String.prototype.slice`) и может разрезать surrogate pair; порт держит
  целые `char` при clip в `encodeSegment`-truncation и turn-outline previews.
  Whitespace-класс preview — точный JS `\s`-сет (включая U+FEFF).
- **`append(&[SessionRecord])` принимает только `Event`/`Extension`.**
  Header-row в батче отказывается `InvalidInput`; seq'и должны продолжать
  хранимый курсор без дыр (`AppendSeqMismatch`).
- **`children: &[]` без auto-collect catalog evidence.** Чтение лога не
  собирает evidence дочерних сессий из sibling-артефактов; вызывающий передаёт
  список явно.
- **Физическое представление.** Штатный Rust-рантайм работает с обычным JSONL.
  Сжатые журналы переводятся командой `dsh-rs import-sessions`. Импорт
  проверяет полные кадры Zstandard. Если последний кадр оборван после
  полного заголовка сессии, в новый журнал попадают его законченные строки
  JSONL. Импорт отклоняет повреждённый полный кадр, отсутствующий заголовок,
  неоднозначное поколение и неизвестный формат. Сегменты, cold storage и
  flat-file layout пока вне поддерживаемого формата импорта.
- **`isAbsolute(cwd)` не проверяется** на create (golden-фикстуры содержат
  плейсхолдеры вида `{{cwd}}`); TS-проверка абсолютности пути не портирована.
- **`dt` короче members → 0.** В `run_first_token_time` недостающий gap читается
  как 0 вместо NaN (короткий `dt` — уже нарушение типизированного контракта).
- **`flush` SQLite — no-op.** Каждый append коммитится собственной
  autocommit-транзакцией, поэтому барьер durability уже выполнен (зафиксировано
  в документации трейта).

## Зависимости формата и хранилища

`sha2` (не workspace-dep) нужен для бит-в-бит воспроизведения детерминированных
id генерируемых system/message миграции v2→v3: `v2-to-v3-system-<sha256hex>` от
канонической JSON-строки идентичности, как в TS `createHash('sha256')`.
JSONL также использует SHA-256 для имени файла блокировки и `fs4` для
неблокирующего захвата дескриптора.
Импорт использует `zstd` для декодирования кадров и проверяет, что исходный
каталог и содержимое выбранных журналов совпадают с прочитанным снимком.

## Тесты

- `tests/catalog_import.rs` — несколько кадров Zstandard, связанный журнал
  с унаследованными событиями, восстановление полного префикса оборванного
  кадра, повтор импорта и отказ при повреждении или конфликте назначения.
  Для сжатого журнала с файлом и изображением проверяется публикация обоих
  объектов и обнаружение отсутствующего объекта при повторе.
- `tests/roundtrip_v4.rs` — все 66 v4 golden-фикстур: load → create/append
  через `JsonlStore` → flush → reopen → typed equality + эквивалентность
  физических строк нормализованным golden rows (с учётом range-кодирования
  `sourceEventSeqs`).
- `tests/migrate_old.rs` — все 89 legacy-фикстур (v0: 8, v1: 1, v2: 37,
  v3: 43) через цепочку в типизированный v4. Один ожидаемый отказ:
  `web/schedule-catalog/session.v2.jsonl` — TS-совместимый
  `UnsupportedMigrationError` («surface before first step cannot acquire a
  system head»), потому что первое surface-событие предшествует первому
  `step/start`.
- `tests/projections.rs` — пины fold по golden-фикстурам (Python-эталоны
  порта) + синтетические срезы, которые корпус не покрывает (все 66 v4
  фикстур завершают inbox пустым).
- `tests/backends.rs` — поведение бэкендов: ownership, access modes,
  lifecycle, append-валидация, torn-tail recovery, публикация legacy-поколения,
  append-only triggers и guards SQLite.

Фикстурная нормализация (`contracts/NORMALIZATION.md`: отсутствующие
`seq`/`time`, плейсхолдер `{{tools}}` / список имён инструментов) обращается
только в тестах (`tests/common/mod.rs`); продакшн-код читает только реальные
полные строки и сам восстанавливает координаты.

## Gate

```bash
cargo fmt -p dsh-session -- --check
cargo clippy -p dsh-session --all-targets --locked -- -D warnings
cargo test -p dsh-session --locked
```
