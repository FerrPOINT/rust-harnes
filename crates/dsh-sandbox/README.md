# dsh-sandbox

Rust-порт sandbox-пакетов харнесса (`packages/sandbox/`): словарь режимов и
ошибок, канонические writable roots, диагностика runner-сбоев, эскалация
режима с локализованными маркерами, удалённая политика, сервис политики
песочницы с сессионным контекстом и локальный provider с проверкой
работоспособности Bubblewrap на Linux и профилем Seatbelt на macOS.

Ключевое правило переноса сохранено дословно: никакой имитации изоляции.
Если на платформе нет ни одного пригодного runner'а, `confine` завершается
ошибкой `SANDBOX_UNAVAILABLE`, а не «мягким» выполнением без изоляции.

## Модель и ошибки

`SandboxMode` переиспользуется из `dsh_protocol::events` (serde-написания
`read-only` / `workspace-write` / `danger-full-access`), `mode_str`
сверяется с serde тестом. `ConfinedSandboxMode` — подмножество без
`DangerFullAccess`: confinement применяется только к изолируемым режимам.

`SandboxError` (порт `packages/sandbox/sandbox` `errors.ts`) типизирован
через thiserror и несёт TS-словарь кодов: `SANDBOX_UNAVAILABLE`,
`SANDBOX_INVALID_ROOT`, `SANDBOX_PREPARATION_*` (`PreparationErrorCode`),
`SANDBOX_ESCALATION_*` (`EscalationErrorCode`). Тексты `Display` — дословно
TS. Отмена (`CancelToken` из dsh-tools = AbortSignal) даёт
`SandboxError::Aborted`, который конвертируется в
`ToolFailure::aborted()` (`{name: "AbortError", code: "ABORTED"}`).
Невалидная конфигурация — `SandboxConfigError`, fails loud в конструкторах.

## Writable roots и диагностика

`roots.rs` (порт `roots.ts`): `canonical_path` (физическая канонизация с
fallback на as-spelled), `additional_root` отклоняет symlink-алиасы
рабочего каталога (лексический путь ≠ физический), `writable_roots`
собирает workspace + дополнительные корни + `/tmp` + `temp_dir` с
first-wins дедупликацией.

`diagnostics.rs` (порт `diagnostics.ts`): `classify_runner_failure` по
exit code и сигнатурам stderr, `matches_signature`, эвристика
`is_runner_spawn_failure` (NotFound/PermissionDenied + исполняемость и
пригодный workdir) для различения «runner не запустился» и «команда внутри
runner'а упала».

## Эскалация и локали

`escalation.rs` + `locales.rs` (порт `escalation.ts`, `locales.ts`):
`wider_modes`, `ESCALATION_TARGETS`, `validate_escalation_args` и маркеры
(denial/hint/permissions_description — дословно TS) с
`LocalizedReason` на 8 локалей. `approve_escalation` через trait
`EscalationApprover` возвращает `Result<SandboxMode, EscalationFailure>`;
отмена с токеном — `Cancelled` → `ToolFailure::aborted()`.

## Remote-политика

`remote.rs` (порт `remote.ts`): `remote_sandbox_policy` — удалённое окружение
без локального runner'а получает политику по умолчанию с директорией из
переданной async-фабрики.

## Сервис политики

`service.rs` (порт `packages/sandbox/sandbox-policy`):
`SandboxPolicyService` с валидацией конфига (абсолютные корни, без NUL),
`resolve` по `SessionPolicyContext`, регистрация временных writable roots
через RAII-хендл `WritableRootRegistration` (drop снимает ровно свою
запись, мёртвые токены вычищаются). Сессионный контекст — явная структура
(`id`/`cwd`/`mode_override` + токен живости): в TS изоляция грантов
обеспечивалась WeakMap по объекту Session, в Rust resumed-сессия = новый
контекст, гранты не утекают. `render_policy_context` — дословные тексты
секции `sandbox:policy` для system-prompt (wiring в контур — гейт
dsh-loop).

## Событие `sandbox/mode`

`session_mode.rs` (порт `session-mode.ts`): `SANDBOX_MODES`,
`sandbox_mode_event`/`sandbox_mode_delegation_event` (write-path
`SessionEventKind` из dsh-protocol, `DelegationSource::Expected`),
`SandboxModeFold` (`STATE_VERSION = 1`, last-wins). dsh-session не
изменялся: fold-поведение предоставлено kit'ом.

## Локальный provider

`local/` (порт `packages/sandbox/sandbox-local`):

- `profiles.rs` — argv-профили Bubblewrap, Landlock и Seatbelt, `BWRAP_PROGRAM`,
  `BWRAP_DENIAL_SIGNATURES`, `LAUNCHER_BIN = "landlock-run"`,
  `LAUNCHER_FAILURE_EXIT = 125`, runner failure rules трёх диалектов,
  `landlock_grant_args`, `sbpl_string`, `probe_policy` (RO, корень `/`).
- `probes.rs` — `run_probe` (spawn + опрос `try_wait` с дедлайном, kill по
  таймауту), дефолтные пробы трёх runner'ов; landlock-проба с маркером
  `partially enforced` в stdout → `ProbeVerdict::Partial`.
