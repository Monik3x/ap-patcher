"""Verify patching against an isolated copy of a clean or upstream-patched JP client."""

import argparse
import gzip
import hashlib
import json
import shutil
import subprocess
from pathlib import Path
from zipfile import ZipFile

KIBO_HUD_FILES = {
    f"CodeRes/HybridCLR/HotfixDlls/{name}"
    for name in ("Assembly-CSharp.dll", "ApPatcher.KiboHud.dll", "hotfix_manifest.xml", "ap-kibo-hud.json")
}
KIBO_HUD_APPLY_FLAGS = (
    "--kibo-hud-range-m", "5000",
    "--kibo-capture-book-range-m", "1500",
    "--kibo-egg-hud-range-m", "800",
)
KIBO_HUD_CONFIG = {
    "hud_range": True, "hud_range_m": 5000,
    "capture_book": True, "capture_book_range_m": 1500,
    "egg_hud": True, "egg_hud_range_m": 800,
    "debug_log": False,
}


def sha256(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def fingerprint_tree(root):
    return {
        path.relative_to(root).as_posix(): sha256(path)
        for path in root.rglob("*") if path.is_file()
    }


def list_current_optional_mods(zip_path):
    with ZipFile(zip_path) as archive:
        mapping = json.loads(archive.read("mapping.json"))
    features = {
        mod["feature"]
        for mod in mapping.get("optional_mods", [])
        if mod.get("scope", "current") == "current"
    }
    return sorted(features)


def stage_client_from_upstream(game, upstream, fixture):
    installed = upstream / "gameplay-installed.json"
    receipt_bytes = installed.read_bytes()
    receipt = json.loads(receipt_bytes)
    applied = read_json(upstream / "applied-data.json")
    receipt_hash = hashlib.sha256(receipt_bytes).hexdigest()
    if Path(receipt["game"]).resolve() != game or receipt_hash != applied["receipt_sha256"]:
        raise ValueError("The upstream receipt does not match the game or its applied-data record")

    data = Path("AzurPromiliaJP_Data")
    originals = {path: game / path for path in (
        Path("GameAssembly.dll"), data / "il2cpp_data/Metadata/global-metadata.dat",
        data / "app.info", data / "boot.config",
    )}
    if (game / "manifest.json").is_file():
        originals[Path("manifest.json")] = game / "manifest.json"
    for package_root in (data / ".res", data / "StreamingAssets/.res"):
        for manifest in (game / package_root).glob("*/**/0release_*.bytes"):
            for path in (manifest, manifest.with_suffix(".hash")):
                originals[path.relative_to(game)] = path

    expected_hashes = {}
    live = {}
    for entry in receipt["files"]:
        target = Path(entry["target"]).resolve()
        if not target.is_relative_to(game):
            if entry["role"].startswith("full_text:"):
                continue
            raise ValueError(f"Upstream receipt target is outside the game: {target}")
        backup = upstream / f"{entry['original']}.asset"
        if sha256(target) != entry["patched"] or sha256(backup) != entry["original"]:
            raise ValueError(f"The installed file or backup differs from the upstream receipt: {target}")
        relative = target.relative_to(game)
        originals[relative] = backup
        expected_hashes[relative] = entry["original"]
        live[relative] = entry["patched"]

    for source in receipt["sources"]:
        path = Path(source["path"]).resolve()
        if path.is_relative_to(game):
            relative = path.relative_to(game)
            if sha256(originals.setdefault(relative, path)) != source["sha256"]:
                raise ValueError(f"Original source differs from the upstream receipt: {relative}")
            expected_hashes[relative] = source["sha256"]

    for relative in originals:
        if relative not in live:
            live[relative] = sha256(game / relative)
        expected_hashes.setdefault(relative, live[relative])
    for relative, original in originals.items():
        target = fixture / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(original, target)
        if sha256(target) != expected_hashes[relative]:
            raise ValueError(f"Fixture copy failed hash verification: {relative}")
    return live, receipt_hash


def stage_client_clean(game, fixture, cli, zip_path, target_flags):
    result = subprocess.run(
        [cli, "--json", "inspect", "targets", "--game-dir", game, "--zip", zip_path, *target_flags],
        capture_output=True,
        encoding="utf-8",
    )
    if result.returncode:
        raise RuntimeError(f"inspect targets: {result.stderr.strip()}")
    payload = json.loads(result.stdout)
    live = {}
    for rel_str in payload["files"]:
        relative = Path(rel_str)
        src = game / relative
        digest = sha256(src)
        live[relative] = digest
        target = fixture / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(src, target)
        if sha256(target) != digest:
            raise ValueError(f"Fixture copy failed hash verification: {rel_str}")
    return live, None


def read_sdk_rows(fixture, sdk_keys):
    data = (fixture / "AzurPromiliaJP_Data/resources.assets").read_bytes()
    ja_text_asset_name = b"\x02\x00\x00\x00ja\x00\x00"
    candidates = []
    offset = 0
    while (name := data.find(ja_text_asset_name, offset)) >= 0:
        offset = name + len(ja_text_asset_name)
        size = int.from_bytes(data[offset:offset + 4], "little")
        end = offset + 4 + size
        if end > len(data):
            continue
        try:
            text = data[offset + 4:end].decode("utf-8-sig")
        except UnicodeDecodeError:
            continue
        rows = dict(line.split("=", 1) for line in text.splitlines() if "=" in line)
        if rows.keys() & sdk_keys:
            candidates.append(rows)
    if len(candidates) != 1:
        raise ValueError(f"Expected one Japanese SDK TextAsset, found {len(candidates)}")
    return candidates[0]


def verify(args):
    game = args.game_dir.resolve(strict=True)
    upstream = args.upstream_state.resolve(strict=True) if args.upstream_state else None
    work = args.output.resolve()
    if work.is_relative_to(game) or (upstream is not None and work.is_relative_to(upstream)):
        raise ValueError("Choose a new output directory outside the game and upstream state")
    work.mkdir(parents=True, exist_ok=False)
    fixture = work / "client"
    state = work / "state"
    cache = work / "cache"
    cache.mkdir()
    source_cli = args.cli.resolve(strict=True)
    cli = work / source_cli.name
    shutil.copy2(source_cli, cli)
    cli_hash = sha256(cli)
    if cli_hash != sha256(source_cli):
        raise ValueError("The CLI changed while it was being copied")
    inputs = work / "inputs"
    inputs.mkdir()
    zip_path = inputs / "english-data.zip"
    channel = inputs / "channel.json"
    shutil.copyfile(args.zip, zip_path)
    shutil.copyfile(args.channel, channel)
    steps = {}

    def run(step, *command):
        print(step, flush=True)
        result = subprocess.run([cli, "--json", *command], capture_output=True, encoding="utf-8")
        if result.returncode:
            steps[step] = {"error": result.stderr.strip(), "exit_code": result.returncode}
            raise RuntimeError(f"{step}: {result.stderr.strip()}")
        steps[step] = json.loads(result.stdout)
        return steps[step]

    optional_mods = list_current_optional_mods(zip_path) if args.full else []
    target_flags = []
    if args.full:
        for mod in optional_mods:
            target_flags.extend(["--mod", mod])
    else:
        target_flags.extend(["--no-graphics", "--no-ui-layouts"])
    if args.kibo_hud:
        target_flags.append("--kibo-hud")

    if upstream is not None:
        live, receipt_hash = stage_client_from_upstream(game, upstream, fixture)
    else:
        live, receipt_hash = stage_client_clean(game, fixture, cli, zip_path, target_flags)

    manifest_path = fixture / "manifest.json"
    if (args.full or args.kibo_hud) and not manifest_path.is_file():
        raise ValueError("--full and --kibo-hud require manifest.json in the game directory")

    def check_manifest_sizes(phase):
        if not manifest_path.is_file():
            return None
        diff = run(
            f"manifest_diff_{phase}",
            "inspect", "manifest-diff",
            "--game-dir", fixture,
            "--manifest", manifest_path,
            "--only-present",
            "--fail-on-diff",
        )
        if diff["mismatched"]:
            raise RuntimeError(f"Manifest size mismatch after {phase}: {diff['mismatched']}")
        return diff

    original = fingerprint_tree(fixture)
    game_args = ("--game-dir", fixture, "--state-dir", state)
    apply_args = [*game_args, "--zip", zip_path, "--user-cache-dir", cache]
    if args.full:
        for mod in optional_mods:
            apply_args.extend(["--mod", mod])
        apply_args.extend(["--mob-distance", str(args.mob_distance), "--async-shaders"])
    else:
        apply_args.extend(["--no-graphics", "--no-ui-layouts"])
    if args.kibo_hud:
        apply_args.extend(KIBO_HUD_APPLY_FLAGS)

    report = {
        "cli_sha256": cli_hash,
        "mode": "full" if args.full else "text",
        "staging": "upstream" if upstream is not None else "clean",
        "upstream_receipt_sha256": receipt_hash,
        "optional_mods": optional_mods,
        "kibo_hud": args.kibo_hud,
        "fixture_files": len(original),
        "steps": steps,
    }
    try:
        run("verify_data", "verify-data", "--zip", zip_path, "--channel", channel)
        status = run("inspect_client", "status", *game_args)
        if not status["valid_game_layout"] or status["installed_receipt"] is not None:
            raise RuntimeError("The copied client did not start with a clean patcher state")

        english = run("apply_english", "apply", *apply_args)
        required_nonzero = ["gameplay_replaced", "static_ui_replaced", "startup_replaced", "csv_replaced", "sdk_replaced"]
        if args.full:
            required_nonzero.extend(["ui_layout_fields_patched", "optional_mod_fields_patched", "graphics_replaced"])
        for field in required_nonzero:
            if not english[field]:
                raise RuntimeError(f"English apply produced zero replacements for {field}")
        if args.full and english.get("mob_distance_value") is None:
            raise RuntimeError("Full apply did not set mob_distance_value")
        check_manifest_sizes("apply")

        patched = fingerprint_tree(fixture)
        deployed = fingerprint_tree(cache)
        if args.kibo_hud:
            if not english["kibo_hud_deployed"] or deployed.keys() != KIBO_HUD_FILES:
                raise RuntimeError(f"Unexpected Kibo HUD files after apply: {sorted(deployed)}")
            config = read_json(cache / "CodeRes/HybridCLR/HotfixDlls/ap-kibo-hud.json")
            if config != KIBO_HUD_CONFIG:
                raise RuntimeError(f"The Kibo HUD config does not match the apply flags: {config}")
            report["kibo_hud_files"] = deployed
        run("reapply_english", "apply", *apply_args)
        if fingerprint_tree(fixture) != patched:
            raise RuntimeError("Reapplying the same data changed the patched client bytes")
        if fingerprint_tree(cache) != deployed:
            raise RuntimeError("Reapplying the same data changed the user cache files")
        check_manifest_sizes("reapply")
        report["reapply_byte_identical"] = True

        if args.overlay:
            with ZipFile(zip_path) as files:
                catalog = json.loads(gzip.decompress(files.read("english.catalog.json.gz")))
            sdk_catalog = {entry["key"]: entry for entry in catalog["entries"] if entry["table"] == "sdk"}
            english_sdk = read_sdk_rows(fixture, sdk_catalog.keys())
            hosted = read_json(args.languages)["languages"]

        verified_keys = {}
        for index, source in enumerate(args.overlay):
            overlay = inputs / f"overlay-{index}.json.gz"
            shutil.copyfile(source, overlay)
            with gzip.open(overlay, "rt", encoding="utf-8") as file:
                contents = json.load(file)
            language = contents["language"]
            expected = hosted[language]
            if overlay.stat().st_size != expected["size"] or sha256(overlay) != expected["sha256"]:
                raise ValueError(f"Language pack does not match languages.json: {language}")
            translated = run(f"apply_{language}", "apply", *apply_args, "--lang-pack", overlay)
            current = fingerprint_tree(fixture)
            if translated["language"] != language or current == patched:
                raise RuntimeError(f"Language switch did not change client files: {language}")
            if args.kibo_hud and fingerprint_tree(cache) != deployed:
                raise RuntimeError(f"Language switch changed the Kibo HUD files: {language}")
            check_manifest_sizes(f"apply_{language}")
            applied_sdk = read_sdk_rows(fixture, sdk_catalog.keys())
            for entry in contents["entries"]:
                key = entry["key"]
                if entry["table"] != "sdk" or key not in sdk_catalog:
                    continue
                base = sdk_catalog[key]
                if entry["source_sha256"] != base["source_sha256"]:
                    continue
                reference = hashlib.sha256(base["en"].encode()).hexdigest()
                if entry.get("reference_sha256", reference) != reference:
                    continue
                target = entry["target"]
                english_text = english_sdk.get(key)
                if target and english_text is not None and target != english_text and applied_sdk.get(key) == target:
                    verified_keys[language] = key
                    break
            else:
                raise RuntimeError(f"No expected translated SDK row was found for {language}")
        report["verified_overlay_sdk_keys"] = verified_keys
    finally:
        manifest_restore_ok = True
        try:
            if (state / "gameplay-transaction.json").exists():
                run("recover", "recover", *game_args)
            run("restore", "restore", *game_args)
            check_manifest_sizes("restore")
        except Exception:
            manifest_restore_ok = False
            raise
        finally:
            report["manifest_restore_ok"] = manifest_restore_ok
            report["restore_byte_identical"] = fingerprint_tree(fixture) == original
            report["live_files_unchanged"] = all(sha256(game / rel) == digest for rel, digest in live.items())
            checks = ["restore_byte_identical", "live_files_unchanged", "manifest_restore_ok"]
            if args.kibo_hud:
                # The cache started empty, so restore must also remove the directories apply created.
                report["kibo_hud_removed"] = not any(cache.iterdir())
                checks.append("kibo_hud_removed")
            (work / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        if failed := [check for check in checks if not report[check]]:
            raise RuntimeError(f"File verification failed ({', '.join(failed)}). See {work / 'report.json'}")
    return work / "report.json"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("--game-dir", "--output", "--cli", "--zip", "--channel"):
        parser.add_argument(option, type=Path, required=True)
    parser.add_argument(
        "--upstream-state",
        type=Path,
        default=None,
        help="Optional upstream patcher state directory (omit to stage directly from a clean JP install)",
    )
    parser.add_argument(
        "--full",
        action="store_true",
        help="Full-patch mode: text, UI layouts, graphics, all optional mods, --mob-distance, and --async-shaders",
    )
    parser.add_argument(
        "--mob-distance",
        type=int,
        default=120,
        help="Mob rendering distance increase used in --full mode (default: 120)",
    )
    parser.add_argument(
        "--kibo-hud",
        action="store_true",
        help="Also apply all three Kibo HUD mods and check their hotfix files in an isolated user cache. "
        "Works alone or with --full, which never enables full text (the two features exclude each other). "
        "Cannot be used with --upstream-state",
    )
    parser.add_argument("--languages", type=Path)
    parser.add_argument("--overlay", type=Path, action="append", default=[])
    args = parser.parse_args()
    if args.overlay and args.languages is None:
        parser.error("--overlay requires --languages")
    if args.kibo_hud and args.upstream_state:
        # An upstream receipt lists only the files upstream patched, which may omit the camera prefab archive.
        parser.error("--kibo-hud cannot be combined with --upstream-state")
    try:
        print(verify(args))
    except (OSError, ValueError, RuntimeError) as error:
        parser.exit(1, f"{error}\n")
