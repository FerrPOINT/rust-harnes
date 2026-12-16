# rust-harnes

> **rust-harnes** — Rust-ядро DeepSeek Harness: перенос agent loop, сессий и
> инструментов с TypeScript-рантайма на Rust с сохранением существующих
> контрактов (JSON-RPC SDK, формат сессий). GUI-клиенты, web/desktop-приложения
> и экспериментальные пакеты в объём не входят.

<a name="overview"></a>
## Обзор / Overview

| Поле | Значение |
|---|---|
| Backend | Rust 2024, toolchain 1.88.0, tokio |
| Data | SQLite + JSONL (формат сессий DSH, чтение миграций v0→v4) |
| API | JSON-RPC для SDK, HTTP/SSE для Fleet |
| Порты | CLI/stdio или адрес `fleet.listen` для HTTP |
| License | FerrPOINT Proprietary Source-Available Evaluation License v1.0 |

Граница владения: crate'ы `crates/dsh-*` реализуют протокол и движок;
исходник TS остаётся в апстриме `deepseek-ai/deepseek-harness` и только читается
как спецификация.

<a name="capabilities"></a>
## Возможности

| Feature | Статус |
|---|---|
| Контракты и эталонные записи | JSON Schema в `contracts/`, корпус сессий в [fixtures](fixtures/INDEX.md) |
| Агентный цикл и хранение | Потоковый DeepSeek, журнал сессий, JSONL и SQLite |
| CLI и JSON-RPC SDK | Headless CLI, SDK по stdio и WebSocket, восстановление сессий с локальным рабочим каталогом |
| Fleet HTTP/SSE | [Профиль CLI](crates/dsh-cli/README.md#профиль-fleet) реализует готовность, приём, поиск, статус, поток событий, остановку и изменение текущего запуска. [Образ Fleet](deploy/fleet/README.md) читает файлы установленного поколения. Перенос взаимодействий и приёмка профилей ведутся в [PDLC-89](https://pdlc.azhukov-dev.ru/tracker/issues/8f91d178-1752-4aec-ac31-1d321ee7e38c) |

<a name="quick-start"></a>
## Quick Start

```bash
rustup show            # toolchain 1.88.0 из rust-toolchain.toml
just gate              # fmt + clippy + test в контейнере rust:1.88.0-bookworm
```

## Гейты

Cargo запускается только в закреплённом флотом контейнере
`rust:1.88.0-bookworm` (правило флота; локальный cargo не используется):

```bash
just gate
```

<a name="safety"></a>
## Безопасность

Секреты и `.env` не коммитятся. Про модель угроз и честный статус —
[SECURITY.md](SECURITY.md).

<a name="quality"></a>
## Качество

Гейты репозитория: `cargo fmt --all -- --check`,
`cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.
Регрессия ядра — replay golden-фикстур из `fixtures/` (см. план, фаза 2).
GitHub Actions во флоте не используются: проверки локальные, по
[CI-конвенции Base](https://github.com/FerrPOINT/services-base/blob/main/docs/CI_CONVENTION.md).

## Документы

- [PLAN](docs/plans/PLAN.md) — план переписывания и задачи сабагентов
- [CHANGELOG](CHANGELOG.md) · [CONTRIBUTING](CONTRIBUTING.md) ·
  [SECURITY](SECURITY.md) · [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES.md)

<a name="license"></a>
## Лицензия

FerrPOINT Proprietary Source-Available Evaluation License v1.0 — см. [LICENSE](LICENSE)
и [NOTICE](NOTICE). Исходный проект DeepSeek Harness лицензирован MIT — атрибуция
в [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
