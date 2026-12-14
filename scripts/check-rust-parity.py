"""Offline differential lifecycle replay against the unchanged Python reference."""

import argparse
import json
import random
import sqlite3
import subprocess
from dataclasses import asdict, replace
from decimal import Decimal
from pathlib import Path

from crypto_market_monitor import bot_lifecycle
from crypto_market_monitor.market_data.risk_watch import MoveState, transition
from crypto_market_monitor.market_data.risk_watch_config import MoveRule, RiskWatchConfig
from crypto_market_monitor.models import DataError

ROOT = Path(__file__).resolve().parents[1]
KEY = "move:BTC/USDT:300000"


def cases():
    rng = random.Random(20261128)
    for legacy in (False, True):
        for _ in range(100):
            stamp = 1_800_000_000_000
            samples = []
            for _ in range(200):
                stamp += rng.choice([0, 10000, 15000, 30000, 60000])
                samples.append(
                    {
                        "value": rng.choice(
                            ["0", "0.0049", "0.005", "0.0099", "0.01", "0.02", "-0.03"]
                        ),
                        "stamp": stamp,
                        "stale": not legacy and rng.randrange(30) == 0,
                        "context": rng.choice(["300000"] * 29 + ["changed"]),
                    }
                )
            yield {
                "threshold": "0.01",
                "recovery": "0.005",
                "confirm_ms": 30000,
                "max_gap_ms": 45000,
                "cooldown_ms": 900000,
                "legacy": legacy,
                "samples": samples,
            }


def reference(case):
    config = RiskWatchConfig.load(ROOT / "config/bot-phase4.toml")
    config = replace(config, confirm_ms=case["confirm_ms"], cooldown_ms=case["cooldown_ms"])
    rule = MoveRule(300000, Decimal(case["threshold"]), Decimal(case["recovery"]))
    state = MoveState()
    result = []
    with sqlite3.connect(":memory:") as db:
        bot_lifecycle.initialize(db)
        for sample in case["samples"]:
            if sample["stale"]:
                bot_lifecycle.stale(db, KEY, sample["stamp"], "replay")
                continue
            value, stamp = Decimal(sample["value"]), sample["stamp"]
            if case["legacy"]:
                state, status = transition(state, value, rule, stamp, config)
                result.append({"state": asdict(state), "status": status})
                continue
            try:
                values, status, _ = bot_lifecycle.evaluate(
                    db,
                    KEY,
                    "move",
                    "BTC/USDT",
                    value,
                    stamp,
                    rule.threshold,
                    rule.recovery,
                    config.confirm_ms,
                    case["max_gap_ms"],
                    sample["context"],
                )
            except DataError:
                result.append({"error": "invalid_data"})
                continue
            row = db.execute("SELECT * FROM bot_b_risks WHERE key=?", (KEY,)).fetchone()
            result.append(
                {
                    "state": asdict(MoveState(*values)),
                    "status": status,
                    "phase": row[3],
                    "episode_id": row[10],
                    "started_ms": row[11],
                    "peak": row[12],
                }
            )
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    replay_cases = list(cases())
    process = subprocess.run(
        [str(args.binary.resolve())],
        input="".join(json.dumps(c) + "\n" for c in replay_cases),
        text=True,
        capture_output=True,
        check=True,
        timeout=120,
    )
    actual = [json.loads(line) for line in process.stdout.splitlines()]
    if len(actual) != len(replay_cases):
        raise AssertionError("Replay result count mismatch")
    for index, (case, observed) in enumerate(zip(replay_cases, actual, strict=True)):
        expected = reference(case)
        for rows in (expected, observed):
            for row in rows:
                if row.get("peak") is not None:
                    row["peak"] = Decimal(row["peak"])
        if observed != expected:
            raise AssertionError(f"Lifecycle parity failed at case {index}")
    print(json.dumps({"cases": len(replay_cases), "samples": 40000, "parity": "passed"}))


if __name__ == "__main__":
    main()
