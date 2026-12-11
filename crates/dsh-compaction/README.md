# dsh-compaction

Rust-порт стратегий компакции контекста из TypeScript-пакетов
`packages/compaction/compaction-basic` и
`packages/compaction/compaction-tool-result-pruner` (плюс чистые части
`packages/compaction/compaction`) по плану T3.5.

Каждая стратегия — чистая функция над типами `dsh-protocol`: вызывающий код
(интеграция в `dsh-loop`) передаёт текущую поверхность (surface) как
`SurfaceNode` и сам коммитит durable-события. Здесь нет IO, вызовов модели и
мутаций сессии; всё детерминировано, ошибки — typed (`CompactionError`),
неправильная конфигурация отвергается при resolve (fails loud).

## Состав

### config — конфигурация и бюджеты (`compaction-basic/config.ts`)

`BasicCompactionConfig` — невалидированная конфигурация (serde отвергает
неизвестные ключи при парсинге); `resolve_config` проверяет значения и
подставляет дефолты: `thresholdRatio` 0.8, `headroomTokens` 65536,
`retainRatio` 0.16, `maxTokens` = headroom, `compactionRetries` 1,
`maxOverflowRetries` 1, `auto` true. Проверяемые инварианты как в TS:
ratios в (0, 1], `retainRatio`/`retainTokens` взаимоисключающие,
`retainRatio < thresholdRatio`, пара summarizationProvider/Model задаётся
вместе (пустая или непустая пара), дубликаты `modelPolicies` запрещены,
per-model `maxTokens` наследует per-model `headroomTokens`.

`resolve_target_policy` мержит точный provider/model override поверх дефолта;
`resolve_compact_spec` масштабирует политику в конкретные бюджеты модели:
`messageBudget = contextWindow − reservedCompletionTokens`,
`pressureBudget = messageBudget − headroomTokens`,
`threshold = floor(min(window × thresholdRatio, pressureBudget))`,
`retain = retainTokens | floor(messageBudget × retainRatio)`. Ошибки бюджета
(нет message/pressure budget, retain ≥ threshold) — fails loud с точным
ключом цели `provider/model`, аналог `TargetPressureConfigError`.
`needs_compaction(spec, total)` — проверка порога давления.

### measure — цены узлов

`price_nodes`/`total_tokens`/`NodePrice` — поузловая оценка поверхности
фиксированной эвристикой token meter из `dsh-llm` (`estimateMessage`:
ceil(len/4)+4 на текстовый блок + role-overhead). Точный usage провайдера
учитывается на весь вызов, а не на узел, поэтому решения стратегий
единообразно используют эвристику — ту же, что записывается как shadow price
в событиях `compaction/prune` и `compaction/summary`.

### tool_pairing — баланс пар tool-call/result (`compaction/tool-pairing.ts`)

`cut_balance` — чистый fold: assistant открывает по одному вызову на блок
`tool-call`, tool/result закрывает один; выдаёт `N+1` балансов срезов.
Результат без открытого вызова — ошибка `ToolPairing` (corrupt surface).
`balanced_before`/`balanced_after` — чтение конкретного среза. Безопасные
границы заменяемого диапазона — только сбалансированные срезы.

### range — выбор диапазона и его валидация (`compaction-basic/region.ts`)

`select_compactable_range(nodes, prices, retain_tokens)` — выбор следующего
диапазона от первого не-system узла с удержанием оценённого хвоста:
системная голова на позиции 0 защищена, срез хвоста округляется к голове до
сбалансированной границы (не расщепляет пару tool-call/result), `None` когда
безопасно нечего компактить. Цены должны в точности соответствовать текущей
поверхности — иначе ошибка.

`validate_region(nodes, start, end)` — проверка запрошенного диапазона:
обе границы на поверхности, порядок, защищённая системная голова,
сбалансированные срезы по обе стороны.

### prune — обрезка tool-result (`compaction-tool-result-pruner`)

Детерминированная обрезка без вызова модели: текст результата свыше
`thresholdChars` заменяется на `headChars` головы + маркер
`\n\n[... tool result middle pruned ...]\n\n` + `tailChars` хвоста;
не-текстовые блоки (image и т.д.) сохраняют порядок; резка по Unicode code
point (surrogate-пары не расщепляются). Дефолты 8192/4096/1024;
`resolve_prune_config` отвергает нулевой threshold и превышение
head+marker+tail над threshold. `measure_content` считает только text-блоки
(как TS: reasoning не измеряется).

`plan_session_prune(config, nodes)` — план обрезки всех превышающих
результатов поверхности за один проход: `PlannedPrune` (original_seq, call_id,
chars before/after, content, shadowed_token_count по эвристике). Мутацию
делает интегратор: событие `compaction/prune` с shadow price, затем замещающий
`tool/result` с `surfaceOp: replace` и `sourceEventSeqs: [original]`.

