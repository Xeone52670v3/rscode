# Contributing to RSCode

RSCode is a 1:1 port of VS Code 1.151.0 to Rust and [GPUI](https://www.gpui.rs): the same look, keyboard, mouse, settings, extension API and tests. The port lives in `native/` (Rust) and `port/` (tools, ledger, notes, patches). Upstream VS Code is a plain checkout in `upstream/` and is never edited: the few changes the extension host needs are `port/patches/*.patch`, applied to a build copy, and the port's product settings are `port/product.json`.

## Setup

To install RSCode without building it, use a [release package](README.md#download). To build it from a checkout, on macOS or Linux:

```sh
port/tools/setup
(cd native && cargo gc build -p app)
native/target/debug/rscode
```

`port/tools/setup` first names every tool you miss, each with its install command, and installs nothing with `sudo` itself. Then it clones VS Code 1.151.0 into `upstream/`, compiles it, fetches the built-in extensions and bundles the extension host. Run it again after a failure or an uplift: it skips the steps that are done. The compile needs more than 8 GB of memory (its TypeScript compiler alone takes over 6 GB) and `upstream/` takes 5 GB of disk. To read upstream without building, `port/tools/setup --source` fetches only the source and needs only git.

This is a development build, much slower than a release. For an optimized app that you change and rebuild often, build with `cargo gc build --profile release-fast -p app` and start `native/target/release-fast/rscode`. To measure speed, or to run a tool in `port/tools` that starts `native/target/release/rscode`, build with `cargo gc build --release -p app`: its link alone takes about 13 GB of memory and over 10 minutes.

What the tools are for:

- Rust builds the app, through [cargo-gc](https://cargo-gc.leostera.dev): every cargo command runs as `cargo gc <cmd>`, which removes the build artifacts no recent build used, so `native/target` stays bounded.
- [Bun](https://bun.sh) runs the port's tools and the extension host. Node.js 24 is for VS Code's own install and compile.
- [Zig](https://ziglang.org) 0.17.1 builds libghostty-vt. It must be on the `PATH` of the shell that runs Cargo, or named by `ZIG`.
- [CMake](https://cmake.org/download/) builds Wasmtime.
- On macOS, the full [Xcode](https://developer.apple.com/xcode/) app (26 or later, opened once) renders the Dock icons with its Icon Composer, and its [Metal Toolchain](https://developer.apple.com/documentation/xcode/downloading-and-installing-additional-xcode-components) compiles GPUI's shaders.

`port/tools/macos/package-app` (macOS) and `port/tools/linux/package-linux` make the release app; their headers list the options. Run `port/tools/build/build-exthost` again after a change to `port/patches/` or `port/product.json`.

### Work with a coding agent

Open the checkout in Claude Code, Codex or [Agent](https://github.com/rokartur/agent) and write the task, for example `fix #1234` or `close the open gaps of workbench/contrib/scm`. The rules in [AGENTS.md](AGENTS.md) and the skills in `.agents/skills` load on their own (`CLAUDE.md` and `.claude` link to them), and the agent runs `port/tools/setup` when the checkout is not ready. For a batch of issues or independent reviews by several models, see the [team guide](.agents/README.md).

### Recover from a Ghostty package hash mismatch on macOS

Older builds can leave AppleDouble entries in Zig's cached Ghostty archives. If Zig reports a hash mismatch for these packages, run the following once from the repository root, then retry the build. The second column of the fetch script's package list is the cache key for each of the five archives.

```sh
cache=${ZIG_GLOBAL_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/zig}
awk '/^done <</ {packages=1; next} packages && NF == 2 {print $2}' port/tools/build/fetch-ghostty-zig-packages |
  while read -r hash; do rm -f -- "$cache/p/$hash.tar.gz"; done
port/tools/build/fetch-ghostty-zig-packages
```

## How the code is built

- [ARCHITECTURE.md](ARCHITECTURE.md) is the map: the crates, the processes, the path of a key and of a frame, and the invariants. Read it first.
- [docs/](docs/README.md) goes one level deeper per area: the [workbench](docs/workbench.md), the [editor](docs/editor.md), the [extension host](docs/extension-host.md) and [testing](docs/testing.md). Its index lists the areas that have no document yet.
- [docs/memory-safety.md](docs/memory-safety.md) has the rules for `unsafe` code and the inventory of every file that has it.
- [docs/performance.md](docs/performance.md) has the budgets, the rules for hot paths and the gates.

## How work is tracked

- `port/ledger.md` and `port/ledger/` are the one source of truth. The Work table holds decisions and milestones with their "done when" checks: the open rows in `port/ledger.md`, the closed ones in `port/ledger/done.md`. The Units table, one file per area in `port/ledger/units`, has one row per upstream folder, with its status, open gaps and the narrowest check that proves it. Search it, it is large: `rg -n '^\| workbench/contrib/scm ' port/ledger/units`.
- `port/notes.md` holds decisions, traps and findings per milestone, reached from the ledger rows.
- A gap leaves its cell, and a row turns `verified`, in the commit that closes it. `bun port/tools/ledger/ledger-check.ts` checks that the tables agree.

## The bar for a change

- Match upstream 1.151.0: its behavior, look and tests. Cite the upstream file the change follows. A deliberate difference is a decision in `port/notes.md`.
- A fix comes with a test that fails without it (`port/tools/checks/cargo-test <name>`).
- A UI change comes with a side-by-side check against VS Code: `port/tools/ui/pixel-check` for still windows, `port/tools/ui/ui-pair` for states reached by clicks and keys.
- An `unsafe` block has a `// SAFETY:` comment and its file a row in the inventory of [docs/memory-safety.md](docs/memory-safety.md). `cargo gc clippy --workspace --all-targets --locked -- -D warnings` fails without the comment, `bun port/tools/ci/docs-check.ts` without the row.
- A change to a hot path comes with the numbers of its gate from before and after ([docs/performance.md](docs/performance.md)).
- Commits follow [Conventional Commits](https://www.conventionalcommits.org): `fix(titlebar): draw disabled Go Back in disabledForeground`.
- Markdown: one paragraph per source line, no hard wrapping. UI labels use title-style capitalization, as upstream's.

## License

Contributions are licensed under the [Apache License 2.0](LICENSE.txt) of the project.
