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
