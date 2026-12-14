"""Offline notification queue state-machine parity against Python BotNotificationService."""

import argparse
import asyncio
import json
import sqlite3
import subprocess
import tempfile
from contextlib import closing
from pathlib import Path

from crypto_market_monitor.bot_queue import BotNotificationService
from crypto_market_monitor.market_data.risk_watch_config import RiskWatchConfig
from crypto_market_monitor.telegram_transport import TelegramFailure

ROOT = Path(__file__).resolve().parents[1]


def body(event_id, *, expires_ms=9999999999999, status="DATA_RECOVERED", priority=1):
    return json.dumps(
        {
            "event_id": event_id,
            "event_type": "SYSTEM",
            "source": "okx-spot",
            "strategy": "btc-eth-price-move-v1",
            "timestamp_ms": 1800000000000,
            "symbol": "BTC/USDT",
            "status": status,
            "details": {
                "bot_channel": "B",
                "expires_ms": expires_ms,
                "outage_duration_ms": 45000,
            },
            "priority": priority,
            "mode": "MONITOR",
        },
        sort_keys=True,
        ensure_ascii=False,
    )


def row(event_id, *, expires_ms=9999999999999, status="DATA_RECOVERED", priority=1, next_ms=0):
    return {
        "event_id": event_id,
        "body": body(event_id, expires_ms=expires_ms, status=status, priority=priority),
        "priority": priority,
        "state": "pending",
        "attempts": 0,
        "next_ms": next_ms,
        "sent_ms": None,
        "last_error": None,
    }


def scenarios():
    return [
        dict(
            name="single_success",
            seed=[row("e1")],
            meta={},
            steps=[dict(now=1000, sends=True, ok=True, code=0, retry_after=0)],
        ),
        dict(
            name="retry_after",
            seed=[row("e1")],
            meta={},
            steps=[dict(now=1000, sends=True, ok=False, code=429, retry_after=30)],
        ),
        dict(
            name="permanent_failure",
            seed=[row("e1")],
            meta={},
            steps=[dict(now=1000, sends=True, ok=False, code=400, retry_after=0)],
        ),
        dict(
            name="exhausted_premark",
            seed=[dict(row("e1"), attempts=5)],
            meta={},
            steps=[dict(now=1000, sends=False, ok=True, code=0, retry_after=0)],
        ),
        dict(
            name="expiry_scan",
            seed=[
                row("e1", expires_ms=500),
                row("e2", expires_ms=9999999999999),
            ],
            meta={},
            steps=[dict(now=1000, sends=True, ok=True, code=0, retry_after=0)],
        ),
        dict(
            name="batch_of_three",
            seed=[row(f"e{i}") for i in range(1, 4)],
            meta={},
            steps=[dict(now=1000, sends=True, ok=True, code=0, retry_after=0)],
        ),
        dict(
            name="batch_limit",
            seed=[row(f"e{i}") for i in range(1, 6)],
            meta={},
            steps=[dict(now=1000, sends=True, ok=True, code=0, retry_after=0)],
        ),
        dict(
            name="gate_blocked",
            seed=[row("e1")],
            meta={"next_send_ms": "5000"},
            steps=[dict(now=1000, sends=False, ok=True, code=0, retry_after=0)],
        ),
    ]


def python_run(path, config, scenario):
    sends = iter(step for step in scenario["steps"] if step["sends"])

    async def sender(text):
        step = next(sends)
        if step["ok"]:
            return
        raise TelegramFailure(step["retry_after"], error_code=step["code"])

    current = {"now": 0}
    service = BotNotificationService(
        path,
        sender,
        policy=config.reliability,
        clock=lambda: current["now"],
        route="injected-sender",
    )
    with service.outbox.connect() as db:
        for seed in scenario["seed"]:
            db.execute(
                "INSERT INTO notification_outbox(event_id,body,priority,state,attempts,"
                "next_ms,sent_ms,last_error) VALUES (?,?,?,?,?,?,?,?)",
                (
                    seed["event_id"],
                    seed["body"],
                    seed["priority"],
                    seed["state"],
                    seed["attempts"],
                    seed["next_ms"],
                    seed["sent_ms"],
                    seed["last_error"],
                ),
            )
        for key, value in scenario["meta"].items():
            db.execute("INSERT OR REPLACE INTO notification_meta VALUES (?,?)", (key, value))

    async def run():
        for step in scenario["steps"]:
            current["now"] = step["now"]
            await service.deliver_once()

    asyncio.run(run())
    return snapshot(path)


def rust_run(binary, path, config, scenario):
    payload = {
        "config": str(config),
        "database": str(path),
        "seed": scenario["seed"],
        "meta": scenario["meta"],
        "steps": scenario["steps"],
    }
    run = subprocess.run(
        [str(binary)],
        input=json.dumps(payload, ensure_ascii=False),
        text=True,
        encoding="utf-8",
        capture_output=True,
        check=True,
    )
    return json.loads(run.stdout)


def snapshot(path):
    with closing(sqlite3.connect(path)) as db:
        columns = [r[1] for r in db.execute("PRAGMA table_info(notification_outbox)")]
        outbox = sorted(
            [
                dict(zip(columns, r, strict=True))
                for r in db.execute("SELECT * FROM notification_outbox")
            ],
            key=lambda r: json.dumps(r, sort_keys=True),
        )
        meta = {
            key: value
            for key, value in db.execute(
                "SELECT key,value FROM notification_meta "
                "WHERE key IN ('next_send_ms','delivery_lease_ms')"
            )
        }
    return {"outbox": outbox, "meta": meta}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    config = ROOT / "config/bot-phase4.toml"
    risk_config = RiskWatchConfig.load(config)
    with tempfile.TemporaryDirectory(prefix="delivery-parity-") as folder:
        folder = Path(folder)
        for scenario in scenarios():
            left = snapshot_after_python(
                folder / f"{scenario['name']}-py.sqlite", risk_config, scenario
            )
            right = snapshot_after_rust(
                folder / f"{scenario['name']}-rs.sqlite", args.binary.resolve(), config, scenario
            )
            assert left == right, f"{scenario['name']}: {left!r} != {right!r}"
            print(f"{scenario['name']}: {len(scenario['seed'])} rows matched")


def snapshot_after_python(path, config, scenario):
    python_run(path, config, scenario)
    return snapshot(path)


def snapshot_after_rust(path, binary, config, scenario):
    rust_run(binary, path, config, scenario)
    return snapshot(path)


if __name__ == "__main__":
    main()
