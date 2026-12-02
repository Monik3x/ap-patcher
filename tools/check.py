"""Canonical repository verification gate.

Runs formatting, clippy, locked workspace tests, and the ignored real data-pack
integration test whenever `.local-re/inputs/english-data.zip` is present.
"""

from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent


def run_step(label: str, cmd: list[str]) -> None:
    print(f"==> {label}: {' '.join(cmd)}", flush=True)
    result = subprocess.run(cmd, cwd=ROOT)
    if result.returncode != 0:
        sys.exit(result.returncode)


def main() -> None:
    run_step("Format check", ["cargo", "fmt", "--all", "--", "--check"])
    run_step(
        "Clippy",
        ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
    )
    run_step("Workspace tests", ["cargo", "test", "--workspace", "--locked"])

    real_zip = ROOT / ".local-re" / "inputs" / "english-data.zip"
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
        )
    else:
        print(
            "==> Skipping real data-pack test (.local-re/inputs/english-data.zip not present)",
            flush=True,
        )

    print("All checks passed.", flush=True)


if __name__ == "__main__":
    main()
