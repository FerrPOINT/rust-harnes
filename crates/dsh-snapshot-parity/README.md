# dsh-snapshot-parity

Dev-only тестовый раннер snapshot-parity: прогоняет зафиксированный корпус
фазы 2 `deepseek-harness/snapshots/sdk` против Rust-ядра через реальный бинарь
`dsh-sdk-server` по stdio JSON-RPC и сверяет результат с зафиксированными
оракулами TS-харнессы. Crate никогда не публикуется (`publish = false`) и не
является частью производственного кода.

## Что проверяется

Для каждого сценария раннер:

1. Извлекает replay-скрипт из зафиксированной сессии (`data.stream` записей
   `assistant/message`/`assistant/attempt` копируются verbatim — порт
   `deriveReplayScript` из `@deepseek-ai/dsh-llm-replay`).
2. Поднимает `dsh-sdk-server --sessions <tmp> --replay <script>` как
   subprocess и управляет им по stdio JSON-RPC тем же способом, что и
   TS-драйвер (`sdk.snapshot.ts`): `initialize` → `session/prompt` с
   `sessionId = "fixture-root-session"` и `timeZone = "UTC"` →
   `session/wait` на каждый ход → `shutdown`.
3. Сверяет три поверхности:
   - **результат run** — receipt `messageId` каждого prompt и финальный
     assistant-текст последнего хода;
   - **notification stream** — self-consistency: каждое событие durable-лога
     после header и трёх setup-записей доставлено уведомлением
     `session.event` в том же порядке и с тем же payload (без seq/time), а
     `session.status` образует скобку running…idle. У сценариев корпуса нет
     зафиксированных wire-голденов (`notifications.expected.jsonl`), поэтому
     действует именно self-consistency — как в TS;
   - **персистированный session JSONL** — после нормализации сравнивается с
     оракулом.

## Нормализация

`src/normalize.rs` — порт
`packages/test-support/session-snapshot/src/normalize.ts`
(`normalizeStdout`, `normalizeSessionLog`, `normalizeSessionFormatMetadata`,
`projectSessionSnapshot`, `scrubSessionSnapshot`/`scrubModelRequestContent`)
и `decodeSeqRanges` из `packages/core/session/src/seq-ranges.ts`.
`src/identity.rs` — порт `identity.ts` (`redactSessionSnapshotIds`) с
токенами volatile identities (`{{session:1}}`, `{{message:N}}`, …) по
правилам `snapshots/AGENTS.md`.

Сознательные сокращения порта (фаза 2 их не упражняет):

- `prepareSessionSnapshotFixtureForComparison` (миграция каталогов из
  `@deepseek-ai/dsh-llm-replay`) не портирована: на входе сравнения только
  v4-логи, где трансформация — тождественная. Replay-ввод multi-turn (v2)
  нормализации не подлежит: сверяется retained-оракул `writer.expected.jsonl`.
- `tokenizeSessionFixtureCwd` (authoring-утилита) не портирована.
- Lookahead-и JS-регулярных выражений выражены захватом терминатора
  (regex crate не поддерживает lookaround); семантика сохранена.

## Сравнение с оракулом

TS харнесса требует точного равенства нормализованных логов. Для Rust-порта
это невозможно из-за задокументированных отклонений состава (см. README
`dsh-sdk-server`), поэтому `src/compare.rs` реализует отклонение-осведомлённое
сравнение: записи оракула — упорядоченная подпоследовательность фактического
лога с capture-binding токенов `{{kind:N}}` (первое вхождение связывает,
последующие проверяются на согласованность) и явными правилами:

- **D1** — записи `user/message` с `source.kind = "skill-catalog"` исключаются
  (нет skills service);
- **D2** — `system/message` сверяется только по `turn`/`step` (порт собирает
  одну секцию вместо 15);
- **D3** — поле `tools` в `request/header` пропускается по токену `{{tools}}`
  (пустой реестр инструментов порта);
- **D4** — из runtime-context исключается секция `subagent:identity` с
  пересборкой reminder-текста (нет subagents service);
- **D5** — `messageSeqs`/`sourceEventSeqs` сравниваются по длине (нумерация
  seq сдвинута дополнительными записями порта);
- **D12** — `replayState` в source assistant-сообщения игнорируется
  (adapter-specific);
- **P1** — `session-log-deepseek/delivery-accepted` исключается (плагин
  delivery не портирован);
- **P2** — `session/title-llm-request` и `session/title` с
  `source.kind = "provider"` исключаются (LLM-провайдер заголовков не
  портирован; fallback-title портирован и сверяется);
