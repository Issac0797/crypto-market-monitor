//! Compact Bot HTML formatter, byte-compatible with Python `bot_templates.format_bot`.
use crate::decimal_math::PythonDecimal;
use bigdecimal::BigDecimal;
use chrono::{Datelike, Timelike};
use serde_json::Value;
use std::str::FromStr;

pub type FormatResult<T> = Result<T, Box<dyn std::error::Error>>;

fn html_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

fn text(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return "历史未记录".to_owned();
    };
    let raw = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    };
    html_escape(&raw.chars().take(180).collect::<String>())
}

fn fixed_places(value: &BigDecimal, places: usize) -> String {
    let mut out = value.with_scale(places as i64).python_string();
    while out.ends_with('0') {
        out.pop();
    }
    if out.ends_with('.') {
        out.pop();
    }
    out
}

fn number(value: Option<&Value>, suffix: &str, places: usize) -> String {
    let Some(value) = value else {
        return "历史未记录".to_owned();
    };
    let raw = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    };
    let parsed = BigDecimal::from_str(&raw).unwrap_or_else(|_| BigDecimal::from(0));
    let rendered = format!("{}{suffix}", fixed_places(&parsed, places));
    html_escape(&rendered)
}

pub(crate) fn time(value: Option<&Value>) -> String {
    let Some(ms) = value.and_then(|v| v.as_i64()) else {
        return "历史未记录".to_owned();
    };
    let Some(dt) = chrono::DateTime::from_timestamp(ms / 1000, 0) else {
        return "历史未记录".to_owned();
    };
    let offset = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let local = dt.with_timezone(&offset);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC+8",
        local.year(),
        local.month(),
        local.day(),
        local.hour(),
        local.minute(),
        local.second()
    )
}

fn python_string_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub(crate) fn python_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => python_string_repr(s),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(python_repr).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", python_string_repr(k), python_repr(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

pub(crate) fn python_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => python_repr(other),
    }
}

fn duration(value: Option<&Value>) -> String {
    let Some(ms) = value.and_then(|v| v.as_i64()) else {
        return "历史未记录".to_owned();
    };
    let seconds = (ms / 1000).max(0);
    format!(
        "{}小时{}分{}秒",
        seconds / 3600,
        seconds % 3600 / 60,
        seconds % 60
    )
}

