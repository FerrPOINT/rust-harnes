# dsh-todo-plan-goal

Rust-порт трёх capability TypeScript-харнессы DeepSeek: todo
(`packages/todo/tool-todo`), plan (`packages/plan/plan-mode`) и goal
(`packages/goal/goal` + `packages/goal/tool-goal`). Все три коммитят через
одну границу session-лога (`SessionLog`); интеграционный слой привязывает её
к живой сессии (`LoopSession` из dsh-loop), тесты используют in-memory лог.
Единая точка входа `TodoPlanGoalTools` строит три capability над одним логом
и регистрирует их пять инструментов — по образцу `FsTools`/`ShellTools`.

## Состав

### todo

Инструмент `todo_write` — замена всего списка задач целиком с валидацией
TS `toTodoList`: trimmed непустой уникальный `content`, не более одного
`in_progress` без разрешения параллельной работы (`TodoConfig`).
Каждый принятый вызов коммитит событие `todo/write`; fold-проекция
`todos_apply` (stateVersion 2) — last-write-wins, следующий `turn/start`
очищает список.

### plan

Plan mode как залогированное состояние: fold-проекция `plan_fold`
(stateVersion 5) над конвертами команды `/plan` (`command/run` +
`command/done`) и событиями `plan/mode`, wire-view `plan_view`
(`active`/`pending`). Инструмент `exit_plan_mode` проверяет активный режим
по закоммиченному логу, требует markdown-план с `#`-заголовком и выносит его
на ревью через канал `PlanReviewer` (решения `Approved` / `KeepPlanning` /
`Dismissed` — как `userQuestions.ask` в TS). Одобрение коммитит
`plan/mode { active: false }`; `KeepPlanning` завершается
`PlanModeError`/`PLAN_REVISION_REQUESTED` с отзывом пользователя;
`Dismissed` завершает ход (`conclude_turn`) без коммита.

### goal

Event-sourced домен цели сессии: каждая мутация коммитит полноснимочное
событие `goal/change` (версия 1, операции create/edit/pause/resume/complete/
block/clear), чтение — строгий replay fold `fold_goal` с правилами TS
(`GOAL_STATE_CORRUPT` при нарушении ревизий, счётчиков, таймстампов и
допуска goal-раундов). `GoalService` — CAS-мутации по точному
`{id, revision}`-ref, клэмп таймстампов при обратном ходе часов,
process-local активация продолжения (`GoalActivation`, не персистится).
Модельные инструменты `get_goal`/`create_goal`/`update_goal` с авторитетом
открытого хода из закоммиченного лога (`open_turn_authority`): прямой
человеческий ход либо точный текущий goal-раунд; `complete`/`blocked` в
goal-раунде откладывают wrap-up контекст (`tool-goal` notice) через
`defer_context`. Порог самодиагностики `blocked` —
`GoalToolsConfig::blocked_after_consecutive_rounds` (по умолчанию 3).

## Конфигурация

`ToolsConfig` — развёрнутые `Config` поля плагинов (дефолты равны
TS-константам): `todo.allow_parallel_in_progress` (false),
`goal_service.default_max_goal_rounds` (256),
`goal_tools.blocked_after_consecutive_rounds` (3). Невалидные значения —
громкая ошибка при конструировании, как TS-схемы при загрузке плагина.

## Тесты

Cargo запускается только в закреплённом контейнере `rust:1.88.0-bookworm`:

```bash
MSYS_NO_PATHCONV=1 docker run --rm -v "$(pwd):/src" -w /src \
  -v rust-harnes-cargo:/usr/local/cargo -v rust-harnes-target:/src/target \
  rust:1.88.0-bookworm bash -c "cargo test -p dsh-todo-plan-goal --locked"
```

Golden-тесты двух уровней:

- `tests/todo.rs`, `tests/plan.rs`, `tests/goal.rs`,
  `tests/golden_goal_rounds.rs` — зафиксированные в этом репозитории сессии
  (`fixtures/session/todo-write`, `fixtures/sdk/plan-review`,
  `fixtures/sdk/goal-rounds`);
- `tests/snapshot_corpus.rs` — записанная сессия TS-харнессы
  (`deepseek-harness/snapshots/sdk/goal-rounds`). Расположение checkout —
  переменная `DSH_SNAPSHOTS_ROOT` либо соседний `deepseek-harness` рядом с
  rust-harnes; без checkout тест печатает SKIP и проходит (конвенция
  dsh-snapshot-parity). В контейнере checkout подключается отдельным
  mount: `-v <deepseek-harness>:/deepseek-harness -e
  DSH_SNAPSHOTS_ROOT=/deepseek-harness/snapshots`.

Сравнение — по durable-проекции: текст `tool/result`, структурная идентичность
ошибки (`ToolArgsError`/`GoalError`/`PlanModeError`/`HarnessError` + код),
закоммиченные события `todo/write`/`plan/mode`/`goal/change` и deferred
wrap-up контекст сравниваются с golden-строками verbatim; плейсхолдер
`{{id:1}}` используется как литеральный id.

## Сознательные упрощения порта

- **Без Cordis-плагинной механики**: регистрация через публичный API
  `dsh-tools` registry; ревью плана — трейт `PlanReviewer` вместо
  `ctx.userQuestions`.
- **Граница сессии — трейт `SessionLog`** (append + чтение лога) вместо
  `agent.session` и реестра проекций: fold-функции чистые, привязка к
  `LoopSession` — ответственность интеграции.
- **`exit_plan_mode` коммитит `plan/mode { active: false }` сразу** при
  одобрении, а не на следующем pre-step: порядок строк в логе отличается от
  TS (там событие после `tool/result`), итоговое состояние совпадает.
- **Авторитет goal-инструментов выводится из лога** (открытый ход, прямое
  человеческое сообщение, точный goal-раунд) вместо реестра живых агентов;
  процессная активация — `set_activation` владельцем драйвера.

## Не портировано (открытые гейты)

- Обработчики команд `/plan` и `/goal` с очередями pending-selection,
  коммитящимися на pre-step; команда `/goal` и goal-round-драйвер —
  интеграция agent-loop.
- Секции системного промпта (`plan:policy`/`plan:status`, todo/goal
  guidance) и прогрессивное раскрытие инструментов `AgentToolRegistry`.
- Todo stale-list reminder (`reminder.ts` — инъекции из наблюдения шагов).
- `PLAN_REVIEW_INTERRUPTED` (перезагрузка plugin-файбера) и
  `PLAN_STATE_UNAVAILABLE`.
- Typert remote-фасад goal-домена и live-эмиссии `goal/changed` /
  `goal/activation-changed` (session event bus уже рассылает каждый
  закоммиченный `goal/change`).
- Проверки живого агента и driver-identity (`GOAL_AGENT_NOT_LIVE`,
  subagent-origin) — принадлежат интеграции с dsh-loop.
