"""Compare CPU-only transitions; never interpret this as end-to-end alert latency."""

import argparse
import json
import statistics
import subprocess
import time
from dataclasses import asdict
from decimal import Decimal
from pathlib import Path

from crypto_market_monitor.market_data.risk_watch import MoveState, transition
from crypto_market_monitor.market_data.risk_watch_config import MoveRule, RiskWatchConfig


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    config = RiskWatchConfig.load(Path(__file__).resolve().parents[1] / "config/bot-phase4.toml")
    rule = MoveRule(300000, Decimal("0.01"), Decimal("0.005"))
    values = tuple(map(Decimal, ["0", "0.01", "0.02", "-0.03", "0.005", "0.009"]))
    native_times, python_times = [], []
    for _ in range(5):
        result = json.loads(
            subprocess.run(
                [str(args.binary.resolve())],
                capture_output=True,
                text=True,
                check=True,
                timeout=60,
            ).stdout
        )
        native_times.append(result["elapsed_ns"] / result["iterations"])
        state = MoveState()
        start = time.perf_counter_ns()
        for index in range(result["iterations"]):
            state, _ = transition(
                state, values[(index // 4) % 6], rule, 1_800_000_000_000 + index * 15000, config
            )
        python_times.append((time.perf_counter_ns() - start) / result["iterations"])
        assert asdict(state) == result["final_state"], "Benchmark state mismatch"
    print(
        json.dumps(
            {
                "scope": "transition CPU only; excludes I/O, SQLite, confirmation and delivery",
                "iterations_per_run": 1000000,
                "runs": 5,
                "rust_median_ns": statistics.median(native_times),
                "python_median_ns": statistics.median(python_times),
                "ratio": statistics.median(python_times) / statistics.median(native_times),
                "rust_runs_ns": native_times,
                "python_runs_ns": python_times,
            }
        )
    )


if __name__ == "__main__":
    main()