- **P3** — serial-created пинит состав `workspace-write`/`ask`, а порт всегда
  открывает сессию с `danger-full-access`/`never`: три setup-записи
  исключаются из сверки, фактические значения порта проверяются отдельным
  утверждением в тесте;
- **P4** — serial-created двигается плагином `serial-created-fixture`
  (inject в `next-step` inbox + `agent.cancel`), недоступным через SDK wire:
  из оракула исключаются прерванный сегмент turn 1, inbox-записи `next-step`
  и plugin-сообщения; номера ходов оракула сдвинуты на 1
  (`oracle_turn_offset`), runtime-context сверяется по `kind`/`form`.

Записи хода 2+ (`system/message`, `request/header`, `request/context`),
которые порт пишет на каждый вызов модели, а авторские голдены опускают,
покрыты самой подпоследовательностью.

## Запуск

Данные читаются из соседнего checkout `deepseek-harness` (read-only):
`<workspace>/../deepseek-harness/snapshots`, переопределяется переменной
`DSH_SNAPSHOTS_ROOT`. Если checkout отсутствует, сценарные тесты
завершаются явным skip (`SKIP <scenario>: <причина>` в stderr) — это
осознанное решение, зафиксированное в отчёте координатору; unit-тесты
нормализации на синтетических данных работают всегда. Бинарь
`dsh-sdk-server` собирается из теста (`cargo build -p dsh-sdk-server`),
переопределяется `DSH_SDK_SERVER_BIN`.

```bash
cargo test -p dsh-snapshot-parity
```

В закреплённом контейнере (с mount checkout deepseek-harness):

```bash
MSYS_NO_PATHCONV=1 docker run --rm \
  -v /c/git/wmt-gitlab/rust-harnes:/src -w /src \
  -v /c/git/wmt-gitlab/deepseek-harness:/deepseek-harness:ro \
  -v rust-harnes-cargo:/usr/local/cargo -v rust-harnes-target-owner:/src/target \
  -e DSH_SNAPSHOTS_ROOT=/deepseek-harness/snapshots \
  rust:1.88.0-bookworm bash -c \
  "cargo fmt -p dsh-snapshot-parity -- --check \
   && cargo clippy -p dsh-snapshot-parity --all-targets --locked -- -D warnings \
   && cargo test -p dsh-snapshot-parity --locked"
```

## Корпус `snapshots/sdk` и статусы

| Сценарий | Статус | Недостающее (фаза 3+) |
|---|---|---|
| multi-turn | phase-2, полный pass | — |
| serial-created | phase-2, частичный pass (P3/P4: без abort-сегмента плагина) | serial-created-fixture plugin (inject/cancel), permission presets |
| session-title-after-turn | phase-2, частичный pass (P2: без provider title) | session-title-first-prompt-llm, второй replay-маршрут |
| max-tokens-continue | text-only; вне замороженного корпуса фазы 2 — уже покрыт `dsh-sdk-server/tests/wire_scenario.rs` | — |
| account-provider-signout | blocked-on-phase-3 | account plugin (signout) |
| approval | blocked-on-phase-3 | fixture-write tool, approval flow |
| background-wait-steer | blocked-on-phase-3 | bash, job_output (jobs) |
| bash-tool | blocked-on-phase-3 | bash |
| command-attachments | blocked-on-phase-3 | slash commands, attachment store |
| command-identity | blocked-on-phase-3 | slash commands |
| cua-run-code | blocked-on-phase-3 | cua, cua_run_code (PTC) |
| desktop-context, desktop-ptc-context, desktop-ptc-context-scoped | blocked-on-phase-3 | desktop plugins |
| dynamic-tool-updates | blocked-on-phase-3 | read, dynamic tools (snapshot_ping) |
| goal-rounds | blocked-on-phase-3 | get_goal, update_goal, commands |
| inline-image-prompt | blocked-on-phase-3 | attachment store, image/offload |
| manual-compact | blocked-on-phase-3 | compaction, commands |
| mcp-manager | blocked-on-phase-3 | MCP tools |
| minimal-image-compaction | blocked-on-phase-3 | read_image, compaction |
| permission-switch | blocked-on-phase-3 | commands (permission presets) |
| persistent-tools | blocked-on-phase-3 | bash, str_replace_editor |
| plan-review | blocked-on-phase-3 | exit_plan_mode, plan mode, commands |
| ptc-cancel, ptc-cancel-scoped | blocked-on-phase-3 | run_code, job_list (PTC), cancel |
| ptc-turn, ptc-turn-scoped | blocked-on-phase-3 | run_code, bash (PTC) |
| session-resume | blocked-on-phase-3 | session/resume (отказ D7 порта) |
| session-title-stability | blocked-on-phase-3 | session-title-first-prompt-llm |
| subagent-activation-limit, subagent-continuable, subagent-continuable-inheritance, subagent-dsh-sdk-diagnostic, subagent-dsh-sdk-dynamic-route, subagent-dsh-sdk-empty-route, subagent-fork-in-process, subagent-list-agents, subagent-mixed, subagent-send-message, subagent-spawn-in-process | blocked-on-phase-3 | subagent, subagent_fork, send_message, list_agents, subagent_dsh_sdk |
| system-prompt-in-history | blocked-on-phase-3 | read |
| team-default-enabled | blocked-on-phase-3 | subagent, team_task_create, wait_agent |
| team-session-mode | blocked-on-phase-3 | list_agents, send_message (team) |
| text-turn | blocked-on-phase-3 | slash commands, feedback service |
| tool-error-details, tool-error-details-scoped | blocked-on-phase-3 | bash, run_code (PTC) |
| tool-scheduler-recovery | blocked-on-phase-3 | todo_write |

