# RSCode agent instructions

RSCode is a Rust/GPUI port of VS Code 1.151.0 (README.md). Upstream VS Code is a checkout in `upstream/` (`VSCODE_SRC`), never edited: the upstream changes the port needs are `port/patches/*.patch` and `port/product.json`.

The owner's message wins over this file. This file wins over a skill, a document and a comment in the code: where two of them disagree, follow the higher one and name the disagreement in the report.

Three ways to lose work or leak it:

- Never edit `upstream/`. A change the port needs there is a file in `port/patches`.
- Never touch another session's worktree (`git worktree list`), and never push to `main` unless the owner asked for it.
- The repository is public: no credentials, personal data, host names or internal links in code, commits, pull requests or docs. Name a secret by its variable, never by its value.

The port's state, about 1 MB: search it with `rg`, never read it whole.

- The ledger, the one source of truth. `port/ledger.md`, the open work: decisions, milestones with their "done when" checks and status; `port/ledger/done.md` the closed work. `port/ledger/units/<area>.md`, the Units table: one row per upstream unit with its milestone, status, open gaps and the narrowest check that proves it (`rg -n '^\| workbench/contrib/scm ' port/ledger/units`). A gap leaves its cell and an item turns `done` and moves to `done.md` in the commit that closes it; `bun port/tools/ledger/ledger-check.ts` checks the tables agree. A row that tracks a GitHub issue names it as `rscode#N`; `bun port/tools/ledger/ledger-issues.ts` lists where the rows and the issues disagree.
- `port/notes.md`: decisions, traps and findings per milestone, reached from the ledger rows (`rg -n '^## ' port/notes.md` lists its sections).

How the code is built, read before the first edit in an area:

- `ARCHITECTURE.md`: the crates, the processes, the path of a key and of a frame, the invariants. Read it before a change that crosses a module or adds one.
- `docs/README.md`: the table from the code a change touches to the area document to read, the table of shared helpers to reuse before adding one, and the libraries that differ from the stock ones.
- `docs/recipes.md`: the steps to start a task, close a gap, add a command, answer a host call, cover every surface and ship.
- `GLOSSARY.md`: the port's own words (unit, gap, verified, lane, gate). Use them as defined, in reports, commits and test names.
- `docs/memory-safety.md`: read before a change to `unsafe` code, FFI, a raw pointer or a `Send`/`Sync` impl.
- `docs/performance.md`: read before a change to a `render`, `key_context`, a list row, tokenization or startup.

Rules:

