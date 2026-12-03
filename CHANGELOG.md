# Changelog

Versions follow the workspace version in `Cargo.toml`. Pushing a `v<version>` tag builds and publishes the Windows release.

## [0.8.0]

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
