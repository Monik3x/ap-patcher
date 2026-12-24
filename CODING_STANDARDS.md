# Coding standards

Applies to all implementation, refactoring, and review work in `ap-patcher`.

## Project invariants

- **Exact byte sizes on `manifest.json` files.** The Yostar launcher's `LocalGameStartCheck` (`checkStat`) checks on-disk sizes against `manifest.json` for `resources.assets`, `boot.config`, and all `StreamingAssets/.res/*` archives. Preserve exact byte lengths via `SerializedFile::serialize_exact_size`, `UnityFsBundle::rebuild_to_fit`, and in-place `boot.config` toggles. Fail loudly instead of silently growing a launcher-checked file.
- **Shipped-only `StreamingAssets` relocation.** Only overflowing artwork bundles may relocate out of `StreamingAssets/.res/<pkg>/` into `AzurPromiliaJP_Data/.res/<pkg>/BundleFiles/` and `.res/<pkg>/ManifestFiles/`, leaving `StreamingAssets/` untouched. Keep relocation tests covering a shipped-only layout without pre-existing cache manifests under `.res/<pkg>/ManifestFiles/`.
- **WAL and backup before mutation plus readback checks.** Acquire the OS-owned `.ap-patcher.lock`, verify reused `<sha>.bak` files by SHA-256 before writing, and persist `gameplay-transaction.json` (including `boot.config` and PlayerPrefs TAA backups) before modifying any target file or registry value. Verify readback on patched tables and caches, and keep the receipt or journal until both file and settings restoration succeed.
- **Panic-safe workers and sticky close handling in `ap-gui`.** Keep worker, picker, pack-cache, and close transitions in the plain `AppState` struct (`crates/ap-gui/src/state.rs`), outside `eframe::App::update`. Every worker thread holds `DoneGuard` or `PickerGuard` so unwinds clear busy or picker state and log the failure. Once close is requested, `closing` stays sticky, close-during-busy cancels until `Done`, and `PickerCanceled` never clears an active `busy` task.
- **Keep format and verification docs aligned.** Update the public `docs/file-formats.md` and `docs/verification.md` alongside binary, mod, or verification changes, and the local-only `docs/formats.md` and `docs/provenance.md` when they exist on disk. Public docs never carry native addresses, decompilation references, or local paths. Keep the local-only docs and `/tools/re/` out of git.
- **Bump a source pin only after verifying it.** A `pinned_commit` in `sources/pack.rs` changes what every user syncs. Move it only after syncing the new commit and applying it to an isolated client, and record the result in `docs/verification.md`.

## Module boundaries

Keep domain logic separated by responsibility instead of regrowing monolithic files:

- `crates/ap-core/src/serialized/{mod,file,typetree,text,texture}.rs`: `SerializedFile` binary I/O, TypeTree field mapping and edits, text/CSV/StaticText patching, and Texture2D/`.resS` graphics patching.
- `crates/ap-core/src/engine/{mod,baseline,tables,bundles,repack}.rs`: engine entrypoints, baseline/bundle workspace loading, gameplay/resources table patching, bundle patching stages, and repacking, relocation, and settings staging.
- `crates/ap-core/src/sources/{mod,pack,parsers,sync}.rs`: translation source re-exports, source descriptors with pinned commits and overlay pack I/O, per-source upstream parsers, and commit resolution and syncing.
- `crates/ap-gui/src/{main,state,worker,ui,theme,companion}.rs`: thin `eframe::App` shell, unit-testable `AppState`, background workers, egui views, palette and shared widgets, and launcher docking and startup watcher.
- `crates/ap-gui/src/ui/{companion,diagnostics}.rs`: launcher bar and **Launcher** tab views, and install health and build-drift views.
- `crates/ap-cli/src/{main,inspect}.rs`: patcher commands and read-only inspection subcommands (`bundle`, `lrgb`, `manifest-diff`, `targets`).

## Tests and verification

- Run `python tools/check.py` before committing. It runs `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --locked`, and the ignored `real_data_pack` test when `.local-re/inputs/english-data.zip` exists (a linked worktree uses the main checkout's `.local-re/`).
- Test contracts at their owner boundary: binary invariants in `ap-core`, headless state transitions in `crates/ap-gui/src/state.rs`, CLI inspection helpers in `crates/ap-cli/src/inspect.rs`, and real-client flows via `tools/verify_client.py --full` against an isolated fixture with a `--release` binary.

## Releases

- Bump `[workspace.package] version` in `Cargo.toml`, add a matching `## [<version>]` section to `CHANGELOG.md`, and push a `v<version>` tag. `.github/workflows/release.yml` refuses a tag that doesn't match the workspace version or has no changelog section.

## Commit and working-tree hygiene

- **Keep the working tree clean.** Own the repo state at all times; remove scratch files, stray logs, and partial edits before finishing.
- **Make small, logically scoped commits.** Commit after each coherent stage or concern rather than bundling refactors, features, formatting sweeps, and doc updates into one mega-diff.
- **Write concise commit messages.** Use an imperative subject line (under 72 characters, no trailing period). Omit the body when the subject and diff speak for themselves (docs, release bumps, simple cleanups). When the *why* is non-obvious (root cause, platform quirk, or trade-off), add a 1–3 sentence body instead of narrating the diff.
- **Keep proprietary artifacts out of git.** Local game files, upstream binaries, and temporary verification runs stay under gitignored `.local-re/`.