pub fn format_event(e: &Value) -> FormatResult<String> {
    if e["details"]["bot_channel"].as_str() != Some("B") {
        return Err("Bot formatter refuses another channel".into());
    }
    let d = &e["details"];
    let status = e["status"].as_str().unwrap_or("");
    if status == "COMMAND_REPLY" {
        let reply = d["reply"].as_str().unwrap_or("");
        return Ok(html_escape(&reply.chars().take(1800).collect::<String>()));
    }
    let symbol = text(e.get("symbol"));
    let source = text(e.get("source"));
    if matches!(status, "DATA_UNAVAILABLE" | "DATA_GAP_REWARMING") {
        let default_error = Value::String("数据缺口，窗口重新预热".to_owned());
        let error_type = text(d.get("error_type").or(Some(&default_error)));
        return Ok([
            format!("⚠️ <b>数据异常｜{source}</b>"),
            String::new(),
            format!("📡 受影响标的：{symbol}"),
            format!("❌ 故障原因：{error_type}"),
            format!(
                "⏱ 中断时长：{}",
                duration(d.get("outage_duration_ms").or_else(|| d.get("gap_ms")))
            ),
            format!("🕒 最后有效数据：{}", time(d.get("last_valid_ms"))),
            String::new(),
            "状态：相关监控暂不可用".to_owned(),
        ]
        .join("\n"));
    }
    if status == "DATA_RECOVERED" {
        return Ok([
            format!("✅ <b>数据恢复｜{source}</b>"),
            String::new(),
            format!("⏱ 故障持续：{}", duration(d.get("outage_duration_ms"))),
            format!("🕒 恢复时间：{}", time(e.get("timestamp_ms"))),
            String::new(),
            "状态：监控恢复正常".to_owned(),
        ]
        .join("\n"));
    }
    let kind = if status.starts_with("FUNDING_") {
        "预计资金费率"
    } else if status.starts_with("BASIS_") {
        "现货–永续基差"
    } else if status.starts_with("STABLECOIN_") || status.starts_with("USDE_") {
        "稳定币脱锚风险"
    } else {
        "急涨急跌"
    };
    let value = number(
        d.get("value_percent").or_else(|| d.get("change_percent")),
        "%",
        4,
    );
    if status.ends_with("RECOVERED") {
        let peak_incomplete = d
            .get("peak_incomplete")
            .is_some_and(|v| v.as_bool() == Some(true));
        let peak_label = if peak_incomplete {
            "已记录最大异常（历史不全）"
        } else {
            "期间最大异常"
        };
        return Ok([
            format!("🟢 <b>风险解除｜{kind}｜{symbol}</b>"),
            String::new(),
            format!("📊 当前指标：{value}"),
            format!(
                "📉 {peak_label}：{}",
                number(d.get("peak_value_percent"), "%", 4)
            ),
            format!("⏱ 异常持续：{}", duration(d.get("episode_duration_ms"))),
            format!("🕒 恢复时间：{}", time(e.get("timestamp_ms"))),
            String::new(),
            "状态：已恢复".to_owned(),
        ]
        .join("\n"));
    }
    if !status.ends_with("ENTERED") && !status.ends_with("ESCALATED") {
        return Err("Non-risk Bot broadcast is disabled".into());
    }
    let mut lines = vec![
        format!("🔴 <b>风险预警｜{kind}｜{symbol}</b>"),
        String::new(),
        format!("📊 当前指标：{value}"),
        format!(
            "📍 触发阈值：±{}",
            number(d.get("threshold_percent"), "%", 4)
        ),
        format!("🏦 数据来源：{source}"),
        format!("⏱ 确认时间：{}", duration(d.get("confirmation_ms"))),
        format!("🕒 触发时间：{}", time(e.get("timestamp_ms"))),
    ];
    if status.ends_with("ESCALATED") {
        lines.push("🔺 严重程度升级 / 风险方向变化".to_owned());
    }
    if status.starts_with("BASIS_") {
        lines.push(format!(
            "现货中价：{} USDT",
            number(d.get("spot_mid_usdt"), "", 4)
        ));
        lines.push(format!(
            "永续盘口中价：{} USDT",
            number(d.get("perp_mid_usdt"), "", 4)
        ));
    } else if status.starts_with("FUNDING_") {
        lines.push(format!(
            "预计原始费率：{}",
            number(d.get("raw_rate_percent"), "%", 4)
        ));
        lines.push(format!(
            "实际周期：{}小时；指标为8小时等效",
            number(d.get("actual_interval_hours"), "", 4)
        ));
        lines.push(format!("下次结算：{}", time(d.get("next_settlement_ms"))));
        lines.push(format!(
            "{}；预计值，非已结算",
            text(d.get("positive_rate"))
        ));
    } else if status.starts_with("STABLECOIN_") || status.starts_with("USDE_") {
        lines.push(format!(
            "美元参考价：{} USD",
            number(d.get("mid_usd"), "", 6)
        ));
        lines.push(format!(
            "买 / 卖：{} / {} USD",
            number(d.get("bid_usd"), "", 6),
            number(d.get("ask_usd"), "", 6)
        ));
        let route_default = Value::String(e["source"].as_str().unwrap_or("").to_owned());
        lines.push(format!(
            "报价路径：{}",
            text(d.get("quote_route").or(Some(&route_default)))
        ));
        lines.push("单所/交叉报价观察，非全市场定论".to_owned());
    } else {
        lines.push(format!("窗口：{}分钟", text(d.get("window_minutes"))));
        lines.push(format!(
            "当前 / 起始：{} / {} USDT",
            number(d.get("mid_price_usdt"), "", 4),
            number(d.get("baseline_price_usdt"), "", 4)
        ));
    }
    lines.push(String::new());
    lines.push("状态：异常持续中".to_owned());
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn html_escaping_and_fixed_number_rendering_match_python() {
        assert_eq!(
            html_escape("a<b>&\"'\""),
            "a&lt;b&gt;&amp;&quot;&#x27;&quot;"
        );
        let four = BigDecimal::from_str("4.00").unwrap();
        assert_eq!(fixed_places(&four, 4), "4");
        assert_eq!(
            fixed_places(&BigDecimal::from_str("0.15").unwrap(), 4),
            "0.15"
        );
        assert_eq!(
            fixed_places(&BigDecimal::from_str("-2.000").unwrap(), 4),
            "-2"
        );
        assert_eq!(fixed_places(&BigDecimal::from_str("0").unwrap(), 6), "0");
    }

    #[test]
    fn unavailable_and_recovered_formats_match_python() {
        let unavailable = json!({
            "event_id": "engine:bot-b:health:BTC/USDT:1800000000000",
            "event_type": "SYSTEM",
            "source": "okx-spot",
            "strategy": "btc-eth-price-move-v1",
            "timestamp_ms": 1800000000000_i64,
            "symbol": "BTC/USDT",
            "status": "DATA_UNAVAILABLE",
            "details": {
                "bot_channel": "B",
                "expires_ms": 1800000300000_i64,
                "consecutive_failures": 3,
                "error_type": "missing_or_invalid_quote",
                "last_valid_ms": 1799997000000_i64,
                "outage_duration_ms": 3000,
                "note": "数据缺口不视为正常行情"
            },
            "priority": 1,
            "mode": "MONITOR"
        });
        let text = format_event(&unavailable).unwrap();
        assert!(text.starts_with("⚠️ <b>数据异常｜okx-spot</b>"));
        assert!(text.contains("📡 受影响标的：BTC/USDT"));
        assert!(text.contains("❌ 故障原因：missing_or_invalid_quote"));
        assert!(text.ends_with("状态：相关监控暂不可用"));
    }
}
