# fixtures/COVERAGE.md — покрытие типов SessionEvent

Подсчитано скриптом по всем скопированным `session*.jsonl` (колонка `type`): 59 сценариев, 4071 событий, 74 различных типов.

| Тип (type) | Событий | Сценариев |
|---|---|---|
| agent/inbox/spliced | 401 | 56 |
| user/message | 398 | 56 |
| step/start | 309 | 56 |
| step/end | 309 | 56 |
| assistant/message | 306 | 54 |
| turn/start | 180 | 57 |
| turn/end | 180 | 57 |
| request/header | 170 | 55 |
| tool/result | 158 | 39 |
| session | 155 | 59 |
| tool/call | 155 | 39 |
| sandbox/mode | 153 | 55 |
| approval/policy | 153 | 55 |
| permission/preset | 152 | 55 |
| request/context | 147 | 55 |
| session/title | 138 | 56 |
| system/message | 121 | 50 |
| assistant/chunk | 74 | 6 |
| subagent/descriptor | 32 | 10 |
| subagent/catalog | 23 | 10 |
| session-log-deepseek/delivery-accepted | 22 | 6 |
| model/selection | 16 | 11 |
| job/registered | 15 | 10 |
| job/settled | 15 | 10 |
| approval/asked | 14 | 5 |
| approval/decided | 14 | 5 |
| hook/invoked | 13 | 4 |
| hook/result | 13 | 4 |
| compaction/start | 11 | 6 |
| compaction/summary | 11 | 6 |
| compaction/end | 11 | 6 |
| command/run | 11 | 5 |
| command/done | 11 | 5 |
| reasoning-chunks | 10 | 4 |
| tool/ptc-dispatch-start | 9 | 4 |
| tool/ptc-dispatch | 9 | 4 |
| todo/write | 9 | 4 |
| assistant/attempt | 8 | 5 |
| workspace-root/change | 8 | 3 |
| developer/message | 7 | 5 |
| team/mode | 7 | 2 |
| feedback/message-put | 6 | 1 |
| tool-workflow/run-start | 6 | 2 |
| tool-workflow/agent-start | 6 | 2 |
| tool-workflow/agent-end | 6 | 2 |
| tool-workflow/run-end | 6 | 2 |
| agent-preset/selected | 6 | 1 |
| schedule/change | 6 | 1 |
| session/end-seed | 5 | 3 |
| feedback/record | 5 | 1 |
| plan/mode | 4 | 1 |
| text-chunks | 4 | 3 |
| tool/code-dispatch-start | 4 | 2 |
| tool/code-dispatch | 4 | 2 |
| team/task | 4 | 2 |
| plugin:timeline/tree | 4 | 1 |
| image/offload | 3 | 2 |
| session/title-llm-request | 3 | 1 |
| feedback/message-delete | 3 | 1 |
| llm/retry | 3 | 2 |
| llm/retry-started | 3 | 2 |
| tool-call-chunks | 3 | 2 |
| goal/change | 2 | 1 |
| subagent/model-selection-policy | 2 | 1 |
| web/deepseek-search-llm-request | 2 | 1 |
| plugin:worktree/created | 2 | 1 |
| deliverables/presented | 2 | 1 |
| workspace/changes | 2 | 1 |
| action-cards/decision | 2 | 1 |
| compaction/prune | 1 | 1 |
| team/member | 1 | 1 |
| team/message/delivered | 1 | 1 |
| team/message/queued | 1 | 1 |
| plugin:worktree/entered | 1 | 1 |

## Сверка с KNOWN_SESSION_EVENT_TYPES

Канонический список — `packages/core/session/src/known-event-types.ts` (65 типов, generated).

- **KNOWN-типы, отсутствующие во всех снапшотах (и в корпусе):** `working-directory/change` — единственный.
  Закрывается unit-тестом кодека, golden-данных в репозитории нет.
- **Типы корпуса вне KNOWN-списка** (10): `session` (header-событие конверта, не член SessionEventMap);
  legacy stream-события `assistant/chunk`, `reasoning-chunks`, `text-chunks`, `tool-call-chunks`
  (в v4 живут внутри `assistant/message.data.stream`); legacy `tool/code-dispatch`, `tool/code-dispatch-start`
  (предшественники `tool/ptc-dispatch*`); plugin-namespaced `plugin:timeline/tree`, `plugin:worktree/created`,
  `plugin:worktree/entered`. Все присутствуют в старых поколениях (v0–v3) и нужны для проверки чтения
  старых форматов.

Полное покрытие: все 64 KNOWN-типа, встречающиеся в снапшотах, присутствуют в корпусе
(для `action-cards/decision`, `deliverables/presented`, `schedule/change`, `workspace/changes` добавлены
web/-сценарии — в session//sdk//acp/ эти типы не встречаются).
