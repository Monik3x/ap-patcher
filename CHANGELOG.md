# Changelog

Versions follow the workspace version in `Cargo.toml`. Pushing a `v<version>` tag builds and publishes the Windows release.

## [0.9.4] - 2026-12-25

### Changed

- **Updated verified translation source pins and unified `ph1-st` sync.** Bumped pinned upstream commits after live sync verification: `kibotl` to `a7dbfbcc52`, `ph1-st` to `295484eb45` (migrated to the new SHA-256-verified `translation/manifest.json` + `translation/english.jsonl` database, 83.4k exact JP strings + context overrides), `kowa-lski` to `ab23829ae6` (85.0k exact JP strings), and `ruza-lang` to `5b101a3da2` (81.0k gameplay IDs + 3.1k static UI).

### Fixed

- **BestHTTP news-cache recovery with game-cached entries.** Interrupted news publication recovery no longer applies `ap-patcher`'s own strict synthetic response-header check to HTTP entries cached by the game itself, preventing permanent recovery lockouts when `Library.ap_backup` survives a crash.
- **Manifest error propagation across status, repair, health, and CLI inspect.** Unreadable or corrupt YooAsset package manifests are now reported instead of silently dropped or masked by older valid manifests across `inspect_status`, `apply`, `inspect_health`, `repair_cache`, and `ap-patch inspect {bundle,lrgb,targets}`.
- **Consistent `boot.config` and `LRGB1001` header parsing.** Unified `boot.config` async-shader parsing between reader and writer on duplicate keys, and shared overflow-checked `LRGB1001` header validation across all table parsers.

## [0.9.3] - 2026-12-10

### Fixed

- **Base pack channel sync.** Added `gameplay-positioned-text-flow-v1` and `gameplay-ruby-inline-v1` to the engine's supported capabilities so syncing Lani27's `full-review-20261210` base pack (JP build `3421686`, 72,244 entries, 75 declarative UI layouts) succeeds instead of failing with `AP-VERSION`.

## [0.9.2] - 2026-12-09

### Fixed

- **Game updates noticed while the patcher stays open.** The GUI and launcher bar now watch the game folder (file sizes and timestamps only, every few seconds) and re-check the install once a launcher update, in-game download, or another patcher process finishes changing it. Previously an update was only noticed after restarting the patcher, and Diagnostics kept showing the archives as missing after the game had downloaded them.
- **Launcher bar vanishing after alt-tab.** Windows will not raise a normal window above the elevated Yostar launcher once it has focus, so the bar lowered for another app could not come back on top. The bar is now created always-on-top and hides while another app is active instead.

## [0.9.1] - 2026-12-07

### Added

- **One-click recommended post-update repair workflow.** When a game update lands while patched, the **Game updated** notice and **Diagnostics** tab now offer **Run Recommended Workflow** (heals dirty cache packs from backups, purges unhealable cache overrides, restores remaining patched files, retires the stale receipt, re-runs health verification, and reports the exact next step) alongside **I know what I'm doing** for manual step-by-step control.

### Fixed

- **Stale-receipt retirement for shipped files.** `--retire-stale-receipt` and **Retire Stale Receipt** now restore receipt-owned original backups for `StreamingAssets/` files still holding our exact `patched_sha256` (with containment, pre-replace SHA-256 verification, and readback checks) instead of requiring a launcher repair when valid local backups exist. Cache healing, purging, and created-file deletions remain strictly outside `StreamingAssets/`.
- **Stale GUI drift on long-lived windows.** Fresh health checks now override and clear a cached `Aligned` summary when the game updated while the GUI remained open.

## [0.9.0] - 2026-12-07

### Added

- **Launcher companion mode (`--attach`, `--watch`).** `ap-patch-gui` can now dock a 44-DIP companion bar directly above the official Yostar launcher (`AZUPRO_JP_Gamelauncher.exe`) without modifying launcher or game files. It tracks launcher drags, focus shifts, and minimize events through WinEvents, hides automatically when the launcher minimizes or `AzurPromiliaJP.exe` takes focus, expands in place to the full UI when needed, and supports an optional low-overhead Windows sign-in watcher (`HKCU\...\Run`, `--watch`) plus opt-in automatic patching on stock installs.
- **GitHub Releases self-updater.** Added `ap-patch self-update [--check]` and in-app update controls in the GUI. Releases are fetched from `Monik3x/ap-patcher` (falling back to the release redirect URL if the GitHub API is rate-limited), verified against the published `.sha256` before extraction, and swapped atomically under a per-install lock with rollback and startup cleanup.
- **Persisted GUI preferences and one-click Sync & Patch.** Game folder, detected launcher path, resolved pack/overlay paths, translation source, language, mods, and automation toggles now save to `%LOCALAPPDATA%\ap-patcher\prefs.json`. The companion bar offers one-click **Sync & Patch** / **Sync & Reapply** that refreshes the base pack and managed overlays before applying.

