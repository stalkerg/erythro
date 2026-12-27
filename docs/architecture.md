# Архитектура `erythro`

## 1. Цель и позиционирование

`erythro` — постоянный фоновый демон-оркестратор и слой семантического контекста для ИИ-агентов, работающих с Rust-проектами.

Проект вдохновлён агентскими свойствами языка **Blood** (`anomalyco/blood`), но переносит их в **обычный Rust** на уровне тулинга, протокола и статического анализа — без нового диалекта языка и без собственного форка `rustc`:

1. **Минимальное время ожидания агента** — спекулятивный запуск проверок в фоне, пока LLM генерирует следующий шаг, плюс быстрый L1 для семантической навигации и ранней обратной связи.
2. **Достоверность важнее скорости** — строгая модель `CheckSpec` и optimistic validation вместо ненадёжных сокращений. Ни одного ложного «зелёного» ответа.
3. **Замкнутый агентский цикл с первого релиза** — проверка кода (`check`/`clippy`), запуск тестов (`tests.run`), семантическая навигация по проекту и зависимостям (`Cargo.lock`), компактный вывод и встроенный skill.
4. **Прозрачность побочных эффектов (P1)** — выводимый best-effort `Effect Footprint` для контекста агента (без ненадёжной связки с авто-кешем тестов).
5. **Измеримый эффект на реальных ИИ-сценариях** — каждое архитектурное решение проверяется бенчмарками Шага 0 и тестами типичных AI-workflow (подробно в [docs/benchmarks-plan.md](./benchmarks-plan.md)).

### Архитектурная граница

`erythro` — это **оркестратор, планировщик и поставщик контекста**, а не новый компилятор и не конкурент `rustc`.

- Мы **не строим** самописную единую Salsa-БД для объединения `rust-analyzer` и внешних процессов `cargo`/`rustc`.
- Мы **не встраиваем** `ra_ap_*` в основной процесс демона в P0 — семантический анализ изолирован в управляемом дочернем процессе на worktree за интерфейсом `SemanticBackend`.
- Мы **не пишем** собственный per-function codegen или линкер. Вместо этого опираемся на штатные инструменты экосистемы (`rust-analyzer`, `cargo`/`rustc`, `clippy`, `cargo-nextest`, `lld`/`mold`, опционально `cranelift`/`wild` после подтверждения замерами). Прогресс upstream Rust (*Incremental Systems Rethought*, `fine-grain-locking`, `shared-object-storage`) интегрируется через политику toolchain и artifact lanes, а не через «сменный компилятор».

---

## 2. Двухслойная архитектура демона

