# dsh-shell

Rust-порт модельного инструмента `bash` TypeScript-харнессы и его локального
исполнителя:

- контракт инструмента и рендеринг — `@deepseek-ai/dsh-tool-bash`
  (`packages/shell/tool-bash`);
- бюджеты и request/spec split исполнителя — `@deepseek-ai/dsh-bash-local`
  (`packages/shell/bash-local`);
- механика persistent-shell (один процесс bash на агента, маркерный
  протокол завершения, сброс при таймауте) —
  `@deepseek-ai/dsh-tool-bash-persistent`
  (`packages/shell/tool-bash-persistent`), без его PTY-бэкенда;
- захват потоков с ограниченным хвостом и spill-файлом —
  `packages/subprocess/subprocess-local` (`output.ts`);
- token-бюджетный retention результата с локатором — текстовая ветвь
  `@deepseek-ai/dsh-spill-policy` (`packages/spill/spill-policy`) поверх
  фиксированной оценки токенов `packages/llm/token-meter` (`ceil(len/4)+4`).

Инструмент регистрируется напрямую в `dsh_tools::ToolRegistry` через
`ShellTools::register` (плюс один `tools/post-execute` retention-хук) и
выполняется через guarded `ToolPipeline`: durable-события
`tool/call` → `tool/result` принадлежат pipeline (model-visible ⟺ logged),
crate ничего не пишет в лог сессии сам.

## Request/spec split

Граница «явное важнее неявного» — как в TS: аргументы модели становятся
`ShellExecRequest`, `ShellContext::resolve` владеет всеми дефолтами и крышками
и возвращает полностью конкретный `ShellExecSpec`; в путь исполнения
(`PersistentShell::run`) попадает только spec — скрытых `?? default` внутри
`run()` нет. `resolve` заполняет `timeoutMs` из конфигурации
(`default_timeout_ms`, clamp к `max_timeout_ms`) и разрешает `workdir`
относительно корня workspace (относительный путь присоединяется, абсолютный
выигрывает — TS `resolveWorkdir`).

## Persistent shell

Один долгоживущий `bash --norc` на вызывающий scope (`Option<ScopeId>`),
команды сериализуются через per-agent mutex (TS `serialized`). Текущий
каталог и экспортированные переменные сохраняются между вызовами
(«State is persistent across command calls»); `workdir` вызова — это `cd`,
который наследуют следующие вызовы. Завершение команды определяется
маркерным протоколом: строка `__DSH_SHELL_END_<nonce>:<status>:<$PWD>`
(маркер ищется как подстрока — вывод без завершающего перевода строки не
ломает протокол, как `lastIndexOf` в TS). Канонический `cwd` результата и
`meta.cwd` берутся из маркера, поэтому `cd` отражается точно.

Таймаут и отмена убивают весь shell (SIGKILL); следующий вызов поднимает
свежий процесс из корня workspace — семантика TS-сброса persistent shell.
Завершение самого shell до маркера (например, команда `exit`) — громкая
ошибка `SHELL_DIED`, shell пересоздаётся. Команды читают stdin из
`/dev/null` (ветка TS `stdin_read` не портирована).

Окружение процесса — модельные `ENV_OVERRIDES` из TS (`NO_COLOR=1`,
`TERM=dumb`, `PAGER=cat`, `GIT_PAGER=cat`).

## Конфигурация

`ShellToolsConfig` — развёрнутые крышки (дефолты равны TS-константам):

- `default_timeout_ms` (120_000), `max_timeout_ms` (600_000) — таймаут
  команды и верхняя граница переопределения;
- `max_output_bytes` (64_000) — in-memory хвост каждого потока;
- `max_spill_bytes` (64 MiB) — крышка spill-файла потока; превышение
  отбрасывает неполный spill;
- `spill_root` — корень spill-хранилища; `None` — лениво созданный приватный
  каталог `<tmpdir>/dsh-shell-<pid>` (TS private tmpdir spill);
- `max_inline_tokens` — бюджет retention-хука (TS `maxInlineTokens`);
  `None` отключает retention (результаты проходят без изменений).

Нулевые бюджеты — громкая ошибка конфигурации при создании `ShellTools`
(TS `assertServiceableBashConfig`).

## Spill

Два уровня, как в TS:

1. **Исполнитель**: поток длиннее `max_output_bytes` оставляет в памяти
   хвост, полный поток пишется в spill-файл, рендер добавляет
   `[output truncated; full output: <path>]` (`(unavailable)`, если
   хранилище недоступно — успех команды ошибкой не становится).
2. **Политика (post-execute хук)**: текст результата дороже
   `max_inline_tokens` токенов сохраняется целиком (`<id12>-bash.txt`) и
   заменяется оценёнными головой и хвостом вокруг `[...]` с notice
   `(Omitted N bytes. Full formatted result stored at: <path>. Use read with
   offset/limit, or grep this path to search within it.)`. Порог, сплит
   голова/хвост и арифметика notice — точный порт TS (включая прайсинг
   worst-case notice в резерв бюджета); golden `bash-spill` воспроизводится
   побайтово.

Ошибка сохранения spill никогда не превращает успешный вызов в ошибку.

