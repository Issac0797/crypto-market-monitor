"""Offline metric engine parity: full event bodies, every table, and mixed-runtime restarts."""

import argparse
import json
import sqlite3
import subprocess
import tempfile
from contextlib import closing
from decimal import Decimal
from pathlib import Path

from crypto_market_monitor.market_data.derivative_watch import DerivativeWatch
from crypto_market_monitor.market_data.models import (
    FundingObservation,
    Instrument,
    Level,
    MarketKind,
    OrderBook,
)
from crypto_market_monitor.market_data.risk_watch import RiskWatch
from crypto_market_monitor.market_data.risk_watch_config import RiskWatchConfig
from crypto_market_monitor.market_data.stablecoin_watch import record_stablecoin
from crypto_market_monitor.market_data.usde_watch import record_usde
from crypto_market_monitor.models import DataError
from crypto_market_monitor.notification_store import Outbox

ROOT = Path(__file__).resolve().parents[1]


def samples():
    result = []
    for kind, symbol in [
        ("basis", "BTC/USDT"),
        ("funding", "BTC/USDT:USDT"),
        ("stablecoin", "USDC/USD"),
        ("usde", "USDE/USD"),
    ]:
        stamp = 1800000000000
        values = [
            "0.000",
            "0.01",
            "0.01",
            "0.01",
            "0.03",
            "0.03",
            "0.03",
            "0.001",
            "0.001",
            "0.001",
            "-0.02",
            "-0.02",
            "-0.02",
        ]
        for index, value in enumerate(values * 2):
            stamp += 30000
            row = dict(
                kind=kind,
                symbol=symbol,
                value=value,
                stamp=stamp,
                context="fixture",
                restart=index % 5 == 0,
                versions=[],
            )
            if kind == "usde":
                row["versions"] = [["leg-a", stamp, value], ["leg-b", stamp - 1000, "1"]]
            result.append(row)
            if index in (4, 10):
                result.append(dict(row, stale=True, stamp=stamp + 1))
            if index in (6, 12):
                result.append(dict(row))
                result.append(dict(row, value="0.04"))
            if kind == "usde" and index == 6:
                legs = [["leg-a", stamp, value], ["leg-b", stamp, "1.001"]]
                result.append(dict(row, value="0.015", versions=legs))
                result.append(dict(row, value="0.016", versions=legs))
                result.append(dict(row, stamp=stamp - 1))
    for symbol in ("BTC/USDT", "ETH/USDT"):
        stamp = 1800000000000
        for index in range(160):
            stamp += 90000 if index == 90 else 15000
            price = ["100.00", "101.25", "103.00", "99.99", "95.00"][min(index // 32, 4)]
            row = dict(
                kind="price",
                symbol=symbol,
                value=price,
                stamp=stamp,
                context="fixture",
                restart=index % 23 == 0,
                versions=[],
            )
            result.append(row)
            if index in (24, 65):
                result.extend([dict(row), dict(row, stamp=stamp - 1, value="110")])
    return result


def session_sample(watch, row):
    stamp = row["stamp"]

    def book(venue, symbol, native, price, perp=False):
        base, quote = symbol.split(":")[0].split("/")
        i = Instrument(
            venue,
            symbol,
            native,
            MarketKind.PERPETUAL if perp else MarketKind.SPOT,
            base,
            quote,
            "USDT" if perp else None,
            Decimal(1) if perp else None,
        )
        level = Level(Decimal(price), Decimal("10000"))
        return OrderBook(i, (level,), (level,), stamp, stamp, "offline")

    for base in ("BTC", "ETH"):
        spot = book("okx", f"{base}/USDT", f"{base}-USDT", "100.00")
        perp = book(
            "okx", f"{base}/USDT:USDT", f"{base}-USDT-SWAP", Decimal(row["value"]) * 100, True
        )
        watch.watcher.record(spot, stamp)
        watch.record_basis(spot, perp, stamp)
        watch.record_funding(
            FundingObservation(
                perp.instrument,
                Decimal("0.0015"),
                28800000,
                stamp + 28800000,
                stamp,
                stamp,
                "offline",
            ),
            stamp,
        )
        watch.watcher.feed_health(f"{base}/USDT", True, stamp)
        watch.watcher.feed_health(
            f"basis:{base}/USDT", True, stamp, source="okx-public", error_type=""
        )
        watch.watcher.feed_health(f"funding:{base}/USDT:USDT", True, stamp, source="okx-perpetual")
    conversion = book("bitstamp", "USDT/USD", "usdtusd", "1.0000")
    record_stablecoin(watch, conversion, stamp)
    record_stablecoin(watch, book("bitstamp", "USDC/USD", "usdcusd", row["value"]), stamp)
    for symbol in ("USDT/USD", "USDC/USD"):
        watch.watcher.feed_health(f"stablecoin:{symbol}", True, stamp, source="bitstamp-public")
    direct = (
        book("kraken", "USDE/USD", "USDEUSD", row["value"]) if row["context"] == "direct" else None
    )
    usde = record_usde(
        watch,
        direct,
        book("bybit", "USDE/USDT", "USDEUSDT", row["value"]),
        conversion,
        stamp,
    )
    watch.watcher.feed_health("usde:USDE/USD", True, stamp, source=usde["source"])
    watch.watcher.prune(stamp)


def python_run(path, config_path, rows):
    config = RiskWatchConfig.load(config_path)

    def open_watch():
        return DerivativeWatch(RiskWatch(Outbox(path), config, data_notifications=False))

    watch = open_watch()
    results = []
    for row in rows:
        if row["restart"]:
            watch = open_watch()
        kind = row["kind"]
        if kind == "session":
            session_sample(watch, row)
            results.append({"processed": True})
            continue
        if kind == "price":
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
            results.append({"events": watch.watcher.record(book, row["stamp"])})
            continue
        if row.get("stale"):
            watch.invalidate(kind, row["symbol"], row["stamp"])
            results.append({"stale": True})
            continue
        rule = getattr(config, kind)
        if kind == "usde":
            rule = rule.rule
        try:
            count = watch._record(
                kind,
                row["symbol"],
                Decimal(row["value"]),
                row["stamp"],
                row["context"],
                rule,
                {"fixture": "metric"},
                source="offline-replay",
                source_versions=tuple(map(tuple, row["versions"])),
            )
            results.append({"events": count})
        except DataError:
            results.append({"error": "rejected"})
    return results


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
            # Exact persisted bytes, including JSON bodies and Decimal strings.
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
    parser.add_argument("--quotes", action="store_true")
    args = parser.parse_args()
    config = ROOT / "config/bot-phase4.toml"
    rows = samples()
    if args.quotes:
        rows = [
            dict(
                kind="session",
                symbol="all",
                value=["0.9900", "0.9700", "1.0000"][i // 8],
                stamp=1800000000000 + i * 15000,
                context="direct" if i < 12 else "cross",
                restart=i % 5 == 0,
                versions=[],
            )
            for i in range(24)
        ]
    with tempfile.TemporaryDirectory(prefix="engine-parity-") as folder:
        paths = [Path(folder) / name for name in ("python.sqlite", "rust.sqlite", "mixed.sqlite")]
        expected = python_run(paths[0], config, rows)
        actual = rust_run(args.binary.resolve(), paths[1], config, rows)
        assert actual == expected, "transition results differ"
        left, right = snapshot(paths[0]), snapshot(paths[1])
        compare(left, right)
        pivots = (5, 9, 17) if args.quotes else (17, 47, 97, 166, 208, 250, 337, 402)
        for pivot in pivots:
            for reverse in (False, True):
                mixed = Path(folder) / f"mixed-{pivot}-{reverse}.sqlite"
                first = (
                    python_run
                    if not reverse
                    else lambda p, c, r: rust_run(args.binary.resolve(), p, c, r)
                )
                second = (
                    python_run
                    if reverse
                    else lambda p, c, r: rust_run(args.binary.resolve(), p, c, r)
                )
                outcomes = first(mixed, config, rows[:pivot])
                outcomes += second(mixed, config, rows[pivot:])
                assert outcomes == expected, f"restart results differ at {pivot}, reverse={reverse}"
                assert snapshot(mixed) == left, (
                    f"restart tables differ at {pivot}, reverse={reverse}"
                )
        event_count = len(left["notification_outbox"])
        assert event_count > 0
        print(
            f"Engine parity: {len(rows)} observations, {len(left)} tables, "
            f"{event_count} exact event bodies, "
            f"{len(pivots) * 2} bidirectional restart cases passed"
        )


if __name__ == "__main__":
    main()