- Port 1:1: match upstream 1.151.0's behavior, look and tests, citing the upstream file. A difference is a decision in `port/notes.md` or a ledger row that is not `verified`.
- Use `port/tools/infra/studio '<cmd>'` for builds and tests when you have SSH access to the Studio. Without access or if the Studio is unreachable, build locally and run non-GUI tests directly (see [Testing](docs/testing.md)). Run GUI tools on the Studio with `port/tools/infra/studio --lane '<cmd>'`.
- Run tests with `port/tools/checks/cargo-test [-p <crate>] <filter>`, and every other cargo command as `cargo gc <cmd>` (bounds `native/target`): only failures and summaries, and a filter that matches nothing fails.
- Markdown: one paragraph per source line, no hard wrapping.
- Whenever you update `README.md`, check that all information on rscode.app (`site/`) is current, including coverage, benchmarks, versions, supported platforms and download links. Update any stale information in the same change.
- UI labels use title-style capitalization, as upstream's.
- Remove temporary files and scripts made while working.
- Release channel by tag: a version or tag ending in `-insider` (`v1.148.0.1-insider`) is a pre-release, published as a GitHub pre-release; one without it (`v1.148.0.1`) is latest (stable), published as GitHub's latest release.
- Release notes follow [1.151.0.3](https://github.com/rokartur/rscode/releases/tag/v1.151.0.3), [the template](.github/RELEASE_TEMPLATE.md) and [the release checklist](docs/packaging.md#release-notes). Lead with the most important upgrade, especially changes to signing or security. Include verification instructions, highlights, direct downloads by platform and architecture, SHA-256 checksums and a full changelog grouped by topic with links to every PR and direct commit since the previous published release. Keep the comparison link alongside the in-page changelog.
- Benchmarks by release, from the release after 1.150.0.1: each release's GitHub notes carry the `port/tools/perf/bench` table of that build against VS Code, Zed, Winc and Wu, with the commit, the date and the machine load; the README's Benchmark section holds no numbers, only a link to the notes of the latest release (`https://github.com/rokartur/rscode/releases/latest`). `port/results/project/benchmark.md` keeps the raw samples.
- `unsafe` only in `app` and `exthost`, each block under a `// SAFETY:` comment that names the fact it relies on, its file a row of the inventory in `docs/memory-safety.md`. The check: `cargo gc clippy --workspace --all-targets --locked -- -D warnings`.
- Speed and memory are the product: the goal is the fastest editor there is, ahead of Zed on every benchmark and lowest in RAM, with every VS Code feature (`docs/performance.md`). Every change picks the design that costs the least time and memory; one that makes a measured number worse names it and why in the report.
- No I/O and no work in proportion to the whole document or tree on the main thread in a hot path. A change to a hot path reports the numbers of its gate (`docs/performance.md`) from before and after.
- Before writing a piece that is new to the project from scratch, read how 2 or 3 open-source projects do it, and name them with the choice in `port/notes.md`.
- Documents cite code as a path plus a symbol, never a line number. After a rename, a move or a deleted symbol: `bun port/tools/ci/docs-check.ts`.

## Orchestration

The lead in the owner's thread is always the [director](.agents/profiles/director.md). Handle simple local tasks and direct commands yourself unless the owner requests the team. For issue batches, plans, implementation, investigations, audits, independent reviews, security-sensitive changes, named roles or resuming team work, follow [`$rscode-team`](.agents/skills/rscode-team/SKILL.md) and delegate the roles the task needs. See the [team guide](.agents/README.md) for examples.

Only the director assigns work, requests corrections and accepts results. Each worker follows its brief and profile, reports directly to the director and never delegates. “Bez agentów” keeps all work in the current thread.

## Agent skills

### Issue tracker

GitHub Issues in `rokartur/rscode` via `gh`. See `docs/agents/issue-tracker.md`.

### Pull requests

Open every pull request through `.agents/skills/pr/SKILL.md`, the repo's own `pr` skill. It replaces the global one here, because it adds the `rscode` remote and the labels the review bot leaves to a person. It asks `rokartur-review` for review only when the user asks.

### Triage labels

Role labels: `needs-triage`, `needs more info`, `ready-for-agent`, `ready-for-human`, `wontfix`. The strings the skills use are in `docs/agents/triage-labels.md`.

An issue that shows on some platforms only gets `platform:linux`, `platform:macos` or `platform:windows`, one per platform. An issue on every platform, including one filed as All/Cross-platform, gets none. `.github/workflows/issue-labels.yml` sets these from the bug report's Platform field, and sets the `area:*` label from its Area field (none when the answer is Unsure). The same workflow adds `bug` or `feat` and `needs-triage` when an issue is opened with a form's text outside the web form.

`platform:linux`, `platform:macos` and `platform:windows` are the platform labels, and `area:performance` is the performance label. The bare names `linux`, `macos`, `windows` and `performance` are outside this taxonomy. The review bot may still add those bare names to a pull request from its file names (`.agents/skills/pr/SKILL.md`). That is the bot's label, not this taxonomy.

Layer labels, from the tree the change edits: `layer:native` (`native`), `layer:port` (`port`), `layer:infra` (`.github`, `nix`, `site`, `flake.nix`, `flake.lock`).

Signal labels, set by a person or an agent, not by path: `risk:high` when the change touches `unsafe`, the extension-host protocol, updates, signing, or a hot path in `docs/performance.md`; `needs-repro` when a bug has no minimal reproduction and no clear expected behavior.

`.github/workflows/labeler.yml` adds `layer:*` and the high-confidence `area:*` labels on a pull request, including a pull request from a fork. It reads `.github/labeler.yml` from the base branch and does not check out the pull request. `area:ai` and `area:remote` have no path rule: those parts are removed (`port/notes.md`, Copilot Chat).

#### Area-to-codebase map

The nineteen `area:*` labels, the directories to open, and the first command to run. Paths match `native/Cargo.toml` and the files under `native/crates`. Commands match `docs/testing.md` and `.github/workflows/ci.yml`: `port/tools/checks/cargo-test` fails when the filter matches nothing, and a GUI command runs as `port/tools/infra/studio --lane '<command>'`. A change that also edits a ledger row runs `bun port/tools/ledger/ledger-check.ts`. A change to a document runs `bun port/tools/ci/docs-check.ts`. The file-level rules are `.github/labeler.yml`.

| Label | Meaning | Code | Verify |
|---|---|---|---|
| `area:editor` | Code editor, diff and merge editors, minimap, decorations | `native/crates/app/src/editor.rs`, `native/crates/app/src/editor`, `native/crates/app/src/workbench/editor_view.rs`, `native/crates/diff`, `docs/editor.md` | `port/tools/checks/cargo-test -p app editor::` and `port/tools/checks/cargo-test -p diff` |
| `area:workbench` | Tabs, editor groups, side bar, activity bar, menus, title bar, themes | `native/crates/app/src/workbench/layout.rs`, `native/crates/app/src/workbench/part_view.rs`, `native/crates/app/src/workbench/editor_groups.rs`, `native/crates/app/src/editor_grid.rs`, `native/crates/app/src/menus.rs`, `native/crates/app/src/theme.rs`, `docs/workbench.md` | `port/tools/checks/cargo-test -p app workbench::layout` |
| `area:extensions` | Extensions view, marketplace, extension host, extension API | `native/crates/exthost`, `native/crates/app/src/extensions_model.rs`, `native/crates/app/src/host_sync.rs`, `port/patches`, `port/tools/extensions`, `docs/extension-host.md`, `docs/extensions.md` | `port/tools/checks/cargo-test -p exthost`. The API suite is `port/tools/extensions/api-tests` on a GUI lane |
| `area:webviews` | Webviews and webview panels or views | `native/crates/app/src/webview.rs`, `native/crates/app/src/webview`, `docs/webviews.md` | `port/tools/checks/cargo-test -p app webview::` |
| `area:window-platform` | Native window and OS integration | `native/crates/app/src/win32.rs`, `native/crates/app/src/x11.rs`, `native/crates/app/src/dialog.rs`, `native/crates/app/src/launch.rs`, `native/crates/app/src/windows_state.rs`, `docs/platform.md` | `port/tools/checks/cargo-test -p app dialog::` |
| `area:performance` | CPU or memory that is not one feature | `native/crates/app/src/perf.rs`, `native/crates/app/src/workbench/scroll_frame_time.rs`, `port/tools/perf`, `port/budgets.json`, `docs/performance.md` | `port/tools/checks/cargo-test -p app scroll_frame_time`. A whole-app run is `port/tools/perf/bench` |
| `area:workspace-files` | Files, folders, watching, session restore, CLI | `native/crates/files`, `native/crates/app/src/explorer.rs`, `native/crates/app/src/backups.rs`, `native/crates/app/src/file_dialog.rs`, `docs/files-and-search.md` | `port/tools/checks/cargo-test -p files` and `port/tools/checks/cargo-test -p app explorer::` |
| `area:terminal` | Integrated terminal, PTY, terminal input | `native/crates/app/src/terminal.rs`, `native/crates/app/src/terminal`, `native/crates/ghostty_vt`, `native/crates/app/src/workbench/terminal_view.rs`, `docs/terminal.md` | `port/tools/checks/cargo-test -p app terminal::` and `port/tools/checks/cargo-test -p ghostty_vt` |
| `area:localization` | Display language, translations, language packs | `native/crates/app/src/nls.rs`, `native/crates/app/src/nls`, `native/crates/exthost/src/language_packs.rs`, `port/tools/translation` | `port/tools/checks/cargo-test -p app nls::` and `port/tools/checks/cargo-test -p exthost language_packs` |
| `area:install-updates` | Packaging, installers, distribution, updates | `native/crates/app/src/update.rs`, `native/crates/app/src/update`, `port/tools/release`, `port/tools/package`, `port/product.json`, `docs/packaging.md` | `port/tools/checks/cargo-test -p app update::` |
| `area:git-scm` | Source Control, Git, staging, blame, SCM graph | `native/crates/app/src/scm.rs`, `native/crates/app/src/scm_history.rs`, `native/crates/app/src/workbench/scm_view.rs`, `docs/scm.md` | `port/tools/checks/cargo-test -p app scm::` |
| `area:settings-keybindings` | Settings, keybindings, keyboard layouts | `native/crates/config`, `native/crates/storage`, `native/crates/app/src/keybindings.rs`, `native/crates/app/src/settings_editor.rs`, `docs/settings-and-storage.md` | `port/tools/checks/cargo-test -p config`, `port/tools/checks/cargo-test -p storage` and `port/tools/checks/cargo-test -p app keybindings::` |
| `area:debug-tasks` | Debugging, tasks, testing, Problems | `native/crates/app/src/debug.rs`, `native/crates/app/src/debug`, `native/crates/app/src/tasks.rs`, `native/crates/app/src/testing.rs`, `docs/debug.md`, `docs/test-explorer.md` | `port/tools/checks/cargo-test -p app debug::` and `port/tools/checks/cargo-test -p app tasks::` |
| `area:rendering` | GPUI drawing and drawing primitives | `native/vendor/gpui-fast`, `native/crates/pixeldiff`, `native/crates/app/src/workbench/part_view.rs`, `port/tools/ui/pixel-check` | `port/tools/checks/cargo-test -p pixeldiff`. A picture change also runs `port/tools/ui/pixel-check` on a GUI lane |
| `area:ai` | AI chat and agent extensions | No folder of its own. Chat, language models, MCP and Copilot are removed. What remains is the editor surface `native/crates/app/src/workbench/inline_completions.rs` and `native/crates/app/src/ghost_text.rs` | `port/tools/checks/cargo-test -p app inline_completions` |
| `area:notebooks` | Notebooks and Jupyter | `native/crates/app/src/notebook.rs`, `native/crates/app/src/notebook`, `docs/notebooks.md` | `port/tools/checks/cargo-test -p app notebook::` |
| `area:languages` | Grammars and language features | `native/crates/textmate`, `native/crates/treesitter`, `native/crates/app/src/languages.rs`, `native/crates/app/src/syntax.rs`, `docs/tree-sitter.md` | `port/tools/checks/cargo-test -p textmate`, `port/tools/checks/cargo-test -p treesitter` and `port/tools/checks/cargo-test -p app syntax::` |
| `area:remote` | Remote-SSH, WSL, remote servers | No folder of its own. Remote, SSH, WSL and tunnels are removed | `port/tools/checks/cargo-test -p app the_status_bar_has_no_remote_indicator` |
| `area:search` | Search and replace across files | `native/crates/search`, `native/crates/app/src/search_model.rs`, `native/crates/app/src/workbench/search_view.rs`, `docs/files-and-search.md` | `port/tools/checks/cargo-test -p search` and `port/tools/checks/cargo-test -p app search_model::` |

#### Definition of ready for `ready-for-agent`

Add `ready-for-agent` only when every item below is true. Otherwise leave the issue on `needs-triage` or `needs more info`, or move it to `ready-for-human`.

- The expected behavior is stated. A bug also has a minimal reproduction: steps, the application version, and the platform. When either is missing, add `needs-repro` instead of `ready-for-agent`.
- One `area:*` label is set. A `layer:*` label is set when the side of the tree is known. A `platform:*` label is set only for a platform that actually shows the bug.
- Acceptance is a command from the map, or a narrower filter of that command, and the issue says what passing means.
- The work does not need a product decision, a signing secret, or a machine only a person can run. That work is `ready-for-human`. A pull request that is otherwise ready but still needs a run on macOS, Linux or Windows gets `pr:needs-verification`.
- `risk:high` is already set when the change touches `unsafe`, the extension-host protocol, updates, signing, or a hot path. An agent may still take that issue when the acceptance command is concrete, and the pull request carries the same label.

### Domain docs

Single-context: `GLOSSARY.md` at the root, extended by `/domain-modeling` when a term is resolved; decisions in `port/notes.md`. See `docs/agents/domain.md`.
