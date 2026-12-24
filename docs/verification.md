# Verification status

What has been tested, how, and what hasn't been tested yet. Real-client runs use an isolated copy of the game, never the live install, and assert that live files are unchanged afterwards. See [file-formats.md](file-formats.md) for the formats themselves.

## How to verify

- `python tools/check.py`: formatting, `clippy -D warnings`, locked workspace tests, and the real data-pack test when `.local-re/inputs/english-data.zip` exists. CI runs it on every push to `main`.
- `ap-patch self-test`: a synthetic apply, multi-mod reapply, crash after receipt, recovery, and byte-exact restore, plus the same cycle for the Kibo HUD hotfix files. Needs no game files.
- `python tools/verify_client.py --game-dir <dir> --output <dir> --cli <path> --zip <path> --channel <path> --full`: apply, reapply, and restore against an isolated copy of a real client, including all optional mods, `--mob-distance`, `--async-shaders`, and launcher `manifest.json` size checks. Use a `--release` build.
- `python tools/verify_client.py --kibo-hud` (with the same path arguments): isolated apply, reapply, and restore of the Kibo HUD hotfix files and prefab hook, plus the `manifest-diff` size check. It does not start the game, so the overlays themselves need a live session.
- `ap-patch inspect manifest-diff --game-dir <dir> --fail-on-diff`: compares on-disk sizes with the launcher's `manifest.json`.

## Status

| Area | How it was checked | Status |
| --- | --- | --- |
| SpookyHashV2, gameplay context key, UnityCN cipher | Independent pinned test vectors | Verified |
| Lani27 `english-data.zip`, `channel.json`, `languages.json` (72,190 entries, 89 graphics, 28 optional mods, 25 news) | Real data-pack test and `ap-patch verify-data` | Verified |
| Live JP news splicing | `ap-patch verify-news --zip <path> --limit 5` | Verified |
| Apply, multi-mod reapply, crash recovery, byte-exact restore | `ap-patch self-test` and `test_full_synthetic_e2e_roundtrip` | Verified (synthetic) |
| Game update `3299062` → `3330236` while patched | Synthetic cache fixture: drift detection, download promotion, CRC32-checked repair from backups, optional purge, legacy receipt cleanup | Verified (synthetic) |
| Game update `3330236` → `3386147` GUI repair on a real client | Live GUI (`v0.9.0`) against `AZUPRO_JP` after `3386147` manifests landed while patched: drift modal, Health Check, Heal Dirty Packs (5 packs / 14 sub-bundles healed offline), Purge Broken Cache Packs (2 relocated artwork overrides purged), Retire Stale Receipt refusal on 3 still-patched `StreamingAssets/` files, Restore Japanese (40 remaining files restored to `Stock JP`), and clean `3386147` update finishing `HealthyStock` across all 5 packages (40,096/40,096 archives, 40,299/40,299 `manifest.json` entries) (2026-12-07) | Verified |
| JP PC client `1.0.2`, package `3299062` | Default apply (text, 1,317 UI layout fields, 88 graphics, 38 files) and all six optional mods with `--mob-distance 120` and `--async-shaders` (43 files): byte-identical reapply, byte-exact restore, zero `manifest.json` size differences across 40,299 files, and startup through YooAsset verification to login | Verified |
| JP PC client `1.0.2`, package `3330236` (`crops-kibo-skills-20261205`) | Live channel sync (`unity-duel-card-tag-bounds-v1`) and `verify_client.py --full`: 164,125 gameplay rows, 3,135 StaticText, 2,306 UI layout fields across 74 layouts (0 skipped, 0 missing), 87 optional mod fields, 88 graphics, `--mob-distance 120` (176), `--async-shaders`, 49 files committed; byte-identical reapply, byte-exact restore, and zero `manifest.json` size differences (2026-12-06) | Verified |
| JP PC client `1.0.2`, package `3421686` (`full-review-20261210`) | Live channel sync (`gameplay-positioned-text-flow-v1`, `gameplay-ruby-inline-v1`) and `verify_client.py --full`: 164,130 gameplay rows, 3,135 StaticText, 109 startup, 109 CSV, 228 SDK, 2,321 UI layout fields across 75 layouts (0 skipped, 0 missing), 87 optional mod fields, 88 graphics, `--mob-distance 120` (176), `--async-shaders`, 49 files committed; byte-identical reapply, byte-exact restore, and zero `manifest.json` size differences (2026-12-10) | Verified |
| Kibo HUD mods (HybridCLR), live JP client | Deployed 4-file HybridCLR layout (`Assembly-CSharp.dll` single-method loader shim + `ApPatcher.KiboHud.dll` + `hotfix_manifest.xml` + `ap-kibo-hud.json`) with `pre_worldVirtualCamera.prefab` hook; live open-world session confirmed all three mods running with zero errors in `Player.log` (`hud_range` 5000 m verified, `capture_book` 225 targets / 43 species, `egg_hud` 30 eggs) and visual overlays confirmed in game (2026-12-24). Isolated `3330236` reapply/restore also verified zero `manifest.json` size differences; `verify_client.py --kibo-hud` is the reproducible form of that check | Verified |
| Languages: Lani27 `en`, `es`, `fr`, `id`, `pt-BR` | Apply, language switches, and byte-exact restore on an isolated client | Verified |
| Pinned community sources (`kibotl` `efb0f10f5b` `en`/`ru`, `ph1-st` `c789971a37` `en`, `kowa-lski` `749db5d4d6` `en`, `ruza-lang` `a718741869` `en`/`id`) | Offline parser tests, plus live sync and isolated-client (`3330236`) apply with `crops-kibo-skills-20261205`, zero `manifest.json` size diffs, and byte-exact restore for all six combinations on 2026-12-06 | Verified |
| Official launcher size check | `inspect manifest-diff` and `verify_client.py --full` | Verified |
| Desktop GUI state machine | Headless tests: picker cancel, pack cache invalidation, sticky close, worker panic, source selection, drift refresh, update notice, diagnostics state, persisted prefs, update checks, self-update restart handoff, auto-patch gating | Verified (headless) |
| Desktop GUI against a real client | Lani27 English applied to a real install through the GUI. Diagnostics checked on a restored isolated client | Verified for Lani27 English |
| Launcher companion (`--attach`, `--watch`) | Pure geometry tests across 100%/125% DPI, top-edge flip, multi-monitor clamping, and hide/topmost/close transitions; live docking, drag/focus transitions against `AZUPRO_JP_Gamelauncher.exe` and `AzurPromiliaJP.exe`, and `--watch` auto-attach after Windows restart verified | Verified |
| GitHub self-updater (`ap-patch self-update`, GUI updater) | Unit tests for semver, API JSON and redirect fallback, `.sha256` verification, path-traversal/symlink/MZ checks, install lock, and rollback; live `self-update --check`, real `v0.8.3` archive digest check, and end-to-end live self-update restart to `v0.9.0` (2026-12-07) | Verified |
| `hide_hud_uid` on a real client, package `3330236` | Reapplied to a live install, logged in, and checked the HUD: UID hidden, ping and signal bars still shown (2026-12-04) | Verified |

## Not yet verified on a real client

- `--disable-taa`: writing PlayerPrefs to the live registry.
- `--news`: writing the live `HTTPCache`.
- `--full-text`: needs the external HybridCLR helper, which this project doesn't ship.
- Thai and Korean packs, which need embedded SDF fonts. The pack format is rejected as unsupported.
