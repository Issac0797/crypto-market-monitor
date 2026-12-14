"""Offline Bot HTML formatter parity: format_bot vs format_event byte-for-byte."""

import argparse
import json
import subprocess
from pathlib import Path

from crypto_market_monitor.bot_templates import format_bot
from crypto_market_monitor.notification_events import NotificationEvent

NOW = 1800000000000


def event(status, details, *, symbol="BTC/USDT", source="okx-spot", event_type="SYSTEM"):
    return {
        "event_id": f"engine:bot-b:fixture:{symbol}:{NOW}",
        "event_type": event_type,
        "source": source,
        "strategy": "btc-eth-price-move-v1",
        "timestamp_ms": NOW,
        "symbol": symbol,
        "status": status,
        "details": {"bot_channel": "B", "expires_ms": NOW + 300000, **details},
        "priority": 1,
        "mode": "MONITOR",
    }


def bodies():
    return [
        event(
            "DATA_UNAVAILABLE",
            {
                "consecutive_failures": 3,
                "error_type": "missing_or_invalid_quote",
                "last_valid_ms": NOW - 30000,
                "outage_duration_ms": 30000,
                "note": "数据缺口不视为正常行情",
            },
            source="okx<spot>&\"'",
        ),
        event(
            "DATA_GAP_REWARMING",
            {"gap_ms": 90000, "last_valid_ms": NOW - 90000},
        ),
        event("DATA_RECOVERED", {"outage_duration_ms": 45000}),
        event(
            "move:300000:ENTERED",
            {
                "window_minutes": 5,
                "change_percent": "4.00",
                "mid_price_usdt": "104.00",
                "baseline_price_usdt": "100.00",
                "baseline_ms": NOW - 300000,
                "severity": 1,
                "direction": "up",
                "threshold_percent": "1.00",
                "confirmation_ms": 30000,
                "note": "行情观察，不是交易信号",
            },
        ),
        event(
            "move:300000:ESCALATED",
            {
                "window_minutes": 5,
                "change_percent": "8.00",
                "mid_price_usdt": "108.00",
                "baseline_price_usdt": "100.00",
                "baseline_ms": NOW - 300000,
                "severity": 2,
                "direction": "up",
                "threshold_percent": "1.00",
                "confirmation_ms": 30000,
            },
        ),
        event(
            "move:900000:RECOVERED",
            {
                "window_minutes": 15,
                "change_percent": "0.20",
                "mid_price_usdt": "100.20",
                "baseline_price_usdt": "100.00",
                "threshold_percent": "5.00",
                "confirmation_ms": 30000,
                "peak_value_percent": "6.00",
                "peak_incomplete": False,
                "episode_duration_ms": 7200000,
                "episode_id": "episode-1",
            },
        ),
        event(
            "BASIS_ENTERED",
            {
                "value_percent": "-0.50",
                "threshold_percent": "1.00",
                "confirmation_ms": 60000,
                "severity": -1,
                "direction": "negative",
                "spot_mid_usdt": "100.00",
                "perp_mid_usdt": "99.50",
                "minimum_side_depth_usdt": "1000",
                "note": "永续/现货中价基差，未扣费用，不是可实现套利收益",
            },
        ),
        event(
            "FUNDING_ENTERED",
            {
                "value_percent": "0.15",
                "threshold_percent": "0.10",
                "confirmation_ms": 60000,
                "severity": 1,
                "direction": "positive",
                "raw_rate_percent": "0.15",
                "actual_interval_hours": "8",
                "next_settlement_ms": NOW + 28800000,
                "positive_rate": "多头支付空头",
                "note": "当前资金费预估；8小时线性等效仅用于比较，不是已结算或保证收益",
            },
        ),
        event(
            "STABLECOIN_ENTERED",
            {
                "value_percent": "0.60",
                "threshold_percent": "0.50",
                "confirmation_ms": 60000,
                "severity": 1,
                "direction": "positive",
                "mid_usd": "1.0000005",
                "bid_usd": "1.0000",
                "ask_usd": "1.0000",
                "quote_route": "bitstamp:USDT/USD",
                "note": "单所美元盘口偏离观察，非全市场脱锚定论；无多源确认",
            },
        ),
        event(
            "USDE_ENTERED",
            {
                "value_percent": "0.60",
                "threshold_percent": "0.50",
                "confirmation_ms": 60000,
                "severity": 1,
                "direction": "positive",
                "mid_usd": "1.0060",
                "bid_usd": "1.0050",
                "ask_usd": "1.0070",
                "quote_route": "bybit:USDE/USDT*bitstamp:USDT/USD",
                "reference_usd": "1",
                "note": "USDe美元参考报价；单所/交叉观察，非全市场定论",
            },
        ),
        event("COMMAND_REPLY", {"reply": "Bot：sampling_partial" + "<b>" * 300}),
        event("UNKNOWN_STATUS", {"value_percent": "1.00", "threshold_percent": "1.00"}),
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    cases = bodies()
    cases.append(
        {
            **event(
                "move:300000:ENTERED",
                {
                    "window_minutes": 5,
                    "change_percent": "4.00",
                    "mid_price_usdt": "104.00",
                    "baseline_price_usdt": "100.00",
                    "threshold_percent": "1.00",
                    "confirmation_ms": 30000,
                },
            ),
            "details": {"bot_channel": "A", "expires_ms": NOW + 300000},
        }
    )
    python = []
    for body in cases:
        encoded = json.dumps(body, sort_keys=True, ensure_ascii=False)
        try:
            python.append(format_bot(NotificationEvent.from_json(encoded)))
        except ValueError as exc:
            python.append({"error": str(exc)})
    run = subprocess.run(
        [str(args.binary)],
        input=json.dumps(cases, ensure_ascii=False),
        text=True,
        encoding="utf-8",
        capture_output=True,
        check=True,
    )
    rust = json.loads(run.stdout)
    assert len(python) == len(rust), "formatter result counts differ"
    for index, (left, right) in enumerate(zip(python, rust, strict=True)):
        assert left == right, f"case {index} differs\nPython: {left!r}\nRust: {right!r}"
    print(f"Formatter parity: {len(cases)} event bodies matched")


if __name__ == "__main__":
    main()
