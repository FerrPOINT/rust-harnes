# fixtures/INDEX.md — golden-корпус сессий DeepSeek Harness

Источник: `deepseek-harness/snapshots/` (session/, sdk/, acp/, web/), срез v0.2.3-alpha.4 от 2026-12-05.
Скопированы только golden-данные: все поколения `session[.N][.vM].jsonl` родителя и дочерних ролей,
expected-файлы (`*.expected.jsonl|json|md`), `snapshot.yml` (декларация формата владельца) и `workspace.expected/`
(где сценарий мутирует workspace). Драйверы (`input.json`, `cordis*.yml`, `*.mjs`) не копировались:
для регрессии Rust-ядра эталоном служит событийный след, а не сценарий записи.

Итого: **59 сценариев**, 4071 событий в session-логах, 2703248 байт.

## Обоснование выбора

Корпус выбран по разнообразию типов событий и поведенческих веток, а не по количеству однотипных сессий.
Из 65 типов `KNOWN_SESSION_EVENT_TYPES` (`packages/core/session/src/known-event-types.ts`) скопированный
корпус покрывает все 64, встречающиеся в снапшотах (единственный отсутствующий в снапшотах тип —
`working-directory/change`, см. COVERAGE.md), плюс 10 встречающихся legacy/plugin/header-типов вне
KNOWN-списка. Обязательные категории задачи T0.2:

