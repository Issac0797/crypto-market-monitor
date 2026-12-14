"""Offline feed-health and gap-rewarming parity: exact event bodies and every state table."""

import argparse
import json
import sqlite3
import subprocess
import tempfile
from contextlib import closing
from decimal import Decimal
from pathlib import Path

from crypto_market_monitor.market_data.derivative_watch import DerivativeWatch
from crypto_market_monitor.market_data.models import Instrument, Level, MarketKind, OrderBook
from crypto_market_monitor.market_data.risk_watch import RiskWatch
from crypto_market_monitor.market_data.risk_watch_config import RiskWatchConfig
from crypto_market_monitor.notification_store import Outbox

ROOT = Path(__file__).resolve().parents[1]
NOW = 1800000000000


def health_rows():
    rows = []
    # Ramp into DATA_UNAVAILABLE, then a recovery window longer than data_recovery_ms.
    for index in range(20):
        rows.append(
            dict(
                kind="health",
                symbol="BTC/USDT",
                value="",
                stamp=NOW + index * 15000,
                context="fixture",
                data_notifications=True,
                good=False,
                source="okx-spot",
                error_type="missing_or_invalid_quote",
            )
        )
    for index in range(5):
        rows.append(
            dict(
                kind="health",
                symbol="BTC/USDT",
                value="",
                stamp=NOW + 300000 + index * 15000,
                context="fixture",
                data_notifications=True,
                good=True,
                source="okx-spot",
                error_type="",
            )
        )
    # A second feed never reaches recovery, then alternates to exercise the window.
    for index, good in enumerate([False, False, False, True, True, False, False, False, True]):
        rows.append(
            dict(
                kind="health",
                symbol="usde:USDE/USD",
                value="",
                stamp=NOW + index * 15000,
                context="fixture",
                data_notifications=True,
                good=good,
                source="kraken / bybit / bitstamp",
                error_type="" if good else "cross_route_stale",
            )
        )
    return rows


def gap_rows():
    def price(stamp):
        return dict(
            kind="price",
            symbol="BTC/USDT",
            value="100.00",
            stamp=stamp,
            context="fixture",
            data_notifications=True,
        )

    rows = [price(NOW)]
    for gap in (60000, 120000, 180000):
        rows.append(dict(price(NOW + gap), restart=True))
    for stamp in range(195000, 1080001, 15000):
        rows.append(price(NOW + stamp))
    rows.append(price(NOW + 1140000))
    return rows


def python_health(path, config, rows):
    def open_watch():
        watch = RiskWatch(Outbox(path), config, data_notifications=True)
        DerivativeWatch(watch)  # Match Rust schema; no metric rows are produced.
        return watch

    watch = open_watch()
    for row in rows:
        if row.get("restart"):
            watch = open_watch()
        watch.feed_health(
            row["symbol"],
            row["good"],
            row["stamp"],
            source=row["source"],
            error_type=row["error_type"],
        )


def python_gap(path, config, rows):
    def open_watch():
        watch = RiskWatch(Outbox(path), config, data_notifications=True)
        DerivativeWatch(watch)
        return watch

    watch = open_watch()
    for row in rows:
        if row.get("restart"):
            watch = open_watch()
        instrument = Instrument(
            "okx",
            row["symbol"],
            row["symbol"].replace("/", "-"),
            MarketKind.SPOT,
            row["symbol"].split("/")[0],
            "USDT",
        )
        level = Level(Decimal(row["value"]), Decimal("100"))
        book = OrderBook(instrument, (level,), (level,), row["stamp"], row["stamp"], "offline")
        watch.record(book, row["stamp"])


def rust_run(binary, path, config, rows):
    run = subprocess.run(
        [str(binary)],
        input=json.dumps(dict(config=str(config), database=str(path), samples=rows)),
        text=True,
        capture_output=True,
        check=True,
    )
    return json.loads(run.stdout)


def snapshot(path):
    with closing(sqlite3.connect(path)) as db:
        tables = [
            r[0]
            for r in db.execute("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        ]
        result = {}
        for table in tables:
            assert table.replace("_", "").isalnum()
            rows = db.execute(f'SELECT * FROM "{table}"').fetchall()
            columns = [r[1] for r in db.execute(f'PRAGMA table_info("{table}")')]
            result[table] = sorted(
                [dict(zip(columns, row, strict=True)) for row in rows],
                key=lambda r: json.dumps(r, sort_keys=True),
            )
        return result


def compare(left, right, path="database"):
    if left == right:
        return
    if isinstance(left, dict) and isinstance(right, dict):
        assert left.keys() == right.keys(), f"{path}: keys differ"
        for key in sorted(left):
            compare(left[key], right[key], f"{path}.{key}")
    elif isinstance(left, list) and isinstance(right, list):
        assert len(left) == len(right), f"{path}: row counts {len(left)} != {len(right)}"
        for index, (a, b) in enumerate(zip(left, right, strict=True)):
            compare(a, b, f"{path}[{index}]")
    elif path.endswith(".body"):
        compare(json.loads(left), json.loads(right), path)
        raise AssertionError(f"{path}: JSON encoding differs")
    else:
        raise AssertionError(f"{path}: {left!r} != {right!r}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    config = ROOT / "config/bot-phase4.toml"
    risk_config = RiskWatchConfig.load(config)
    with tempfile.TemporaryDirectory(prefix="health-parity-") as folder:
        folder = Path(folder)
        for name, python_runner, rows in [
            ("health", python_health, health_rows()),
            ("gap", python_gap, gap_rows()),
        ]:
            left_path = folder / f"{name}-python.sqlite"
            right_path = folder / f"{name}-rust.sqlite"
            python_runner(left_path, risk_config, rows)
            rust_run(args.binary.resolve(), right_path, config, rows)
            left, right = snapshot(left_path), snapshot(right_path)
            compare(left, right, name)
            bodies = [
                json.loads(r["body"])
                for r in left["notification_outbox"]
                if r["body"].startswith("{")
            ]
            print(f"{name}: {len(rows)} observations, {len(bodies)} event bodies matched")


if __name__ == "__main__":
    main()