## [0.8.3] - 2026-12-06

### Fixed

- **Base pack channel sync.** Added `unity-duel-card-tag-bounds-v1` to the engine's supported capabilities so syncing Lani27's current `channel.json` (`crops-kibo-skills-20261205`, 74 declarative UI layouts) succeeds instead of failing with `AP-VERSION`.

### Changed

- **Updated verified translation source pins.** Bumped pinned upstream commits after live sync and isolated `3330236` client verification across all combinations: `kibotl` to `efb0f10f5b` (JP `3330236` text update), `kowa-lski` to `749db5d4d6`, and `ruza-lang` to `a718741869` (`ph1-st` remains at `c789971a37`, already latest).

## [0.8.2] - 2026-12-06

### Changed

- **Faster metadata decoding.** Protected `global-metadata.dat` blocks are now decoded in parallel across CPU cores with pre-resolved handler instructions, roughly halving end-to-end `apply` time with byte-identical output.

### Fixed

- **Hide HUD UID** now hides the UID on the in-game HUD. The HUD uses a copy of the network-info module built into `[Game UI Root].prefab`, which the mod never patched. The mod now hides that copy as well, and also shrinks the UID label to zero scale. Ping and signal bars are unaffected. Reapply the mod to pick up the fix.
- `ap-patch inspect targets` now lists the archive holding `[Game UI Root].prefab` when **Hide HUD UID** is selected, so `tools/verify_client.py --full` stages a complete fixture. The command and apply now share one list of bundles to load.
- **Parser and archive bounds.** Hardened UnityFS, SerializedFile, TypeTree, LRGB table, catalog, channel, and source-pack parsers against malformed counts, overlapping object/node spans, decompression bombs, oversized LZMA dictionaries, duplicate table/archive names, and non-canonical source digests.
- **Transaction, repair, and news-cache safety.** Rejected path traversal, non-canonical/aliased targets, duplicate restore entries, and symlink/junction-redirected `originals/` snapshots across transactions, health checks, and stale-receipt retirement; verified every record sharing a backup snapshot against its own expected SHA-256; serialized news cache recovery and publication with `Library.ap_lock`; and checked news body lengths against `i32::MAX`.
- **UnityFS fallback & mob-distance bounds.** Prevented UnityFS LZMA fallback passes from returning a larger archive than the baseline, and rejected mob-distance increases that push the target outside `1..=1000`.
- **GUI state consistency.** Tagged health reports with the active folder selection so late reports from an earlier folder are dropped, and kept game-update notices synced when switching back to an already-acknowledged drift.

## [0.8.1] - 2026-12-04

### Fixed

- Reset acknowledged build drift when switching game folders or resolving drift, and suppress the game-update popup while an interrupted patch or repair journal requires recovery first.
- Update the game-update popup, Translation tab action bar, and README guidance so post-update recovery points to Diagnostics health checks, cache repair/purge or launcher repair, and base-pack re-sync when `GameAssembly.dll` changes.
- Show the pinned commit SHA in the GUI translation source tooltip and add unit test coverage for pinned vs. unpinned commit resolution.
- Validate `CHANGELOG.md` up front in the release workflow with escaped version matching, non-empty section checks, `env:`-passed tag inputs, and a trailing newline in `.sha256` files.
- Fix stale format verification tags, manifest search paths, UnityCN header/cipher details, command flags, and combination count in `docs/file-formats.md` and `docs/verification.md`.

## [0.8.0] - 2026-12-03

First release with prebuilt Windows binaries.

### Added

- **Installation health checks.** `ap-patch inspect health` and the GUI Diagnostics tab check launcher `manifest.json` sizes, every YooAsset package, partial downloads, and the patch receipt and backups in one read-only pass.
- **Cache repair.** `ap-patch repair-cache` and the GUI repair actions heal patched cache packs from local backups, purge unhealable cache overrides (only the files you reviewed), and retire a stale receipt after a game update. Repairs are journaled and recover after a crash.
- **Game update detection.** Receipts record the `GameAssembly.dll` digest and active package versions. `status`, `apply`, and the GUI report when the game was updated after patching, and the GUI shows a notice at startup.
- **Pinned translation sources.** KiboTL, ph1-st, kowa-lski, and ruza-lang sync a specific upstream commit shipped with each release. `ap-patch sync --unpinned` syncs the live branch instead.
- `apply` reports UI layout objects and assets skipped because the current build no longer has them.

### Changed

- Redesigned desktop GUI with a dark theme, inline language choices, and a collapsible activity log.
- YooAsset pack files are identified by their exact encoded filename instead of by size.

## [0.7.0] - 2026-12-02

Initial public source release: multi-source text patching (Lani27, KiboTL, ph1-st, kowa-lski, ruza-lang), UI layouts and artwork, optional mods, the news cache, and byte-exact restore with launcher-safe file sizes.