- **простой turn** — session/text-turn, sdk/text-turn;
- **tool calls** — session/tool-call-turn, session/parallel-tool-calls, session/bash-tool-turn, session/todo-write, session/ptc-turn;
- **compaction** — session/compaction-recovery, session/compaction-output-reserve, session/model-switch-compaction, sdk/manual-compact, sdk/minimal-image-compaction, acp/image-compaction;
- **отмена (cancel)** — acp/cancel, acp/cancel-tool-calls, sdk/ptc-cancel, sdk/serial-created, session/subagent-archive-lineage (`turn/end` reason `aborted/user` и `aborted/parent`);
- **retry/attempt** — session/empty-response-retry (v0), session/empty-response-retry-current (`llm/retry*`, `assistant/attempt`);
- **ошибки** — session/error-finish (`error/AUTH`), session/deepseek-content-refusal (`error/CONTENT_REFUSED`), session/subagent-model-failure (`error/QUOTA`), sdk/tool-scheduler-recovery (`error/UNKNOWN`), sdk/tool-error-details, session/web-fetch-transport-failure, session/mcp-oauth-error, session/subagent-depth-two-rejection;
- **escalations** — acp/escalation-approved, acp/escalation-rejected, acp/fs-escalation-approved, sdk/approval, session/hook-cc-pretool-ask (`approval/asked`+`approval/decided`);
- **sdk-методы** — sdk/* (16 сценариев: approval, manual-compact, goal-rounds, plan-review, permission-switch, session-resume, session-title-after-turn, subagent-*, max-tokens-continue и др.);
- **старые форматы** — v0 (session.jsonl): session/text-turn(+v1), empty-response-retry, error-finish, subagent-multi, packed-chunks, sdk/serial-created; несколько поколений формата у 34 сценариев (v2/v3/v4 одновременно — у 25, v3+v4 — 5, v2+v3 — 3, v0+v3+v4 — 1), только v4 — у 20;
- **прочие ветки** — hooks, team, subagent, workflow, plugin-события (worktree/timeline), turn'ы `blocked` и `max-tokens`, сессии без turn'ов (acp/handshake, acp/reject-extra-dirs).

## Таблица сценариев

Типы событий перечислены по факту из скопированных `session*.jsonl` сценария (родитель + дети, все версии),
отсортированы; число событий — сумма строк всех `session*.jsonl`; размер — все скопированные файлы сценария.

| Сценарий | Область | Категории | Файлов | Событий | Байт | Типы событий |
|---|---|---|---|---|---|---|
| acp/cancel | acp | acp, cancel | 5 | 50 | 12552 | agent/inbox/spliced, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, turn/end, turn/start, user/message |
| acp/cancel-tool-calls | acp | acp, cancel, tool | 6 | 64 | 23831 | agent/inbox/spliced, approval/policy, assistant/message, job/registered, job/settled, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| acp/escalation-approved | acp | acp, escalation | 7 | 73 | 36504 | agent/inbox/spliced, approval/asked, approval/decided, approval/policy, assistant/message, job/registered, job/settled, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| acp/escalation-rejected | acp | acp, escalation | 5 | 71 | 37959 | agent/inbox/spliced, approval/asked, approval/decided, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| acp/fs-escalation-approved | acp | acp, escalation, fs | 6 | 71 | 31603 | agent/inbox/spliced, approval/asked, approval/decided, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| acp/handshake | acp | acp, edge | 4 | 2 | 1093 | session |
| acp/image-compaction | acp | acp, compaction, image | 6 | 92 | 41279 | agent/inbox/spliced, approval/policy, assistant/message, compaction/end, compaction/start, compaction/summary, image/offload, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, turn/end, turn/start, user/message |
| acp/reject-extra-dirs | acp | acp, edge, error | 4 | 2 | 769 | session |
| sdk/approval | sdk | sdk, escalation | 3 | 30 | 14277 | agent/inbox/spliced, approval/asked, approval/decided, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, turn/end, turn/start, user/message |
| sdk/goal-rounds | sdk | sdk, goal | 2 | 59 | 25442 | agent/inbox/spliced, approval/policy, assistant/message, command/done, command/run, goal/change, permission/preset, request/context, request/header, sandbox/mode, session, session-log-deepseek/delivery-accepted, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| sdk/manual-compact | sdk | sdk, compaction | 4 | 40 | 147921 | agent/inbox/spliced, approval/policy, assistant/message, command/done, command/run, compaction/end, compaction/start, compaction/summary, permission/preset, request/context, request/header, sandbox/mode, session, session-log-deepseek/delivery-accepted, session/title, step/end, step/start, system/message, turn/end, turn/start, user/message |
| sdk/max-tokens-continue | sdk | sdk, max-tokens | 4 | 75 | 25400 | agent/inbox/spliced, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, turn/end, turn/start, user/message |
| sdk/minimal-image-compaction | sdk | sdk, compaction, image | 6 | 29 | 68078 | agent/inbox/spliced, assistant/attempt, assistant/message, compaction/end, compaction/start, compaction/summary, image/offload, request/context, request/header, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| sdk/permission-switch | sdk | sdk, command | 2 | 42 | 16593 | agent/inbox/spliced, approval/policy, assistant/message, command/done, command/run, permission/preset, request/context, request/header, sandbox/mode, session, session-log-deepseek/delivery-accepted, session/title, step/end, step/start, system/message, turn/end, turn/start, user/message |
| sdk/plan-review | sdk | sdk, plan | 4 | 85 | 124395 | agent/inbox/spliced, approval/policy, assistant/message, command/done, command/run, developer/message, permission/preset, plan/mode, request/context, request/header, sandbox/mode, session, session-log-deepseek/delivery-accepted, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| sdk/ptc-cancel | sdk | sdk, cancel | 2 | 22 | 12146 | agent/inbox/spliced, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/ptc-dispatch, tool/ptc-dispatch-start, tool/result, turn/end, turn/start, user/message |
| sdk/serial-created | sdk | sdk, chunks, cancel | 4 | 76 | 21790 | agent/inbox/spliced, approval/policy, assistant/chunk, assistant/message, permission/preset, reasoning-chunks, request/context, request/header, sandbox/mode, session, session-log-deepseek/delivery-accepted, session/title, step/end, step/start, system/message, text-chunks, turn/end, turn/start, user/message |
| sdk/session-resume | sdk | sdk, resume | 2 | 35 | 16763 | agent/inbox/spliced, approval/policy, assistant/message, model/selection, permission/preset, request/context, request/header, sandbox/mode, session, session/end-seed, session/title, step/end, step/start, system/message, turn/end, turn/start, user/message |
| sdk/session-title-after-turn | sdk | sdk, title | 4 | 57 | 20917 | agent/inbox/spliced, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, session/title-llm-request, step/end, step/start, system/message, turn/end, turn/start, user/message |
| sdk/subagent-dsh-sdk-dynamic-route | sdk | sdk, subagent | 13 | 123 | 121744 | agent/inbox/spliced, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, subagent/catalog, subagent/model-selection-policy, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| sdk/subagent-mixed | sdk | sdk, subagent | 10 | 265 | 119145 | agent/inbox/spliced, approval/policy, assistant/message, model/selection, permission/preset, request/context, request/header, sandbox/mode, session, session/end-seed, session/title, step/end, step/start, subagent/catalog, subagent/descriptor, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| sdk/text-turn | sdk | sdk, feedback, command | 7 | 74 | 38205 | agent/inbox/spliced, approval/policy, assistant/message, command/done, command/run, feedback/message-delete, feedback/message-put, feedback/record, permission/preset, request/context, request/header, sandbox/mode, session, session-log-deepseek/delivery-accepted, session/title, step/end, step/start, system/message, turn/end, turn/start, user/message |
| sdk/tool-error-details | sdk | sdk, error, tool | 7 | 62 | 103581 | agent/inbox/spliced, approval/policy, assistant/message, developer/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/ptc-dispatch, tool/ptc-dispatch-start, tool/result, turn/end, turn/start, user/message |
| sdk/tool-scheduler-recovery | sdk | sdk, error | 5 | 63 | 38977 | agent/inbox/spliced, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, todo/write, tool/call, tool/result, turn/end, turn/start, user/message |
| session/advanced-toolchain | session | workflow, subagent | 14 | 264 | 217045 | agent/inbox/spliced, approval/policy, assistant/message, developer/message, model/selection, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, subagent/catalog, subagent/descriptor, system/message, tool-workflow/agent-end, tool-workflow/agent-start, tool-workflow/run-end, tool-workflow/run-start, tool/call, tool/code-dispatch, tool/code-dispatch-start, tool/ptc-dispatch, tool/ptc-dispatch-start, tool/result, turn/end, turn/start, user/message |
| session/bash-tool-turn | session | tool, job | 4 | 67 | 24395 | agent/inbox/spliced, approval/policy, assistant/message, job/registered, job/settled, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| session/compaction-output-reserve | session | compaction | 3 | 59 | 24269 | agent/inbox/spliced, approval/policy, assistant/message, compaction/end, compaction/start, compaction/summary, job/registered, job/settled, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message, workspace-root/change |
| session/compaction-recovery | session | compaction, attempt, v2-v4 | 6 | 87 | 93311 | agent/inbox/spliced, approval/policy, assistant/attempt, assistant/message, compaction/end, compaction/start, compaction/summary, job/registered, job/settled, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| session/deepseek-content-refusal | session | error | 2 | 17 | 5685 | agent/inbox/spliced, approval/policy, assistant/attempt, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, turn/end, turn/start, user/message |
| session/empty-response-retry | session | retry, v0 | 3 | 25 | 10831 | agent/inbox/spliced, approval/policy, assistant/chunk, assistant/message, llm/retry, llm/retry-started, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, turn/end, turn/start, user/message |
| session/empty-response-retry-current | session | retry, attempt | 3 | 40 | 10844 | agent/inbox/spliced, approval/policy, assistant/attempt, assistant/message, llm/retry, llm/retry-started, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, turn/end, turn/start, user/message |
| session/error-finish | session | error, v0 | 3 | 16 | 7937 | agent/inbox/spliced, approval/policy, assistant/chunk, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, turn/end, turn/start, user/message |
| session/hook-cc-pretool-ask | session | hook, escalation | 4 | 77 | 26268 | agent/inbox/spliced, approval/asked, approval/decided, approval/policy, assistant/message, hook/invoked, hook/result, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| session/hook-cc-promptsubmit-block | session | hook, blocked | 4 | 30 | 3363 | agent/inbox/spliced, approval/policy, hook/invoked, hook/result, permission/preset, sandbox/mode, session, turn/end, turn/start |
| session/hook-codex-stop-continue | session | hook | 6 | 80 | 23100 | agent/inbox/spliced, approval/policy, assistant/message, hook/invoked, hook/result, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, turn/end, turn/start, user/message |
| session/mcp-oauth-error | session | error, mcp | 4 | 25 | 77754 | agent/inbox/spliced, approval/policy, assistant/message, developer/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| session/model-switch-compaction | session | compaction, model | 3 | 45 | 52293 | agent/inbox/spliced, approval/policy, assistant/message, compaction/end, compaction/prune, compaction/start, compaction/summary, job/registered, job/settled, model/selection, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message, workspace-root/change |
| session/packed-chunks | session | chunks, v0 | 3 | 39 | 18660 | agent/inbox/spliced, approval/policy, assistant/chunk, assistant/message, hook/invoked, hook/result, permission/preset, reasoning-chunks, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, text-chunks, tool-call-chunks, tool/call, tool/result, turn/end, turn/start, user/message |
| session/parallel-tool-calls | session | tool | 4 | 71 | 21267 | agent/inbox/spliced, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| session/ptc-turn | session | tool, ptc | 6 | 81 | 69513 | agent/inbox/spliced, approval/policy, assistant/message, job/registered, job/settled, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/code-dispatch, tool/code-dispatch-start, tool/ptc-dispatch, tool/ptc-dispatch-start, tool/result, turn/end, turn/start, user/message |
| session/subagent-agent-preset | session | subagent | 7 | 55 | 89213 | agent-preset/selected, agent/inbox/spliced, approval/policy, assistant/message, model/selection, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, subagent/catalog, subagent/descriptor, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| session/subagent-archive-lineage | session | subagent, blocked, cancel | 7 | 76 | 26912 | agent/inbox/spliced, approval/policy, assistant/message, model/selection, permission/preset, request/context, request/header, sandbox/mode, session, session/end-seed, session/title, step/end, step/start, subagent/catalog, subagent/descriptor, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| session/subagent-depth-two-rejection | session | subagent, error | 10 | 213 | 70992 | agent/inbox/spliced, approval/policy, assistant/message, model/selection, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, subagent/catalog, subagent/descriptor, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| session/subagent-max-tokens-partial | session | subagent, max-tokens | 7 | 146 | 45576 | agent/inbox/spliced, approval/policy, assistant/message, model/selection, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, subagent/catalog, subagent/descriptor, system/message, todo/write, tool/call, tool/result, turn/end, turn/start, user/message |
| session/subagent-model-failure | session | error, subagent | 3 | 55 | 20716 | agent/inbox/spliced, approval/policy, assistant/attempt, assistant/message, model/selection, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, subagent/catalog, subagent/descriptor, system/message, todo/write, tool/call, tool/result, turn/end, turn/start, user/message |
| session/subagent-multi | session | subagent, chunks, v0 | 7 | 101 | 59492 | agent/inbox/spliced, approval/policy, assistant/chunk, assistant/message, permission/preset, reasoning-chunks, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, subagent/descriptor, text-chunks, tool-call-chunks, tool/call, tool/result, turn/end, turn/start, user/message |
| session/team-historical-records | session | team | 2 | 43 | 11532 | agent/inbox/spliced, approval/policy, assistant/message, developer/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, team/member, team/message/delivered, team/message/queued, team/mode, team/task, tool/call, tool/result, turn/end, turn/start, user/message |
| session/team-task-inbox | session | team | 3 | 78 | 27647 | agent/inbox/spliced, approval/policy, assistant/message, model/selection, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, subagent/catalog, subagent/descriptor, system/message, team/mode, team/task, tool/call, tool/result, turn/end, turn/start, user/message |
| session/text-turn | session | turn, chunks, v0/v1 | 6 | 50 | 46464 | agent/inbox/spliced, approval/policy, assistant/chunk, assistant/message, permission/preset, reasoning-chunks, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, turn/end, turn/start, user/message |
| session/timeline-plan | session | plugin | 4 | 54 | 78574 | agent/inbox/spliced, approval/policy, assistant/message, permission/preset, plugin:timeline/tree, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| session/todo-write | session | tool | 4 | 68 | 26516 | agent/inbox/spliced, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, todo/write, tool/call, tool/result, turn/end, turn/start, user/message |
| session/tool-call-turn | session | turn, tool, v2-v4 | 4 | 67 | 24172 | agent/inbox/spliced, approval/policy, assistant/message, job/registered, job/settled, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| session/web-fetch-transport-failure | session | error, tool | 2 | 22 | 10066 | agent/inbox/spliced, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| session/web-search-endpoint-guidance | session | web-search | 4 | 67 | 45856 | agent/inbox/spliced, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message, web/deepseek-search-llm-request |
| session/workflow-run | session | workflow | 7 | 132 | 53261 | agent/inbox/spliced, approval/policy, assistant/message, model/selection, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, subagent/catalog, subagent/descriptor, system/message, tool-workflow/agent-end, tool-workflow/agent-start, tool-workflow/run-end, tool-workflow/run-start, tool/call, tool/result, turn/end, turn/start, user/message |
| session/worktree | session | plugin, workspace | 8 | 121 | 73339 | agent/inbox/spliced, approval/policy, assistant/message, job/registered, job/settled, permission/preset, plugin:worktree/created, plugin:worktree/entered, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message, workspace-root/change |
| web/changed-files-turn | web | web, deliverables | 14 | 90 | 73259 | agent/inbox/spliced, approval/policy, assistant/message, deliverables/presented, job/registered, job/settled, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message, workspace/changes |
| web/connector-recommendations | web | web, action-cards | 7 | 26 | 73182 | action-cards/decision, agent/inbox/spliced, approval/policy, assistant/message, permission/preset, request/context, request/header, sandbox/mode, session, session/title, step/end, step/start, system/message, tool/call, tool/result, turn/end, turn/start, user/message |
| web/schedule-catalog | web | web, schedule | 6 | 22 | 58980 | assistant/message, schedule/change, session, session/title, step/end, step/start, turn/end, turn/start, user/message |

## Почему именно эти сценарии

| Сценарий | Обоснование |
|---|---|
| acp/cancel | turn/end aborted/user по session/cancel, v2/v3/v4 |
| acp/cancel-tool-calls | отмена во время выполнения tool calls |
| acp/escalation-approved | approval/asked+decided: эскалация подтверждена |
| acp/escalation-rejected | approval/asked+decided: эскалация отклонена |
| acp/fs-escalation-approved | fs-эскалация за пределы workspace, подтверждена |
| acp/handshake | сессия без turn'ов (только header-событие), v2/v3 |
| acp/image-compaction | image/offload + compaction в ACP, v2/v3/v4 |
| acp/reject-extra-dirs | ACP-отказ extra dirs; сессия без turn'ов |
| sdk/approval | approval/asked+decided через SDK; workspace.expected-оракул |
| sdk/goal-rounds | goal/change; command/run |
| sdk/manual-compact | compaction через SDK-команду manual compact |
| sdk/max-tokens-continue | turn/end max-tokens с продолжением |
| sdk/minimal-image-compaction | image/offload + compaction + assistant/attempt |
| sdk/permission-switch | command/run + смена permission/preset |
| sdk/plan-review | plan/mode; command/run |
| sdk/ptc-cancel | turn/end aborted/user при отмене PTC через SDK |
| sdk/serial-created | serial agent/created; chunk-типы; aborted/user; форматы v0+v3+v4 |
| sdk/session-resume | session/end-seed при resume сессии |
| sdk/session-title-after-turn | session/title-llm-request, v2/v3/v4 |
| sdk/subagent-dsh-sdk-dynamic-route | единственный subagent/model-selection-policy |
| sdk/subagent-mixed | subagent + session/end-seed, v2/v3/v4 |
| sdk/text-turn | единственные feedback/message-put, feedback/record, feedback/message-delete; command/run+done |
| sdk/tool-error-details | детализированные ошибки tool/result |
| sdk/tool-scheduler-recovery | turn/end error/UNKNOWN с восстановлением планировщика |
| session/advanced-toolchain | tool-workflow/agent-start+agent-end, subagent/catalog+descriptor, дочерние роли |
| session/bash-tool-turn | shell-tool turn с job/registered + job/settled |
| session/compaction-output-reserve | compaction с резервом вывода + workspace-root/change |
| session/compaction-recovery | compaction/start+summary+end с восстановлением, assistant/attempt |
| session/deepseek-content-refusal | turn/end reason error/CONTENT_REFUSED + assistant/attempt |
| session/empty-response-retry | llm/retry-started + llm/retry после пустого ответа модели, формат v0 |
| session/empty-response-retry-current | тот же retry в текущем формате (v3/v4) + assistant/attempt |
| session/error-finish | turn/end reason error/AUTH (ошибка провайдера), формат v0 |
| session/hook-cc-pretool-ask | approval/asked+decided через hook; hook/invoked + hook/result |
| session/hook-cc-promptsubmit-block | turn/end reason blocked от promptsubmit-hook |
| session/hook-codex-stop-continue | stop-hook с continue (hook/invoked + hook/result) |
| session/mcp-oauth-error | MCP OAuth ошибка; developer/message |
| session/model-switch-compaction | единственный compaction/prune в корпусе; model/selection |
| session/packed-chunks | packed text-chunks/tool-call-chunks/reasoning-chunks, формат v0 |
| session/parallel-tool-calls | несколько tool/call в одном step |
| session/ptc-turn | tool/ptc-dispatch(+start) и legacy tool/code-dispatch(+start), v2/v3/v4 |
| session/subagent-agent-preset | agent-preset/selected (6 событий) |
| session/subagent-archive-lineage | turn/end blocked + aborted/parent; session/end-seed |
| session/subagent-depth-two-rejection | отказ глубины subagent (rejection), v2/v3/v4 |
| session/subagent-max-tokens-partial | turn/end reason max-tokens с частичным результатом |
| session/subagent-model-failure | turn/end reason error/QUOTA у subagent; assistant/attempt, todo/write |
| session/subagent-multi | дочерние роли session.1/session.2; все legacy chunk-типы, формат v0 |
| session/team-historical-records | единственные team/member, team/message/delivered, team/message/queued; team/task |
| session/team-task-inbox | team/task + team/mode в inbox-потоке |
| session/text-turn | простой текстовый turn в старейших форматах v0/v1; потоковые assistant/chunk + reasoning-chunks |
| session/timeline-plan | plugin:timeline/tree |
| session/todo-write | todo/write, v2/v3/v4 |
| session/tool-call-turn | базовый tool call (tool/call -> tool/result) во всех трёх актуальных форматах |
| session/web-fetch-transport-failure | ошибка транспорта web-fetch tool |
| session/web-search-endpoint-guidance | web/deepseek-search-llm-request |
| session/workflow-run | tool-workflow/run-start + run-end, v2/v3/v4 |
| session/worktree | plugin:worktree/created + plugin:worktree/entered; workspace-root/change |
| web/changed-files-turn | deliverables/presented + workspace/changes |
| web/connector-recommendations | action-cards/decision |
| web/schedule-catalog | schedule/change (единственный носитель типа в корпусе) |