- `mod.rs` — `LocalSandboxConfig`, `LocalSandboxProvider` с кэшем результата
  пробы и выбором Bubblewrap на Linux или Seatbelt на macOS,
  `runner_command` override → bwrap-профиль с `Full` enforcement.

Пробы исполняются через `spawn_blocking`, verdict кэшируется один раз на
provider. Итог `Unusable` всех кандидатов цепочки — `SANDBOX_UNAVAILABLE`
(fail-closed), `Partial` — понижение `SandboxEnforcement` в политике.

### Граница Linux

Bubblewrap строит файловое пространство из пустого корня. Системные
исполняемые файлы, библиотеки и данные дистрибутива монтируются для чтения.
`read-only` монтирует рабочий каталог для чтения, `workspace-write` даёт
запись в рабочий и явно разрешённые дополнительные каталоги. Монтирование
родительского каталога покрывает вложенное разрешение. Host-каталог `/tmp` заменён
отдельным временным томом. Каталоги хоста за пределами этих монтирований
недоступны. Процесс получает собственные PID, IPC и network namespaces.
На Linux проба и запуск используют системный `/usr/bin/bwrap`. Успешная
проба обязательна для выдачи argv. Landlock-профиль проверяется отдельно.

Среда запуска размещает журналы, приватные настройки и управляющие сокеты
вне разрешённых каталогов. Bubblewrap видит содержимое каталога, который
ему явно передали, включая вложенные точки монтирования.

## Тесты

Unit-тесты в модулях: словарь ошибок и TS-тексты, режимы/сверка с serde,
канонизация и symlink-алиасы (unix), классификация сбоев и сигнатуры,
маркеры эскалации всех 8 локалей, полный контур `approve_escalation` с
fake-approver'ом, remote-политика, `sandbox/mode` события и fold, сервис
политики (валидация, resolve, RAII-регистрации, render), профили и
правила диалектов, provider (кэш проб, цепочки, fail-closed).

Интеграционные `tests/local_chain.rs` (`#![cfg(unix)]`): фейковые
sh-скрипты `landlock-run`/`sandbox-exec` — парсинг full/partial,
exit 125 → unusable, таймаут пробы, выбор seatbelt по цепочке, реальные
пробы текущей платформы (usable-или-unavailable), Send-проверка ошибки.

## Windows

`dsh-windows-sandbox-run.exe` устанавливается рядом с `dsh-rs.exe` и процессом,
который встраивает SDK. Провайдер проверяет запуск с ограниченным токеном;
при отсутствии launcher или ошибке пробы запуск запрещён. Для `workspace-write`
launcher выдаёт права SID рабочего каталога и отдельного временного каталога,
а после завершения отзывает права временного каталога. Права рабочего каталога
сохраняются для повторных запусков. Ограничение касается записи: чтение и доступ
через существующие жёсткие ссылки остаются в границах прав пользователя.

## Портировано / не портировано

Портировано: `sandbox` (словарь, ошибки, roots, diagnostics, escalation,
locales, remote-policy), `sandbox-policy` (сервис, session-mode kit,
`render_policy_context`), `sandbox-local` (конфиг, цепочки, пробы, профили
bwrap/landlock/seatbelt/Windows ACL, fail-closed `confine`).

Осознанно не портировано:

- **Cordis-механика** (плагинный DI, effect-scope) — заменена явными
  конструкторами и RAII-хендлами.
- **WMI/OS-диагностика сборки** Windows-пакета.
- **Node-специфичная дискриминация syscall/path в spawn-эвристике** —
  сохранена семантика (ErrorKind + исполняемость + workdir), без
  привязки к errno Node.
- **Golden-снапшоты уровня bash-инструмента** (`bash-weaker-mode`,
  `bash-same-mode-empty-justification`, `background-confinement-failure`)
  — это контракт dsh-shell (поля `sandbox_permissions`/justification и
  маркеры в render), интеграция — открытый гейт координатора.
- **Секция `sandbox:policy` в system-prompt** — `render_policy_context`
  готов, подстановка в контур — гейт dsh-loop.

## Gate

```bash
cargo fmt -p dsh-sandbox -- --check
cargo clippy -p dsh-sandbox --all-targets --locked -- -D warnings
cargo test -p dsh-sandbox --locked
```

Для отдельной приёмки на Linux с установленным Bubblewrap и разрешёнными
user namespaces запускается сценарий настоящих монтирований.

```bash
cargo test -p dsh-sandbox --locked --test local_chain \
  linux_bubblewrap_isolates_directory_grants -- --ignored --nocapture
```

Для проверки штатных входов CLI и SDK соберите E2E-тест в закреплённом
контейнере Rust. Запустите полученный тестовый файл под пользователем
целевой среды. `DSH_E2E_BINARY` указывает на проверяемый бинарный файл.

```bash
cargo test -p dsh-cli --locked --test e2e --no-run
DSH_E2E_BINARY=/path/to/dsh-rs /path/to/e2e --ignored \
  linux_bubblewrap_enforces_cli_and_sdk_session_modes
```

Сценарий проверяет `read-only` и `workspace-write`, доступ к рабочей
папке, недоступность журналов и разделение PID, IPC и network namespaces.
На стенде без доступного Bubblewrap запустите
`linux_bubblewrap_refusal_prevents_cli_and_sdk_execution` тем же способом.
Ожидается `SANDBOX_UNAVAILABLE` в журнале обоих профилей без запуска команды.
