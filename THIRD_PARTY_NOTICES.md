# Third-Party Notices

Лицензия FerrPOINT Proprietary Source-Available Evaluation License v1.0
не покрывает компоненты третьих сторон; они сохраняют собственные лицензии.

## Спецификация-источник

- **DeepSeek Harness** — Hangzhou DeepSeek Artificial Intelligence Co., Ltd.,
  лицензия MIT. Исходный TypeScript-проект
  ([github.com/deepseek-ai/deepseek-harness](https://github.com/deepseek-ai/deepseek-harness))
  используется как read-only спецификация протокола, формата сессий и
  поведения агентного цикла. Исходный код TS в этот репозиторий не
  копируется; `contracts/` и `fixtures/` содержат извлечённые схемы и
  записанные сессионные данные.

## Зависимости Rust

Зависимости фиксируются в `Cargo.lock`; их лицензии проверяются при добавлении
(MIT/Apache-2.0/BSD/ISC — допустимы; GPL/AGPL в linked-код — запрещены,
см. [Dependency Policy](https://github.com/FerrPOINT/services-base/blob/main/docs/DEPENDENCY_POLICY.md)).

- [adotenv](https://docs.rs/crate/adotenv/1.8.2) и
  [saphyr](https://docs.rs/crate/saphyr/0.4.1) — MIT или Apache-2.0.
  Читают `.env` и YAML для разрешения ссылок на учётные данные.
- [yaml-edit](https://docs.rs/crate/yaml-edit/0.3.6) — Apache-2.0.
  Редактирует выбранную запись YAML с сохранением соседних данных.
- [axum](https://docs.rs/crate/axum/0.8.9) — MIT. Обслуживает HTTP/SSE
  профиля Fleet.
- [cap-std](https://docs.rs/crate/cap-std/4.0.3) — MIT, Apache-2.0 или
  Apache-2.0 с LLVM exception. Используется для файловых операций относительно
  открытого каталога рабочего пространства.
- [fs4](https://docs.rs/crate/fs4/1.1.1) — MIT или Apache-2.0. Используется
  для блокировки записи в журнал между процессами.
- RustCrypto `hmac` 0.12.1 — MIT или Apache-2.0. Вычисляет подпись окружения
  Workflow для Fleet.
- `reqwest` — MIT или Apache-2.0. Выполняет HTTP-вызовы модели и чтение
  исходного результата через callback Fleet.
- `url` — MIT или Apache-2.0. Проверяет адреса Git, используемые в назначении Forge.
- [zstd](https://docs.rs/crate/zstd/0.13.6) и `zstd-safe` — BSD-3-Clause.
  Пакет `zstd-sys` с реализацией Zstandard включает BSD-3-Clause и BSD-2-Clause.
  Эти зависимости используются при импорте сжатых журналов сессий.
- [tempfile](https://docs.rs/crate/tempfile/3.27.0) — MIT или Apache-2.0.
  Импорт использует временный каталог для проверки журналов до публикации.
  Fleet размещает там передаваемые через Tracker файлы до окончания операции.
- [image](https://docs.rs/crate/image/0.25.10) — MIT или Apache-2.0.
  Используются кодеки PNG, JPEG, WebP и GIF и нормализация растровых вложений.
- [jsonschema](https://docs.rs/crate/jsonschema/0.66.1) — MIT.
  Проверяет структурированные результаты MCP по объявленным схемам.