## Рендеринг и ошибки

`render_result` — порт TS `renderResult`: stdout, затем секция `[stderr]`,
затем маркеры `[timed out after Nms]`, `[killed by signal: X]`,
`[exit code: N]`; ненулевой выход — репорт, не ошибка. Ошибки типизированы:
`ShellError` (`SHELL_CONFIG`/`SHELL_DIED`/`SHELL_DESYNC`/`SHELL_IO`),
spawn — словарь `SubprocessError` (`SUBPROCESS_SPAWN_NOT_FOUND`/
`SUBPROCESS_SPAWN_FAILED`), аргументы — `ToolArgsError`/`INVALID_ARGS` с
формулировками TS дословно.

## Тесты

Cargo запускается только в закреплённом контейнере `rust:1.88.0-bookworm`:

```bash
MSYS_NO_PATHCONV=1 docker run --rm -v "$(pwd):/src" -w /src \
  -v rust-harnes-cargo:/usr/local/cargo -v rust-harnes-target:/src/target \
  rust:1.88.0-bookworm bash -c "cargo test -p dsh-shell --locked"
```

Тесты выполняют реальный bash внутри контейнера (Linux); на Windows-хосте
не рассчитаны. Состав:

- unit (`src/*/tests`) — quoting, маркерный протокол, bounded tail, арифметика
  retention (включая golden-числа `bash-spill`: голова 264 + хвост 264,
  omitted 1494), маркеры рендера;
- `tests/behavior.rs` — персистентность cwd/env, `workdir`, секция stderr,
  exit-коды, таймаут с пересозданием shell, spill полного потока,
  retention-хук, контракт аргументов;
- `tests/golden_snapshots.rs` — записанные сессии TS-харнессы
  (`deepseek-harness/snapshots/session/bash-*`). Расположение checkout —
  переменная `DSH_SNAPSHOTS_ROOT` либо соседний `deepseek-harness` рядом с
  rust-harnes; без checkout тесты печатают SKIP и проходят (конвенция
  dsh-snapshot-parity). В контейнере checkout подключается отдельным
  mount: `-v <deepseek-harness>:/deepseek-harness -e
  DSH_SNAPSHOTS_ROOT=/deepseek-harness/snapshots`.

Golden-покрытие (воспроизводимое подмножество `bash-*` корпуса):

- `bash-tool-turn` — полный конверт `tool/result` (текст, `meta.cwd`,
  отсутствие ошибки), включая vacuous whitespace-only `justification`;
- `bash-spill` — retention над 2022-байтным выводом при
  `max_inline_tokens=200`; записанная команда использует `node`, replay
  подставляет bash-builtin эквивалент с идентичным выводом (в контейнере
  нет node), spill-локатор фиксированной длины 70 символов строится
  контролируемым путём и токенизируется перед сравнением.

Отсеянные сценарии (открытые гейты):

- `bash-startup-timeout` — golden-конверт это promotion в фоновую job
  (`[still running after 1ms; moved to background job ...]`); нужен
  непортированный реестр `dsh-jobs`. Foreground-семантика таймаута (kill по
  дедлайну) покрыта `behavior.rs`.
- `bash-same-mode-empty-justification`, `bash-weaker-mode` — обе записаны под
  sandbox-композицией; sandbox-режимы и эскалация — лента T3.8. В этой
  композиции `sandbox_permissions`/непустой `justification` отклоняются как
  незадекларированные (формулировка TS `rejectUnadvertisedArgs` дословно).

## Сознательные упрощения порта

- **Без Cordis-плагинной механики**: регистрация через публичный API
  `dsh-tools` registry; retention — через `on_post_execute` хук pipeline.
- **Pipes вместо PTY**: нет scrollback-страниц и readiness по промпту;
  stderr команды перенаправляется в per-command scratch-файл (чистое
  разделение потоков), собственный stderr shell дренируется в
  диагностический хвост.
- **Без SIGTERM→SIGKILL эскалации** (`graceMs`): таймаут сразу SIGKILLит
  shell-процесс; дочерние процессы команды не убиваются группой (нет
  process-group управления) — orphaned дети завершаются сами.
- **Без классификации сигнала команды**: маркер несёт exit status;
  `signal` в каноническом значении всегда `null`.
- **`exit` в команде завершает shell** и читается как `SHELL_DIED` без
  частичного вывода (TS persistent восстанавливает вывод из scrollback —
  здесь его нет).

## Не портировано (открытые гейты)

- Sandbox-режимы и эскалация (`sandbox_permissions`/`justification` как
  задекларированные поля, `ctx.sandboxPolicy`, approval-поток) — T3.8.
- Фоновые jobs и promotion по таймауту (`run_in_background`, `dsh-jobs`,
  маркер `[still running ...]`) — отдельный crate jobs.
- Удалённые execution-environments (`exec.environment`).
- Managed `DSH_*` окружение (`ctx.shellEnv`) и credential scrub env
  (принадлежат subprocess/shell-env сервисам TS).
- Секция системного промпта `tool:bash` и UI presentation-проекции
  (`presentCall`/`presentResult`) сверх replayable `meta.cwd`.
- Инструмент `pwsh` и sandbox-варианты исполнителей.