Демон разделён на **тонкий процесс-координатор** (роутинг, планировщик, глобальный бюджет CPU/RAM, жизненный цикл worktree) и **изолированные дочерние процессы** (семантические worker'ы и запуски Cargo/тестов).

```mermaid
flowchart TD
    A[AI Agent / MCP / CLI] -->|stateless pull, query, test| B[erythro daemon coordinator]

    subgraph SemanticLayer["Слой 1: SemanticBackend (отдельный процесс на worktree)"]
        RA[Приватный rust-analyzer LSP\nчерез rustup toolchain worktree]
        NAV[overview, outline, search_api,\nreferences, implementations, expand_macro]
        L1D[Локальные L1-диагностики\nprovisional]
        HIR[P1 опционально: отдельный\nHIR worker для Effect Footprint]
        RA --> NAV
        RA --> L1D
    end

    subgraph OrchestrationLayer["Слой 2: Оркестратор задач и артефактов"]
        FS[fs-sync barrier +\ncoalesce debounce + watcher]
        SCH[Планировщик: JobKey / CheckSpec\nArtifactLane / глобальный CPU-бюджет]
        BD[ProjectLoad -> BuildData\nbuild.rs / proc-macros]
        L2[L2: cargo check / clippy --locked\noptimistic validation]
        L3[L3: nextest / cargo test\nP0: базовый прогон, P1: 2-этапный отбор]
        L4[L4 P2: miri / sanitizers /\ncargo-mutants / harnesses]
        FS --> SCH
        SCH --> BD
        SCH --> L2
        SCH --> L3
        SCH --> L4
    end

    B --> SemanticLayer
    B --> OrchestrationLayer
    BD -->|SemanticReady / Degraded| RA
    L2 -->|authoritative diagnostics @ rev| B
    L3 -->|structured test results @ rev| B
    NAV -->|компактный контекст| B
```

### Слой 1: `SemanticBackend` (изолированный процесс на worktree)

- **В P0:** приватный дочерний процесс `rust-analyzer` (LSP over stdio), запускаемый через toolchain конкретного worktree (`rustup` / `rust-toolchain.toml`).
  - Не используем `lspmux` (буферы редактора пользователя и состояние диска для агента могут расходиться).
  - Не используем константный `result_id = "rust-analyzer"` из `textDocument/diagnostic` в качестве ревизии; L1 через LSP даёт **диагностику конкретных файлов** и **ленивые запросы навигации**, а не «весь актуальный workspace после каждой правки».
  - Idle-таймаут завершает дочерний процесс целиком → ОС гарантированно возвращает 100% RSS (решает проблему гигабайтной фрагментации `RootDatabase`), а падение одного worktree не роняет демон.
- **Конфликт bootstrap с Cargo:** даже с `checkOnSave = false` `rust-analyzer` запускает Cargo для metadata, `build.rs` и сборки proc-macro dylibs (`--compile-time-deps` / `RUSTC_WRAPPER`). Поэтому в графе задач есть явная вершина `ProjectLoad → BuildData → SemanticReady | Degraded`, участвующая в общем бюджете ресурсов и блокировок. При несовместимости ABI `proc-macro-srv` worktree переводится в явный статус `degraded` без каскада ложных ошибок.
- **В P1 (если понадобится прямой доступ к HIR для `Effect Footprint`):** отдельный управляемый `ra_ap_*` worker-процесс (современный `ra_ap_ide_db` поверх `salsa`, без устаревшего `ra_ap_salsa`), никогда не в основном процессе демона и **никогда не две семантические базы одновременно** для одного worktree. Решение о переходе на embedded worker принимается по итогам A/B-замера Шага 0.

### Слой 2: Оркестратор задач, `CheckSpec` и `ArtifactLane`

Идентичность результата и физическое размещение артефактов строго разделены:

```text
CheckSpec = {
  command,                // check | clippy | test | doctest
  cwd, manifest_path,
  packages, target_kinds, // --lib / --bins / --tests / --all-targets
  target_triple,          // явный --target <triple> != отсутствие --target (влияет на host RUSTFLAGS)
  profile, features, default_features,
  toolchain_identity,     // разрешённые пути rustc/cargo/clippy, commit hash, host, sysroot (не строка "stable")
  compiler_flags,         // RUSTFLAGS / extra args после -- / clippy config
  wrappers, config_digest,
  environment_digest,     // снимок значимого env из клиентской сессии
  lockfile_mode           // по умолчанию --locked в фоне
}

JobKey       = (worktree_id, source_generation, check_spec_hash)
ArtifactLane = (worktree_id, toolchain_identity, purpose)
```

Ключевые правила корректности L2:

1. **Никакой ложной дедупликации `check` через `clippy`.** `cargo clippy --all-targets` не является надмножеством `cargo check` (из-за `--cfg clippy` и унификации features с `dev-dependencies` в Cargo resolver v2). В P0 объединяются только **идентичные** `CheckSpec`. Clippy может быть выбранной пользователем политикой проверки, но демон не выдаёт результат одного `CheckSpec` за другой.
2. **Optimistic validation вместо иллюзии snapshot isolation.** Внешний `cargo` не читает атомарный снимок ФС: если файлы меняются в процессе сборки, возможен смешанный результат. Поэтому демон:
   - фиксирует поколения всех наблюдаемых входов на старте запуска;
   - при любом пересекающемся изменении помечает запуск `superseded`;
   - перед публикацией перепроверяет входы и **никогда** не присваивает старому/смешанному результату новый `revision_id`.
3. **Актуальная изоляция Cargo без взрыва диска.** Учитываются все механизмы блокировок и каталогов Cargo: `.cargo-build-lock`, `.cargo-artifact-lock`, `CARGO_TARGET_DIR` и `CARGO_BUILD_BUILD_DIR` (`build.build-dir`). Поскольку Cargo сам разделяет артефакты `clippy` и `check` через хэш `RUSTC_WORKSPACE_WRAPPER`:
   - стартовая политика — **один долговечный L2-lane на `(worktree, toolchain)`** (последовательные `check` и `clippy`), не трогая пользовательский `target/`;
   - отдельный L3-lane создаётся только при отличающихся backend/flags (например, `cranelift` или instrumentation);
   - фоновый L2 всегда работает с `--locked` (без тихой мутации `Cargo.lock` и зацикливания watcher); при устаревшем lockfile возвращается явный статус `lockfile_out_of_date`;
   - общие `$CARGO_HOME` package/index locks не считаются устранёнными и учитываются в планировщике.
4. **Anti-starvation при отмене:** на каждый lane максимум **одна выполняющаяся и одна последняя ожидающая** задача; при отмене убивается всё дерево процессов Cargo/`rustc` с ожиданием освобождения ресурсов; явный запрос `diagnostics.get` имеет приоритет над спекулятивным фоном. Ошибка `build.rs`, отмена или обрыв JSON-потока никогда не превращаются в пустой «зелёный» результат.

---

## 3. Четырёхуровневый конвейер проверок

| Уровень | Механизм | Роль и достоверность | Инженерный бюджет на прогретом состоянии *(гипотеза для Шага 0)* | Приоритет |
|---|---|---|---|---|
| **L1** | Приватный `rust-analyzer` LSP | Навигация (`overview`, `outline`, `search_api`, `references`, `implementations`, `expand_macro`) и быстрые локальные диагностики (`provisional: true`) | Синтаксис файла: 10–50 мс; локальная семантика: 50–200 мс; сигнатуры/трейты/макросы: 200 мс – несколько с | P0 |
| **L2** | Фоновый `cargo check` / `clippy --message-format=json --locked` | Авторитетный borrow checker, типы, макросы, clippy (`authoritative: true`) | `L2-fast` (листовой пакет): 0.2–2 с; `L2-workspace` (базовый крейт + потребители): секунды, хвост в десятки с | P0 |
| **L3** | `cargo-nextest` + `cargo test --doc` (P1: 2-этапный отбор; `cranelift`/`mold`/`wild` только по итогам Шага 0) | P0: быстрый структурированный запуск по фильтру/пакету; P1: `L3-fast` (affected) + обязательный `L3-full` | 0.5–5 с для малого warm-сценария (проверяется на критическом пути в Шаге 0) | P0 (база) / P1 (отбор) |
| **L4** | Zero-harness (`miri`, `ASan`/`TSan`, `cargo-mutants`) + harness-based (`proptest`, `loom`, `kani`) | Глубокая проверка `unsafe`/UB, качества агентских тестов, инвариантов и конкурентности | Секунды–минуты, точечный запуск по запросу | P2 |

**Политика конфликтов L1 vs L2:**
- `diagnostics.get` по умолчанию запрашивает **авторитетный `L2`** (`min_level = "L2"`) с разумным `wait_ms`.
- Если возвращён только `L1` (явный запрос `min_level = "L1"` или таймаут ожидания L2), ответ обязан содержать `authoritative: false` (и для type/trait-ошибок `provisional: true`), чтобы агент не ломал валидный код из-за расхождений `rust-analyzer` с `rustc`.
- `cargo check -p core` **не проверяет потребителей** `core`: в ответе всегда явно возвращается `scope` и `completeness` (`partial_package` vs `workspace`).

---

## 4. Перенос свойств Blood в Rust (без ложных гарантий)

### 4.1. Семантический контекст и индекс зависимостей (P0 — высокий ROI)

Вместо чтения десятков файлов и галлюцинаций по версиям крейтов агент получает компактный доступ к API проекта **и внешних зависимостей точной версии из `Cargo.lock`**:
- `workspace.overview` — граф крейтов, targets, features, toolchain.
- `context.outline` — компактный скелет модуля/крейта (сигнатуры и doc-комментарии).
- `context.search_api` — поиск символов в workspace и зависимостях.
- `context.references` и `context.implementations` — реальные `file:line` call sites и реализации трейтов (не только счётчики).
- `context.expand_macro` — раскрытие proc-макросов и `#[derive]` в точке (аналог прозрачности макросов в Blood).

### 4.2. Выводимый `Effect Footprint` (P1 — строго для контекста, НЕ для кеша тестов)

Демон строит best-effort профиль побочных эффектов для навигации и ревью агентом, **не пытаясь использовать его как доказательство герметичности тестов**:
- **Граница обхода:** анализ тел выполняется **строго внутри workspace-крейтов**; на границах `std` и внешних крейтов используется настраиваемая таблица аннотаций (никакого спуска в тела зависимостей в HIR — иначе разрушаются бюджеты RAM и L1).
- **Два ортогональных класса тегов:**
  - *внешние/средовые эффекты:* `fs`, `net`, `env`, `clock`, `process`, `ffi`, `global_state`, `rand`, `spawn`, `stdio`;
  - *локальные маркеры аудита:* `direct_unsafe` (только явные `unsafe`-блоки в workspace/недоверенных крейтах, без транзитивного взрыва через `std`). Тег `panic` исключён как шумный — эту задачу решает `clippy`.
- **Честные флаги неполноты:** вместо бинарного `exact`/`unknown` возвращаются конкретные причины неполноты (`exact_within_workspace`, `generic_param`, `dynamic_dispatch`, `unlisted_dep`, `drop_not_tracked`).

### 4.3. Умный L3: двухэтапный отбор тестов (P1) и честный статус кеширования

Отбор тестов и кеширование результатов разделены как независимые механизмы с разными требованиями корректности:

1. **Двухэтапный отбор (`L3-fast`, оптимистичный эвристический режим):**
   - *Этап 1 (до сборки):* выбор затронутых Cargo packages/targets (`-p`, `--lib`, `--test`, `--bin`) с контролем унификации features — это единственный этап, реально экономящий компиляцию и линковку.
   - *Этап 2 (после сборки):* выбор конкретных тестов внутри собранных бинарников через `nextest -E`.
   - *Гибридный impact-граф (если окупится в Шаге 0):* **объединение** (не пересечение!) статического графа и опциональной per-test coverage map (в Шаге 0 сравниваем с `cargo-affected`). Поскольку `rustc_codegen_cranelift` несовместим с `-C instrument-coverage` (фатальная ошибка в бэкенде), сбор coverage всегда живёт в отдельном LLVM-контуре; карта версионируется по ревизии и при устаревании/аварии процесса расширяет выборку до target/пакета/workspace.
   - В ответе `tests.run` всегда явно возвращаются `selection_reason`, `coverage_revision`, `backend`, `fallback_reason`, `complete`; статус `skipped_unaffected` никогда не выдаётся за подтверждённый прогон.
2. **Эталонный `L3-full`:** штатный прогон проекта на родном toolchain без пропусков по impact-map и без result cache, плюс отдельный прогон doctests (`cargo test --doc`, так как `nextest` их не запускает).
3. **Кеширование результатов тестов (отложено из обязательного P1 в R&D / opt-in):**
   - Не строится на HIR `Effect Footprint` (не закрывает `include_bytes!`, `build.rs`/`OUT_DIR`, `Cargo.lock`, `OnceLock`, `HashMap`, фикстуры и расхождения runner'ов `libtest` vs `nextest`).
   - Рассматривается только если Шаг 0 покажет существенную долю времени исполнения чистых тестов — через явный opt-in с ключом по digest бинаря + runtime inputs, либо через OS-уровень герметичности на per-test процессах `nextest` (Landlock/seccomp/namespaces + аудит открытых файлов и env).
4. **Ускорители сборки L3:** базовый ориентир — штатный LLVM + LLD (дефолт Rust 1.90+ на Linux x86_64) или `mold`. `cranelift` (nightly, ограничения по unwinding/SIMD/intrinsics) и `wild` (инкрементальная линковка пока не реализована) включаются только опционально, если подтвердят чистый выигрыш end-to-end и отсутствие расхождений в Шаге 0.

### 4.4. Обогащение ошибок borrow checker и async (P1)

Спаны заимствований, move и `suggested_replacement` берутся напрямую из `rustc --message-format=json` (L2). Семантический слой L1 добавляет то, чего `rustc` не показывает в одном экране:
- определения затронутых `struct`/`enum` и их полей (видно возможность split-borrow и причины `!Copy`/`!Clone`/`!Send`);
- сигнатуры конфликтующих методов (`&self` vs `&mut self`);
- конкретные точки `.await` для async-ошибок (`future cannot be sent between threads safely`, `E0597` в `tokio::spawn`);
- `callers_count` / blast radius, если исправление требует сменить сигнатуру функции.

### 4.5. Глубокая верификация L4 (P2)

L4 делится на два класса с разными контрактами:
- **Zero-harness (по существующим `#[test]` и изменённым функциям):**
  - `verify.miri` — автоматический отбор тестов без FFI (под nightly);
  - `verify.sanitizer` (`ASan`/`TSan`) — проверка памяти/гонок там, где `miri` падает на FFI;
  - `verify.mutants` (`cargo-mutants` по изменённым функциям) — проверка того, что написанные агентом тесты реально ловят поломки.
- **Harness-based (обнаружение и точечный запуск существующих харнесов):** `verify.harness` для `proptest`, `loom` (`#[cfg(loom)]`), `kani` (`#[kani::proof]`) с возвратом минимального контрпримера / seed.

---

## 5. Модель взаимодействия для ИИ-агентов

Реальные агенты (Claude Code, Codex, OpenCode, Antigravity, T3 Code) редактируют файлы своими встроенными инструментами (`edit_file`, `apply_patch`, shell), а не через транзакции стороннего MCP, и работают пошагово (turn-based).

1. **Никаких `edit.batch_begin`/`edit.batch_commit` и обязательного stateful `workspace.open`.**
   - Все запросы принимают опциональный `root`/`path` (или резолвят через MCP `roots` / `cwd`) с ленивым авто-открытием workspace — устойчиво к компактизации контекста агента.
2. **Каузальная согласованность через `fs-sync barrier`.**
   - Перед каждым pull-вызовом (`diagnostics.get`, `tests.run`, `context.*`) демон синхронно дренирует очередь watcher и проверяет stat/mtime/size/hash dirty-файлов (или явно переданных `touched_paths`). Это полностью исключает гонку, когда агент только что отредактировал файл и получил устаревший «зелёный» кеш.
   - Для защиты от шторма внешних правок (`git checkout`, `cargo fmt`) работает короткий coalesce-debounce (200–400 мс) с проверкой отсутствия `.git/index.lock`. Явный pull-вызов немедленно прерывает debounce.
3. **Спекулятивный фон + синхронный pull.**
   - Как только watcher/barrier фиксирует изменение, демон запускает L2 в фоне, пока LLM формирует следующий шаг. На следующем ходе `diagnostics.get` забирает уже готовый (или почти готовый) результат.
4. **Два интерфейса поверх одного ядра:**
   - **Компактный MCP-фасад:** 4–5 самоочевидных stateless-инструментов (`rust_workspace`, `rust_check`, `rust_test`, `rust_context`, `rust_logs`), а не россыпь из 10+ низкоуровневых RPC.
   - **Автостартующий CLI (`erythro check`, `erythro test`, `erythro context ...`):** прозрачно поднимает демон и выдаёт компактный вывод для агентов в чистом shell.
   - **Agent skill с таблицей маршрутизации:** чётко задаёт, что идёт через `erythro` (`check`, `clippy`, `test`, навигация по символам/имплам/зависимостям), что остаётся в bash (`cargo fmt`, `cargo add`, `cargo run`, `git`, `xtask`), и правило фоллбэка при `daemon_unavailable`.

---

## 6. Мульти-ворктри, окружение, безопасность и ресурсы

- **Один тонкий демон на пользователя** (`$XDG_RUNTIME_DIR/erythro.sock`), обслуживающий несколько workspace/worktree.
- **Проброс клиентского окружения (`env`):** при вызове CLI/MCP клиент передаёт снимок значимого окружения сессии (`nix develop`, `direnv`, `DATABASE_URL`, `SQLX_OFFLINE`, `PKG_CONFIG_PATH`, `OPENSSL_DIR`, `PROTOC`, `LIBCLANG_PATH`, `CC`/`CXX`, `RUSTFLAGS`, `CARGO_NET_OFFLINE`, `RUSTUP_TOOLCHAIN`). Окружение входит в `CheckSpec.environment_digest`.
- **Явное доверие workspace (Trust Model):** до явного подтверждения/доверия корню проекта демон не запускает автоматически `build.rs` и proc-macros в фоне.
- **Глобальный бюджет ресурсов:**
  - глобальный бюджет ядер CPU (общий jobserver или динамический `CARGO_BUILD_JOBS`), а не просто лимит числа задач;
  - измерение и ограничение суммарного **PSS** всего дерева процессов (`rust-analyzer`, `proc-macro-srv`, `cargo`, `rustc`), лимит активных семантических worker'ов и idle-уничтожение процессов;
  - размещение `erythro` artifact lanes на дисковой ФС (не в tmpfs `/tmp`), минимизация числа каталогов `target/`, очистка неактивных каталогов целиком по lease-механизму (без вмешательства во внутренние fingerprints Cargo);
  - `sccache` не рассматривается как основа кеширования L2 (он не кеширует `CARGO_INCREMENTAL=1` и metadata-only проверки); при желании используется только опционально для холодных внешних зависимостей.
- **Полная инвалидация `build.rs` и proc-macros:** демон читает структурированный поток Cargo JSON (`compiler-artifact`, `build-script-executed`, `compiler-message`, `build-finished`), отслеживая `rerun-if-changed` (включая пути вне workspace), `rerun-if-env-changed`, path-зависимости, `.proto`/SQL/C-заголовки, `include!`/`include_bytes!` и смену toolchain.

---

## 7. Черновик контракта протокола

Внутренний JSON-RPC протокол демона (поверх него строится компактный MCP-фасад из 4–5 инструментов и CLI):

- `workspace.overview { root? } -> { worktree_id, revision_id, toolchain_identity, semantic_state: "loading"|"ready"|"degraded", crates, targets, features }`
- `workspace.status { root? } -> { revision_id, semantic_state, active_jobs, lane_states, total_pss_mb, disk_mb }`
- `diagnostics.get { root?, touched_paths?, command?: "check"|"clippy", scope?, features?, all_targets?, target_triple?, min_level?: "L2"|"L1", wait_ms?, severity?, limit?, diff_from_revision?, force_refresh? } -> { check_spec_id, requested_revision, current_revision, scope, completeness, source, authoritative, status: "ok"|"superseded"|"build_error"|"lockfile_out_of_date"|"timeout", summary, diagnostics: [{ file, span, code, severity, message, provisional?, suggested_fixes?, related_spans?, semantic_context? }], build_error? }`
- `build.logs { root?, job_id?, tail_lines? } -> { job_id, exit_code, stderr_tail, stdout_tail }`
- `tests.run { root?, touched_paths?, mode?: "filter"|"crate"|"workspace"|"affected", filter?, packages?, include_doctests?, features?, timeout_ms? } -> { revision_id, check_spec_id, backend, complete, selection_reason?, coverage_revision?, fallback_reason?, summary, tests: [{ binary_id, name, status: "passed"|"failed"|"timed_out"|"skipped_unaffected", duration_ms, failure_tail? }] }`
- `context.outline { root?, path_or_crate } -> { revision_id, items }`
- `context.search_api { root?, query, include_deps?, limit? } -> { revision_id, matches }`
- `context.symbol { root?, symbol_or_pos } -> { revision_id, signature, docs, definition_span, callers_count }`
- `context.references { root?, symbol_or_pos, limit? } -> { revision_id, locations }`
- `context.implementations { root?, symbol_or_pos, limit? } -> { revision_id, impls }`
- `context.expand_macro { root?, file, pos } -> { revision_id, expanded }`
- `job.cancel { root?, job_id? } -> { cancelled }`
- *(P1)* `effects.inspect { root?, target } -> { revision_id, completeness_flags, effects, direct_unsafe, sources }`
- *(P2)* `verify.run { root?, kind: "miri"|"sanitizer"|"mutants"|"harness", target, options? } -> { revision_id, status, counterexample? }`

---

## 8. Дорожная карта и критерии приёмки

### Шаг 0 — Бенчмарки, эксперименты и тесты AI-workflow (до старта P0)
Полная программа замеров, критерии отказа от гипотез и спецификация тестов типичных ИИ-сценариев вынесены в [docs/benchmarks-plan.md](./benchmarks-plan.md).

**Ключевой критерий допуска к P0:** ноль ложных «зелёных» результатов на проверках смены ревизии, `cfg(test)`, `cfg(clippy)`, смены features, toolchain и падений `build.rs`.

### P0 — Замкнутый MVP («Быстрый и достоверный агентский цикл»)
- Тонкий user-level демон-координатор: автостарт, per-worktree изоляция, проброс `env`, trust-модель, глобальный CPU-бюджет, PSS/диск-мониторинг.
- `SemanticBackend` на приватном дочернем `rust-analyzer` (LSP): `workspace.overview`, `context.outline`, `context.search_api`, `context.symbol`, `context.references`, `context.implementations`, `context.expand_macro`, локальные L1-диагностики (`provisional`), idle-выгрузка процесса.
- Спекулятивный L2-оркестратор (`cargo check`/`clippy --message-format=json --locked`): `fs-sync barrier`, optimistic validation, `CheckSpec`/`ArtifactLane`, отмена дерева процессов, diff диагностик, `build.logs`.
- Базовый `tests.run` поверх `cargo-nextest` и `cargo test --doc` (фильтры, таймауты, компактный вывод падений — без coverage impact-map и кеша).
- Компактный MCP-фасад + автостартующий CLI + agent skill с таблицей маршрутизации.
- Автоматизированный **deterministic replay harness** типичных ИИ-workflow (WF-1…WF-6 из [docs/benchmarks-plan.md](./benchmarks-plan.md)) для регрессионного контроля ускорения.

### P1 — «Умный L3 и свойства Blood для контекста»
- Двухэтапный отбор тестов: ранний выбор Cargo targets (`-p`/`--lib`/`--test`) + `nextest -E`.
- Подключение per-test coverage map (сравнение с `cargo-affected`) и/или `cranelift`/`mold`/`wild` — **только если прошли критерии окупаемости и корректности в Шаге 0**.
- Выводимый `Effect Footprint` строго в пределах workspace + аннотации на границах крейтов (при необходимости через отдельный HIR-worker).
- Обогащение borrow-check и async (`!Send`) диагностик контекстом из L1.
- Живой A/B-прогон AI-workflow (Control `bash+cargo` vs Treatment `erythro`).

### P2 — «Глубокая верификация L4 и R&D»
- L4: `verify.miri`, `verify.sanitizer`, `verify.mutants` (`cargo-mutants`) и `verify.harness` (`proptest`, `loom`, `kani`).
- Экспериментальный герметичный кеш тестов (opt-in по digest бинаря или OS-песочница поверх per-test процессов `nextest`), если подтвердится экономика.
- Адаптация политик `ArtifactLane` под upstream Rust (*Incremental Systems Rethought*, `fine-grain-locking`, `shared-object-storage`) и отслеживание зрелости `rustd`.
