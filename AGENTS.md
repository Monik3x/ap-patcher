# Repository guide (`ap-patcher`)

Clean-room Rust multi-language patcher and mod manager for Azur Promilia (JP PC).

## Key docs and entry points

- `CODING_STANDARDS.md`: project invariants, module boundaries, testing rules, and commit hygiene. Read before editing or reviewing.
- `docs/file-formats.md` and `docs/verification.md`: public format specs and verification status.
- `docs/formats.md` and `docs/provenance.md` (local-only, gitignored): the same with native addresses, upstream artifact hashes, and the detailed verification ledger, when present on disk.
- `CHANGELOG.md` and `.github/workflows/`: CI runs `tools/check.py`; a `v<version>` tag publishes a Windows release.
- `python tools/check.py`: canonical verification gate (`fmt`, `clippy -D warnings`, locked workspace tests, and the ignored real data-pack test when local inputs exist).
- `python tools/verify_client.py`: isolated real-client E2E verifier; `--upstream-state` is optional, and `--full` covers text, UI layouts, graphics, all optional mods, `--mob-distance`, `--async-shaders`, and `manifest.json` size diffs.
- `ap-patch inspect {bundle,lrgb,manifest-diff,targets}`: inspect UnityFS TypeTrees/objects, `LRGB1001` headers, `manifest.json` sizes, and clean-install staging targets.

## Non-discoverable gotchas

- **`.local-re/` is local-only and gitignored.** Proprietary game files, upstream clones, downloaded packs, and isolated E2E fixtures live there and never enter git.
- **Use `--release` for real game files.** Always build and run `cargo build --release --workspace` when running against real multi-GB archives or `tools/verify_client.py`. Debug `ap-core` stays unoptimized even with dev dependency `opt-level = 2`.
- **Never mutate a live game install during tests.** Stage isolated fixtures outside the game root and assert `live_files_unchanged`.
- **Launcher `LocalGameStartCheck` (`checkStat`) and launch flags.** The official Yostar launcher rejects any byte-size drift on `manifest.json` entries (`resources.assets`, `boot.config`, `StreamingAssets/.res/*`) and starts the game elevated with launcher arguments. Starting `AzurPromiliaJP.exe` directly bypasses `checkStat` and launcher login flags, so verify `manifest.json` sizes explicitly with `ap-patch inspect manifest-diff --fail-on-diff`.