## Корпус `snapshots/session` и статусы

Все сценарии `snapshots/session` запускаются headless-профилем с полным
составом плагинов и потому целиком blocked-on-phase-3: даже text-only
вариант (`text-turn`) требует slash commands и feedback service, которых нет
в портированном SDK-составе. Группировка по семействам недостающих tools:

| Семейство | Сценарии | Недостающие tools/сервисы |
|---|---|---|
| fs | apply-patch-partial, apply-patch-rejected, apply-patch-update, fs-delete-recreate, fs-edit, fs-glob-sampling, fs-policy-reject, fs-read, fs-read-window, fs-same-mode-empty-justification, fs-weaker-mode, fs-write, fs-write-overwrite, fs-write-overwrite-bounded, working-directory-admission, workspace-dependencies, workspace-edit, worktree, worktree-commit | read, write, edit, apply_patch, glob, worktree plugin |
| bash/shell/sandbox | bash-same-mode-empty-justification, bash-spill, bash-startup-timeout, bash-tool-turn, bash-weaker-mode, both-mode-turn, both-mode-turn-scoped, foreground-confinement-timeout, missing-sandbox-runner, partial-landlock-child-failure, persistent-pwsh-padded-completion, persistent-pwsh-tool-turn, pty-tools-sandbox-backend, pwsh-tool-turn, session-sandbox-root | bash, pwsh/persistent shell, sandbox runner |
| jobs | background-confinement-failure, background-job-admission, background-job-notice | bash, job_output, jobs service |
| PTC | ptc-console-enabled(+scoped), ptc-inspect-image-error(+scoped), ptc-inspect-output(+scoped), ptc-node-read-only(+scoped), ptc-node-workspace(+scoped), ptc-persistent(+scoped), ptc-policy-change, ptc-read-image(+attachment-path)(+scoped), ptc-reset, ptc-scoped-repl, ptc-script-fresh, ptc-script-imports, ptc-script-retained, ptc-timeout, ptc-timeout-fallback, ptc-tool-call-limit(+scoped), ptc-turn(+scoped), ptc-workspace-context(+scoped), ptc-worktree | run_code, PTC runtime |
| computer-use | computer-use-cua-driver-mcp(+ptc)(+scoped), computer-use-cua-driver-native, cua-native(+scoped), cua-posttool-block, cua-ptc(+scoped), cua-run-code(+ptc)(+scoped) | cua, cua_run_code |
| MCP | mcp-empty(+ptc)(+scoped), mcp-oauth-error, mcp-resources(+ptc)(+scoped), mcp-template-error, mcp-tool-loading | MCP tools |
| browser-use | browser-use-chrome-devtools-mcp, browser-use-playwright-mcp, browser-use-stagehand-native | browser-use |
| web | deepseek-fetch, web-fetch, web-fetch-transport-failure, web-search-account-billing, web-search-account-signout, web-search-api-key-billing, web-search-endpoint-guidance, web-search-legacy-endpoint-guidance, web-search-unconfigured | web_fetch, web_search |
| subagent | product-subagent-both, product-subagent-codex, product-subagent-oar, product-subagent-result-diagnostic, subagent-acp-diagnostic, subagent-agent-preset, subagent-archive-lineage, subagent-child-question-rejection, subagent-depth-context-disabled, subagent-depth-two-rejection, subagent-durable-model-selection, subagent-max-tokens-partial, subagent-model-failure, subagent-multi, subagent-no-message-tool, subagent-parallel, subagent-published-run-failure, subagent-spawn-in-process, subagent-structured-parent, subagent-tool-filter | subagent, subagent_fork, send_message, list_agents |
| team | team-direct-inbox, team-historical-records, team-session-mode, team-targets, team-task-diagnostics, team-task-inbox, team-tree-messages | team_task_create, wait_agent, send_message |
| hooks | hook-cc-invalid-matcher, hook-cc-posttool-block, hook-cc-posttool-context, hook-cc-pretool-ask, hook-cc-pretool-deny, hook-cc-promptsubmit-block, hook-cc-promptsubmit-context, hook-cc-stop-continue, hook-codex-invalid-matcher, hook-codex-posttool-block, hook-codex-posttool-context, hook-codex-pretool-block, hook-codex-promptsubmit-block, hook-codex-promptsubmit-context, hook-codex-stop-continue | hook engine |
| todo/timeline | repeat-tool-reminder(+ptc)(+ptc-scoped)(-wait), timeline-follow-chat, timeline-plan, todo-update-reminder, todo-write | todo_write, timeline plugin |
| compaction/model | compaction-output-reserve, compaction-recovery, compaction-summary-headroom, empty-response-retry, empty-response-retry-current, error-finish, model-switch-compaction, model-switch-notice, model-switch-overflow-recovery, packed-chunks | compaction, model switching, provider retry |
| provider adapters | deepseek-all-deferred-tools, deepseek-content-refusal, deepseek-deferred-tools, deepseek-messages-degraded-replay, deepseek-messages-empty-text-history, deepseek-messages-input-history, deepseek-messages-invalid-tool-history, deepseek-messages-replay, deepseek-messages-system-prompt, deepseek-protocol-system-prompt, multimodal-spill-ends, multimodal-spill-middle, pi-ai-conversation-updates, pi-ai-image-limits, pi-ai-malformed-tool-arguments, pi-ai-replay-metadata, provider-cwd | deepseek-messages/pi-ai адаптеры, multimodal spill |
| prompt composition | agent-instructions(+budget)(+budget-chains)(+group-failure), complete-prompt-in-history, in-history-series-start, persona-section-overrides, scoped-section-overrides, source-task-input, system-prompt-in-history | system-prompt composition (AGENTS, personas) |
| read_image | read-image, read-image-attachment-path, read-image-dimension, read-image-gif, read-image-reencode, read-image-text-route | read_image, attachment store |
| tool scheduler | parallel-tool-calls, session-list-tools, tool-call-turn, toolcall-unused-args | tool registry/scheduler |
| session services | persistence-provider-unload, session-query-spill, session-reference-spill | session-query, spill |
| plugin integrations | claude-code-mods, dingtalk-skills, dsh-doc-load, feishu-skills, linear-plugin, notion-plugin, office-authoring-checker, office-progressive-native(+ptc)(+ptc-scoped), office-render-tools(+ptc)(+ptc-scoped), office-skills, office-skills-no-renderer, plugin-manager, plugin-manager-mcp, skill-load, skill-root-isolation, tencent-docs-plugin, tencent-meeting-skills, wecom-skills, windows-acl-skill | skill system, office/feishu/wecom/… plugins |
| misc runtime | advanced-toolchain(+runtime)(+scoped), cordis-inspect-jsdoc, cordis-inspect-liveness, cordis-inspect-timeout, dynamic-tool-prompt-updates, dynamic-tool-updates, headless-auto-review, headless-credentials, lsp-definition, ralph-loop, terminal-panel-tools, text-turn, workflow-confinement, workflow-run | composite profile, cordis inspect, headless profile, lsp, terminal, workflow engine, slash commands + feedback |

## Открытые гейты

- **Фаза 3**: tool-bearing сценарии требуют портирования инструментов
  (bash, fs, PTC, subagent, team, hooks, MCP, web, …) и расширения корпуса;
  статическая таблица `corpus.rs` тогда заменяется разбором `snapshot.yml`.
- **serial-created**: полный parity требует plugin inject/cancel в dsh-loop и
  permission-presets состава; текущий тест фиксирует воспроизводимое подмножество.
- **session-title-after-turn**: требует LLM-провайдера заголовков и второго
  replay-маршрута в `dsh-sdk-server`.
- **session-resume**: требует портирования восстановления сессий (отказ D7).
- Wire-голдены (`notifications.expected.jsonl`/`result.expected.json`) у
  сценариев фазы 2 отсутствуют; если координатор их добавит, notification
  stream и run result следует сверять с ними напрямую через портированный
  `normalizeStdout`, а не по self-consistency.
