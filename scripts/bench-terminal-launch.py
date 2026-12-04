#!/usr/bin/env python3
"""U5: click the real sidebar launch control and time an interactive Bash pane."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
REPORT_ENV = "COTERM_TAURI_E2E_RESULT"


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runs", type=int, default=10)
    parser.add_argument("--median-budget-ms", type=float, default=500.0)
    parser.add_argument("--skip-build", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not 1 <= args.runs <= 100:
        parser.error("--runs must be between 1 and 100")
    if args.median_budget_ms <= 0:
        parser.error("--median-budget-ms must be positive")
    return args


def run_checked(command: list[str], cwd: Path = ROOT) -> None:
    print(f"+ {' '.join(command)}", flush=True)
    subprocess.run(command, cwd=cwd, check=True)


def stop_process(process: subprocess.Popen[str]) -> None:
    if process.poll() is not None:
        process.wait()
        return
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        process.wait(timeout=5)
        return
    except subprocess.TimeoutExpired:
        pass
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    process.wait(timeout=5)


def main() -> int:
    if not os.environ.get("DISPLAY"):
        xvfb_run = shutil.which("xvfb-run")
        if xvfb_run is None:
            raise SystemExit("DISPLAY is unavailable and xvfb-run is not installed")
        os.execvp(
            xvfb_run,
            [xvfb_run, "-a", sys.executable, "-I", str(Path(__file__).resolve()), *sys.argv[1:]],
        )

    args = parse_args()
    if not args.skip_build:
        run_checked(["npm", "run", "renderer:build"])
        run_checked([
            "cargo", "build", "--release", "--manifest-path", "src-tauri/Cargo.toml",
            "--bin", "coterm", "--features", "tauri/custom-protocol",
        ])
    binary = ROOT / "target/release/coterm"
    if not binary.is_file():
        raise SystemExit(f"Missing Coterm executable: {binary}")

    (ROOT / ".tmp").mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="u5-launch-benchmark.", dir=ROOT / ".tmp"))
    workspace = work / "workspace"
    user_data = work / "user-data"
    home = work / "home"
    for directory in (workspace, user_data, home):
        directory.mkdir(parents=True)
    report_path = work / "launch-benchmark.json"
    log_path = work / "coterm.log"
    environment = os.environ.copy()
    environment.update({
        "GDK_BACKEND": "x11",
        "LIBGL_ALWAYS_SOFTWARE": "1",
        "WEBKIT_DISABLE_COMPOSITING_MODE": "1",
        "WEBKIT_DISABLE_DMABUF_RENDERER": "1",
        "SHELL": "/bin/bash",
        "HOME": str(home),
        "COTERM_USER_DATA_DIR": str(user_data),
        "COTERM_TAURI_E2E_WORKSPACE": str(workspace),
        REPORT_ENV: str(report_path),
        "COTERM_TAURI_E2E_SCENARIO": "launch-benchmark",
        "COTERM_TAURI_E2E_LAUNCH_RUNS": str(args.runs),
    })

    with log_path.open("w", encoding="utf-8") as log:
        process = subprocess.Popen(
            [str(binary)], cwd=ROOT, env=environment, stdout=log,
            stderr=subprocess.STDOUT, start_new_session=True, text=True,
        )
        try:
            deadline = time.monotonic() + 180
            while time.monotonic() < deadline:
                if report_path.is_file():
                    break
                if process.poll() is not None:
                    raise RuntimeError(f"Coterm exited with status {process.returncode}; see {log_path}")
                time.sleep(0.05)
            else:
                raise TimeoutError(f"Timed out waiting for the launch benchmark; see {log_path}")
            report = json.loads(report_path.read_text(encoding="utf-8"))
        finally:
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                stop_process(process)

    if report.get("ok") is not True:
        raise RuntimeError(f"Launch scenario failed: {report.get('error')}; see {log_path}")
    benchmark = report.get("launchBenchmark")
    samples = benchmark.get("runs") if isinstance(benchmark, dict) else None
    if not isinstance(samples, list) or len(samples) != args.runs:
        raise RuntimeError(f"Expected {args.runs} launch samples, got {samples!r}")
    interactive = [sample["interactiveMs"] for sample in samples]
    confirmed = [sample["confirmedMs"] for sample in samples]
    if any(type(value) not in (int, float) or value < 0 for value in interactive + confirmed):
        raise RuntimeError(f"Invalid timing samples: {samples!r}")
    median_interactive = statistics.median(interactive)
    median_confirmed = statistics.median(confirmed)
    result = {
        "ok": median_interactive < args.median_budget_ms,
        "runs": samples,
        "medianInteractiveMs": median_interactive,
        "medianConfirmedMs": median_confirmed,
        "medianBudgetMs": args.median_budget_ms,
        "measuredAtUtc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "workDir": str(work),
    }
    destination = ROOT / "target/u5-terminal-launch-benchmark.json"
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print("Interactive launch times (ms): " + ", ".join(f"{value:.1f}" for value in interactive))
    print("Input/output confirmation times (ms): " + ", ".join(f"{value:.1f}" for value in confirmed))
    print(f"Report: {destination}")
    if median_interactive >= args.median_budget_ms:
        print(
            f"FAIL: interactive median {median_interactive:.1f} ms is not below "
            f"{args.median_budget_ms:g} ms",
            file=sys.stderr,
        )
        return 1
    print(
        f"PASS: {args.runs} real sidebar launches; interactive median "
        f"{median_interactive:.1f} ms < {args.median_budget_ms:g} ms; "
        f"input/output confirmation median {median_confirmed:.1f} ms."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
