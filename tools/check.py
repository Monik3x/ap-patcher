"""Canonical repository verification gate.

Runs formatting, clippy, locked workspace tests, and the ignored real data-pack
integration test whenever `.local-re/inputs/english-data.zip` is present.
"""

from pathlib import Path
import os
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent


def run_step(label: str, cmd: list[str], env: dict[str, str] | None = None) -> None:
    print(f"==> {label}: {' '.join(cmd)}", flush=True)
    result = subprocess.run(cmd, cwd=ROOT, env=env)
    if result.returncode != 0:
        sys.exit(result.returncode)


def local_re_dir() -> Path:
    """`.local-re/` is gitignored, so a linked worktree uses the main checkout's copy."""
    own = ROOT / ".local-re"
    if (own / "inputs" / "english-data.zip").is_file():
        return own
    common_dir = subprocess.run(
        ["git", "rev-parse", "--path-format=absolute", "--git-common-dir"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    return Path(common_dir).parent / ".local-re"


def main() -> None:
    run_step("Format check", ["cargo", "fmt", "--all", "--", "--check"])
    run_step(
        "Clippy",
        ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
    )
    run_step("Workspace tests", ["cargo", "test", "--workspace", "--locked"])

    local_re = local_re_dir()
    real_zip = local_re / "inputs" / "english-data.zip"
    if real_zip.is_file():
        run_step(
            "Real data-pack integration test",
            [
                "cargo",
                "test",
                "--workspace",
                "--locked",
                "--test",
                "real_data_pack",
                "--",
                "--ignored",
            ],
            env={**os.environ, "AP_LOCAL_RE": str(local_re)},
        )
    else:
        print(f"==> Skipping real data-pack test ({real_zip} not present)", flush=True)

    print("All checks passed.", flush=True)


if __name__ == "__main__":
    main()
