# Vendored crates

`gpui-fast/` holds GPUI crates from https://github.com/longbridge/gpui-fast at c606fa619ddeed9fb6b2635a9a3ecba31b70f99e (base zed-industries/gpui b0c463b31c2548c3387f92b499a9b180a73968be), the commit `native/Cargo.toml` depends on. `[patch."https://github.com/longbridge/gpui-fast"]` points every use of them, the port's and the other gpui-fast crates', at these copies (port/notes.md "GPUI on gpui-fast").

- `gpui-fast/crates/gpui`, `gpui_platform_apple`, `gpui_platform_linux`, `gpui_platform_macos`, `gpui_platform_windows`: Apache-2.0 (`gpui-fast/LICENSE`, `gpui-fast/LICENSE-APACHE`, linked from each crate). gpui-fast renamed `gpui_apple`, `gpui_linux` and `gpui_windows` to these after f0a91cf, the commit vendored before.
- `gpui-fast/README.md`: gpui-fast's README, which each crate's `README.md` links to.
- `gpui-fast/assets/fonts`: the fonts the crates embed with `include_bytes!` (OFL, each folder's license file).
- `gpui-fast/Cargo.toml`: the workspace part of gpui-fast's root manifest, with its path dependencies turned into git dependencies at the same commit, except the vendored crates.

The first commit that added them is the unchanged copy, so `git log -p native/vendor/gpui-fast` shows only the port's changes. To sync, follow gpui-fast's `UPSTREAM` and `docs/upstream-sync.md`: copy the crates at the new commit, then reapply those changes.

`onig/` holds the `onig` crate 6.5.3 from crates.io (MIT, `onig/LICENSE.md`); `[patch.crates-io]` in `native/Cargo.toml` points the port at it. The port's one change: `Regex::search_with_encoding` and `Regex::match_with_encoding` read an Oniguruma error (the retry limit a backtracking pattern hits) as no match, as `_searchOnigRegExp` in vscode-oniguruma's `src/onig.cc` does, where the crate panics and so aborts the app (rscode#311). A caller's own error (an offset past the end, another encoding) still panics. Every `find`, `captures`, `is_match`, `replace` and `search_with_options` goes through those two. The first commit that added it is the unchanged copy, so `git log -p native/vendor/onig` shows only that change. To update, copy the new release from crates.io and reapply it, or drop the copy once the crate returns the error.

`notify/` holds the `notify` crate 9.0.0 from crates.io (CC0-1.0, `notify/LICENSE-CC0`); `[patch.crates-io]` in `native/Cargo.toml` points the port at it. The port's one change: when `FSEventStreamCreate` returns NULL, `FsEventWatcher::run` no longer releases the stream context, because `FSEventStreamCreate` already called the context's `release` before it returned; the second release was a double free that crashed the app (rscode#881). A folder whose path FSEvents takes as 1024 bytes or more, counted decomposed (NFD), returns NULL. The first commit that added it is the unchanged copy, so `git log -p native/vendor/notify` shows only that change. To update, copy the new release from crates.io and reapply it, or drop the copy once the crate stops releasing the context.

The port's GPUI before milestone 26 was Wu (https://github.com/dstrml/wu at a3ced28), vendored in `wu/` until the move; its port commits are listed in port/notes.md "GPUI on gpui-fast".
