"""Offline signal-to-delivery latency comparison: Python reference vs native Rust core.

Both sides use the same deterministic producer/delivery path and an injected delivery
outcome. The timestamp captured is the sender callback, so the result measures local
processing only. It intentionally excludes polling, WebSocket/TLS transport, and the
real Telegram round trip.
"""

from __future__ import annotations

import asyncio
import json
import os
import subprocess
import sys
import tempfile
import time
from decimal import Decimal
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def _write_config(path: Path) -> None:
    path.write_text(
        """\
mode = "market-risk"
symbols = ["BTC/USDT"]
poll_seconds = 5
max_age_ms = 30000
max_gap_ms = 60000
confirm_ms = 15000
cooldown_ms = 60000

[[rules]]
window_ms = 300000
threshold = "0.01"
recovery = "0.005"
""",
        encoding="utf-8",
    )


def _summarize(values: list[int]) -> dict[str, int]:
    ordered = sorted(values)
    return {
        "count": len(ordered),
        "median_us": round(ordered[len(ordered) // 2] / 1000, 1),
        "p99_us": round(ordered[int(len(ordered) * 0.99)] / 1000, 1),
        "max_us": round(ordered[-1] / 1000, 1),
    }


def measure_python(config_path: Path, db_path: Path, iterations: int, warmup: int) -> dict:
    from crypto_market_monitor.market_data.models import Instrument, Level, MarketKind, OrderBook
    from crypto_market_monitor.market_data.risk_watch import RiskWatch
    from crypto_market_monitor.market_data.risk_watch_config import RiskWatchConfig
    from crypto_market_monitor.notification_store import Outbox
    from crypto_market_monitor.notifications import NotificationService

    config = RiskWatchConfig.load(config_path)
    window_ms = config.rules[0].window_ms

    def make_book(stamp: int) -> OrderBook:
        instrument = Instrument(
            venue="okx",
            symbol="BTC/USDT",
            native_id="BTC-USDT",
            kind=MarketKind.SPOT,
            base="BTC",
            quote="USDT",
        )
        bids = (Level(Decimal("100.5"), Decimal("1")),)
        asks = (Level(Decimal("101.5"), Decimal("1")),)
        return OrderBook(instrument, bids, asks, stamp, stamp, "benchmark")

    async def run() -> list[int]:
        outbox = Outbox(db_path)
        watch = RiskWatch(outbox, config, data_notifications=True)
        captured = [0]

        async def sender(_text: str) -> None:
            nonlocal captured
            captured[0] = time.time_ns()

        service = NotificationService(db_path, sender=sender, interval_ms=0)
        latencies: list[int] = []
        total = warmup + iterations
        for index in range(total):
            signal_ms = time.time_ns() // 1_000_000
            warm_now = signal_ms - config.confirm_ms - 1000
            base_ms = warm_now - window_ms - 100
            with outbox.connect() as db:
                db.executescript(
                    """
                    DELETE FROM notification_outbox;
                    DELETE FROM risk_samples;
                    DELETE FROM risk_state;
                    DELETE FROM risk_health;
                    DELETE FROM bot_b_feed_recovery;
                    DELETE FROM bot_b_price_warmup;
                    INSERT OR REPLACE INTO notification_meta VALUES ('next_send_ms','0');
                    INSERT OR REPLACE INTO notification_meta VALUES ('delivery_lease_ms','0');
                    """
                )
                db.execute(
                    "INSERT INTO risk_samples VALUES ('BTC/USDT', ?, '100')",
                    (base_ms,),
                )
            watch.record(make_book(warm_now), warm_now)
            captured[0] = 0
            started_ns = time.time_ns()
            watch.record(make_book(signal_ms), signal_ms)
            delivered = await service.deliver_once()
            if not delivered or captured[0] == 0:
                raise RuntimeError("Python delivery did not reach the injected sender")
            if index >= warmup:
                latencies.append(captured[0] - started_ns)
        await service.close()
        return latencies

    values = asyncio.run(run())
    return _summarize(values)


def measure_rust(config_path: Path, db_path: Path, iterations: int, warmup: int) -> dict:
    cargo = Path.home() / ".cargo" / "bin" / "cargo.exe"
    if not cargo.exists():
        raise RuntimeError(f"cargo not found at {cargo}")
    toolchain = (
        Path.home()
        / ".rustup"
        / "toolchains"
        / "stable-x86_64-pc-windows-gnu"
        / "lib"
        / "rustlib"
        / "x86_64-pc-windows-gnu"
        / "bin"
        / "self-contained"
    )
    env = os.environ.copy()
    if toolchain.exists():
        env["PATH"] = f"{toolchain};{cargo.parent};{env['PATH']}"
        linker = toolchain / "x86_64-w64-mingw32-gcc.exe"
        if linker.exists():
            env["CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER"] = str(linker)
    cc = ROOT / ".test-tmp" / "rust-bootstrap" / "w64devkit" / "bin" / "gcc.exe"
    ar = ROOT / ".test-tmp" / "rust-bootstrap" / "w64devkit" / "bin" / "ar.exe"
    if cc.exists():
        env["CC"] = str(cc)
    if ar.exists():
        env["AR"] = str(ar)

    payload = json.dumps(
        {
            "config": str(config_path),
            "database": str(db_path),
            "iterations": iterations,
            "warmup": warmup,
        }
    )
    result = subprocess.run(
        [
            str(cargo),
            "run",
            "--quiet",
            "--offline",
            "--release",
            "--example",
            "latency-bench",
        ],
        cwd=ROOT,
        env=env,
        input=payload,
        text=True,
        capture_output=True,
        timeout=600,
    )
    if result.returncode != 0:
        raise RuntimeError(f"cargo latency benchmark failed: {result.stderr.strip()[:4000]}")
    lines = [line for line in result.stdout.splitlines() if line.strip()]
    if not lines:
        raise RuntimeError("cargo latency benchmark produced no output")
    parsed = json.loads(lines[-1])
    emitted = parsed["emitted"]
    if not emitted or not all(emitted):
        raise RuntimeError("Rust delivery did not mark every measured event delivered")
    return _summarize(parsed["latency_ns"])


def main() -> int:
    iterations = int(os.environ.get("LATENCY_ITERATIONS", "200"))
    warmup = int(os.environ.get("LATENCY_WARMUP", "20"))
    with tempfile.TemporaryDirectory(prefix="cmm-latency-", dir=ROOT / ".test-tmp") as tmp:
        tmp_path = Path(tmp)
        config_path = tmp_path / "config.toml"
        _write_config(config_path)
        python = measure_python(config_path, tmp_path / "python.db", iterations, warmup)
        print("python", json.dumps(python))
        rust = measure_rust(config_path, tmp_path / "rust.db", iterations, warmup)
        print("rust", json.dumps(rust))
        speedup = python["median_us"] / rust["median_us"]
        print(
            "median speedup",
            json.dumps(
                {
                    "python_us": python["median_us"],
                    "rust_us": rust["median_us"],
                    "x": round(speedup, 2),
                }
            ),
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