### summarize — обрамление summary и вход суммаризатора
(`compaction-basic/summarizer.ts` + replay-input из region.ts)

Константы `COMPACTION_INSTRUCTION` (финальное user-сообщение суммаризатору,
байт-в-байт как в TS), `CHECKPOINT_PREAMBLE`, теги `<compacted-summary>`.
`frame_summary` — обрамление checkpoint-блоков; `summary_text` — безопасная
text-only проекция (image-вывод — ошибка `UNSUPPORTED_CONTENT`-аналог);
`build_summarization_input` — префикс для KV-кэша: системная голова позиции 0
(если непустая), tools заголовка, сообщения shadowed-диапазона в порядке
поверхности; пустые system/developer/assistant записи опускаются (семантика
`deriveMessages`). `checkpoint_tokens`/`validate_shrink` — проверка, что
обрамлённый checkpoint меньше shadowed-контента.

### checkpoint — источник checkpoint-сообщения (`compaction/checkpoint.ts`)

`compact_checkpoint_source(compaction_id, source_command_id)` строит
merge-расширяемый `MessageSource` kind=`compact-checkpoint`;
`is_compact_checkpoint_source` — предикат распознавания при replay.

## API-контракт для интеграции в dsh-loop

Петля владеет surface fold (`SurfaceFold` в `dsh-loop`), хранилищем,
блокировкой compaction и вызовом LLM; crate владеет решениями и текстами.
Типовой поток давления (`compactPressure` в TS):

1. `resolve_config` один раз при загрузке; на маршруте шага —
   `resolve_target_policy(config, provider, model)` и
   `resolve_compact_spec(policy, context_window, reserved_completion_tokens)`.
2. `price_nodes` над узлами surface fold → `total_tokens`;
   `needs_compaction(spec, total)` — ниже порога ничего не делать.
3. (опционально) `plan_session_prune` → коммит пар `compaction/prune` +
   замещающего `tool/result` через `LoopSession::append`; переоценить.
4. `select_compactable_range(nodes, prices, spec.retain_tokens)` →
   `CompactionRange`; `None` — отказ без записи.
5. Коммит `compaction/start`; `build_summarization_input` + вызов LLM с
   `COMPACTION_INSTRUCTION` финальным сообщением и cap `spec.policy.fields.max_tokens`.
6. `summary_text` → проверка `has_summary_text` → `frame_summary` →
   `validate_shrink(shadowed_route_tokens, checkpoint)`.
7. Коммит `compaction/summary` (shadow price = сумма `NodePrice.tokens`),
   замещающее `user/message` с источником `compact_checkpoint_source`,
   `surfaceOp: replace(range.start, range.end)` и
   `sourceEventSeqs = [start, summary, ...shadowed]`; коммит `compaction/end`.

## Тесты

Unit-тесты по модулям (конфигурация, бюджеты, баланс, выбор диапазона,
обрезка, обрамление) портированы с поведенческих кейсов TS-спецификаций.
Golden-тесты на уровне данных:

- `tests/golden_manual_compact.rs` — `fixtures/sdk/manual-compact`:
  выбор диапазона с retain=0 воспроизводит записанный shadowed span 8..11;
  checkpoint-блоки равны `frame_summary(summary)`; протокол
  `sourceEventSeqs = [start, summary, ...shadowed]`; replace-op совпадает с
  `shadowedRange`.
- `tests/golden_minimal_image_compaction.rs` — `fixtures/sdk/minimal-image-compaction`:
  округление среза за пределы открытой tool-пары воспроизводит span 5..6;
  image-tool-result ниже порога не обрезается, при тесном бюджете image-блок
  сохраняется, текст = head+marker+tail.
- Варианты `snapshot_*` читают оригиналы `snapshots/sdk/...` по конвенции
  dsh-snapshot-parity: `DSH_SNAPSHOTS_ROOT` или соседний checkout
  `deepseek-harness`; при отсутствии — skip с сообщением.

## Осознанные упрощения и открытые гейты

- Не перенесены: Cordis-сервисы и listeners (`agent/pre-step`,
  `agent/request-error`, `agent/status`), answered-route проекция,
  суммаризатор на `ctx.llm.stream` (`summarizeWithLlm` и его маршрутизация по
  ответившей модели), транзакция `compactSurfaceRegion` с журналированием
  `compaction/start|summary|end` и ретраями, `compactNow`/`compactRegion`,
  overflow-recovery, image-offload. Это интеграционный слой `dsh-loop`
  (отдельная задача координатора); crate экспортирует для него чистый API.
- `SummarizationInput.messages` — только replay-префикс; финальное
  instruction-сообщение не является durable и поэтому остаётся константой,
  которую интегратор добавляет в запрос dsh-llm.
- `shadowedTokenCount` в golden-фикстурах записан до нормализации
  (плейсхолдеры `{{...}}` заменяют реальные строки), поэтому число сверяется
  как `> 0`, а не побайтово; структурные инварианты проверяются точно.
