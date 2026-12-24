# ap-patcher

Open-source multi-language patcher and mod manager for Azur Promilia (JP PC), written in Rust with both a desktop GUI (`ap-patch-gui`) and a scriptable CLI (`ap-patch`).

The patcher keeps launcher-checked file sizes (`resources.assets`, `boot.config`, and `StreamingAssets/.res/*`) identical to `manifest.json` so the official Yostar launcher does not trigger a repair. Every apply writes a recovery journal and SHA-256-verified backups before touching game files, and `restore` puts the original Japanese files back byte-for-byte.

## Translation sources

`ap-patcher` does not bundle or redistribute translation data. When you sync, it downloads directly from the upstream project you pick.

Every source uses Lani27's `english-data.zip` as the base pack for game asset mapping, optional mods, UI layout rules, and fallback strings (such as SDK login prompts).

Lani27 packs are checked against the SHA-256 digests published in its `channel.json` and `languages.json`. The other sources are git repositories, so each release of `ap-patcher` pins the upstream commit it syncs (run `ap-patch sources` to see them). An upstream change reaches you only after a new release updates the pin, or when you opt in with `ap-patch sync --unpinned`.

| Source ID | Project | Languages | Upstream license | Notes |
| --- | --- | --- | --- | --- |
| `lani27` | [Lani27/azur-promilia-english-patch](https://github.com/Lani27/azur-promilia-english-patch) | `en`, `de`, `es`, `fr`, `id`, `pt-BR` | Upstream community | Base pack (72.2k text rows, 89 UI graphics, 75 UI layouts, 28 mods, news) plus hosted language overlays. Thai/Korean SDF font packs (`th`/`ko`) are not yet supported. |
| `kibotl` | [KiboTL/text](https://github.com/KiboTL/text) | `en`, `ru` | Undeclared | Broadest structured corpus (180k JP-source rows across gameplay, static UI, and startup). Only source with Russian. |
| `ph1-st` | [ph1-st/ap-mod-launcher](https://github.com/ph1-st/ap-mod-launcher) | `en` | MIT | Unified acedy/phist English database (83.4k exact JP strings + context overrides), SHA-256 verified against `translation/manifest.json`. |
| `kowa-lski` | [kowa-lski/azur-en-patch](https://gitlab.com/kowa-lski/azur-en-patch) | `en` | AGPL-3.0 | Editorially reviewed English corpus (85.0k exact JP strings across 8 override layers) with its own terminology set. |
| `ruza-lang` | [notnedar/ruza-lang](https://github.com/notnedar/ruza-lang) | `en`, `id` | MIT | English and Indonesian maps (81.0k gameplay IDs, 3.1k static UI, 113 startup). Guarded at apply time by 5 live VStringPool anchors so future ID shifts fail loudly. |

## What it can patch

- **Text & UI.** Gameplay tables, static UI labels, startup CSVs, and SDK strings from any supported source or custom `.gz` overlay.
- **UI layouts & artwork.** Auto-sizing/wrapping layout fixes and English UI textures (skipped automatically when an overlay changes a bound label, or toggleable off with `--no-ui-layouts` / `--no-graphics`).
- **Optional mods.** Camera fade, motion blur, radial blur, camera shake, camera smoothing, HUD UID hiding, mob render distance (`--mob-distance`), DX11 async shaders (`--async-shaders`), and TAA disable (`--disable-taa`).
- **Public news cache.** Translates live JP announcements into BestHTTP `HTTPCache` (`--news`).
- **Full-text camera hook.** Optional `--full-text` toggle; requires the managed HybridCLR helper already present under `LocalLow\YostarJP\AzurPromiliaJP\CodeRes\HybridCLR\HotfixDlls` (not bundled here).
- **Kibo HUD overlays (experimental branch).** Optional `--kibo-hud-range`, `--kibo-capture-book`, and `--kibo-egg-hud` HybridCLR overlays (plus configurable range caps); mutually exclusive with `--full-text`.

## Download

Prebuilt Windows binaries (`ap-patch-gui.exe` and `ap-patch.exe`) are attached to each [GitHub release](https://github.com/Monik3x/ap-patcher/releases), with a `.sha256` file for the zip. Existing installs can fetch and apply new releases directly from the GUI (**Launcher** tab or top-bar update button) or with `ap-patch self-update`. Each update verifies the downloaded zip against the published `.sha256` before swapping files in place.

## Build

Requires a recent stable Rust toolchain on Windows. Always use `--release` when patching real multi-GB game archives; debug builds are much slower.

Building `ap-core` also needs the Windows .NET Framework 4 C# compiler for the embedded HybridCLR assemblies. The build finds it at `%WINDIR%\Microsoft.NET\Framework64\v4.0.30319\csc.exe`; set `AP_CSC` to use another `csc.exe` that has `mscorlib.dll` next to it.

```powershell
cargo build --release --workspace --locked
```

This produces:

- `target\release\ap-patch-gui.exe` (desktop GUI)
- `target\release\ap-patch.exe` (CLI)

## Desktop GUI

Run `ap-patch-gui.exe`. Your game folder, source choice, mods, and launcher settings save to `%LOCALAPPDATA%\ap-patcher\prefs.json`.

1. Confirm your `AZUPRO_JP` game folder, or browse to it if auto-detection misses it.
2. Click **Sync Base Pack** to download and verify `english-data.zip`.
3. Pick a translation source and language. If you choose anything other than Lani27 English, click the **Sync** button below it.
4. Pick any extras on the **Mods** tab, then click **Apply Patch**.

### Game updates and recovery

Run **Restore Japanese** before a game update when you can. Azur Promilia's incremental updater reuses local bundle files when building new packs, so updating over a patched install can carry old patched files into the new release.

If the game updates while patched, the patcher spots the change and prompts you with **Run Recommended Workflow**. That repairs dirty cache packs from backups, clears broken cache overrides, and restores the remaining files in one pass. Let the game finish any pending downloads, re-sync the base pack if `GameAssembly.dll` changed, and patch again. The **Diagnostics** tab has the individual repair steps, plus **Recover Interrupted Patch** if a patch was killed mid-write.

### Launcher companion

The **Launcher** tab docks a slim bar beside the official Yostar launcher without modifying launcher or game files.

| Option | Flag | What it does |
| --- | --- | --- |
| **Dock to Launcher** | `--attach` | Opens `AZUPRO_JP_Gamelauncher.exe` if needed and snaps a bar to its edge with one-click **Sync & Patch**. Hides while another app has focus or the launcher is minimized, and closes when the launcher exits. |
| **Auto-attach on launcher start** | `--watch` | Registers a background watcher at Windows sign-in under `HKCU\...\Run` so the bar attaches whenever you open the launcher. |
| **Auto-sync & patch when stock** | GUI only | Syncs and patches clean stock installs on its own during attached sessions. Installs with a game update, interrupted journal, or repair issue always wait for you. |

### Self-update

The GUI checks `Monik3x/ap-patcher` GitHub releases on startup. You can toggle this off in the **Launcher** tab. When a new version is out, click the update button in the top bar or **Launcher** tab to verify the `.sha256`, replace `ap-patch-gui.exe` and `ap-patch.exe` in place, and restart.

## CLI examples

```powershell
# List supported translation sources and languages
.\target\release\ap-patch.exe sources

# Download and verify the base pack (english-data.zip)
.\target\release\ap-patch.exe sync --out-dir packs

# Sync a hosted language or community source into packs/
.\target\release\ap-patch.exe sync --source lani27 --lang es --out-dir packs
.\target\release\ap-patch.exe sync --source kibotl --lang ru --out-dir packs
.\target\release\ap-patch.exe sync --source ph1-st --out-dir packs
.\target\release\ap-patch.exe sync --source kowa-lski --out-dir packs
.\target\release\ap-patch.exe sync --source ruza-lang --lang id --out-dir packs

# Sync a source's latest upstream commit instead of the pinned one (not yet verified against the game)
.\target\release\ap-patch.exe sync --source kibotl --lang en --unpinned --out-dir packs

# Apply a synced source with optional mods
.\target\release\ap-patch.exe apply `
  --game-dir "D:\Games\AZUPRO_JP" `
  --zip packs\english-data.zip `
  --source kibotl --lang ru `
  --mod no_camera_fade --mod disable_camera_smoothing `
  --mob-distance 100 --async-shaders

# Check installed patch status or verify launcher manifest.json sizes
.\target\release\ap-patch.exe status --game-dir "D:\Games\AZUPRO_JP"
.\target\release\ap-patch.exe inspect manifest-diff --game-dir "D:\Games\AZUPRO_JP" --fail-on-diff

# Restore original Japanese files byte-for-byte
.\target\release\ap-patch.exe restore --game-dir "D:\Games\AZUPRO_JP"

# Check for or install the latest GitHub release
.\target\release\ap-patch.exe self-update --check
.\target\release\ap-patch.exe self-update

# Launch the GUI docked to the Yostar launcher
.\target\release\ap-patch-gui.exe --attach
```

All CLI subcommands accept `--json` for machine-readable output.

## Repository layout & verification

- `crates/ap-core`: Binary formats, catalog/source adapters, syncing, patching engine, and crash-safe transaction manager.
- `crates/ap-cli`: `ap-patch` command-line tool and read-only `inspect` subcommands.
- `crates/ap-gui`: `ap-patch-gui` desktop frontend (`eframe`/`egui`).
- `tools/check.py`: Runs `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, locked workspace tests, and the ignored real-pack test when local inputs exist.
- `tools/verify_client.py`: Runs isolated real-client apply/reapply/restore verification on a copied fixture without mutating the live install.

```powershell
# Run formatting, clippy, and unit tests
python tools/check.py

# Run the synthetic end-to-end self-test (no game files required)
.\target\release\ap-patch.exe self-test
```

## License

`ap-patcher` is licensed under the [MIT License](LICENSE). Third-party translation packs synced from upstream repositories remain under their respective upstream licenses.
