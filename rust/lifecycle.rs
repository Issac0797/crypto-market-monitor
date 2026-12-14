//! Pure transitions corresponding to risk_watch.transition and bot_lifecycle.evaluate.
use crate::models::{DataError, Result};
use bigdecimal::BigDecimal;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveState {
    pub active: i8,
    pub candidate: i8,
    pub since_ms: i64,
    pub last_alert_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Status {
    Entered,
    Escalated,
    Recovered,
}

#[derive(Debug, Clone)]
pub struct Rule {
    threshold: BigDecimal,
    recovery: BigDecimal,
    confirm_ms: i64,
}
impl Rule {
    pub fn new(threshold: BigDecimal, recovery: BigDecimal, confirm_ms: i64) -> Result<Self> {
        if recovery <= 0 || recovery >= threshold || confirm_ms <= 0 {
            return Err(DataError("invalid hysteresis or confirmation"));
        }
        Ok(Self {
            threshold,
            recovery,
            confirm_ms,
        })
    }
    fn desired(&self, active: i8, value: &BigDecimal) -> i8 {
        let magnitude = value.abs();
        if magnitude >= self.threshold {
            let direction = if value > &BigDecimal::from(0) { 1 } else { -1 };
            let desired = direction
                * if magnitude >= &self.threshold * 2 {
                    2
                } else {
                    1
                };
            if desired * active > 0 && desired.abs() < active.abs() {
                active
            } else {
                desired
            }
        } else if magnitude <= self.recovery {
            0
        } else {
            active
        }
    }
}

/// Legacy transition, including the original entry cooldown behavior.
pub fn transition(
    state: MoveState,
    value: &BigDecimal,
    rule: &Rule,
    stamp: i64,
    cooldown_ms: i64,
) -> (MoveState, Option<Status>) {
    let desired = rule.desired(state.active, value);
    if desired == state.active || desired != state.candidate {
        return (
            MoveState {
                candidate: desired,
                since_ms: stamp,
                ..state
            },
            None,
        );
    }
    if stamp - state.since_ms < rule.confirm_ms
        || state.active == 0 && stamp - state.last_alert_ms < cooldown_ms
    {
        return (state, None);
    }
    let status = if desired == 0 {
        Status::Recovered
    } else if state.active == 0 {
        Status::Entered
    } else {
        Status::Escalated
    };
    (
        MoveState {
            active: desired,
            candidate: desired,
            since_ms: stamp,
            last_alert_ms: stamp,
        },
        Some(status),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Phase {
    Normal,
    Pending,
    Active,
    Recovering,
    Resolved,
    DataStale,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskState {
    pub movement: MoveState,
    pub phase: Phase,
    pub last_ms: i64,
    pub value: Option<BigDecimal>,
    pub context: String,
    pub episode_id: Option<String>,
    pub started_ms: Option<i64>,
    pub peak: Option<BigDecimal>,
    pub unknown_since_ms: Option<i64>,
}
impl Default for RiskState {
    fn default() -> Self {
        Self {
            movement: MoveState::default(),
            phase: Phase::Normal,
            last_ms: 0,
            value: None,
            context: String::new(),
            episode_id: None,
            started_ms: None,
            peak: None,
            unknown_since_ms: None,
        }
    }
}
impl RiskState {
    /// Invalid data retains active risk and cancels pending confirmation.
    pub fn stale(&self, now: i64) -> Self {
        if self.phase == Phase::DataStale {
            return self.clone();
        }
        Self {
            movement: MoveState {
                candidate: self.movement.active,
                since_ms: 0,
                ..self.movement
            },
            phase: Phase::DataStale,
            unknown_since_ms: Some(now),
            ..self.clone()
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evaluate(
        &self,
        key: &str,
        value: &BigDecimal,
        stamp: i64,
        rule: &Rule,
        max_gap_ms: i64,
        context: &str,
        allow_equal_stamp: bool,
    ) -> Result<(Self, Option<Status>)> {
        if stamp <= 0 || max_gap_ms <= 0 {
            return Err(DataError("invalid timing"));
        }
        if stamp < self.last_ms || stamp == self.last_ms && !allow_equal_stamp {
            if stamp == self.last_ms && self.value.as_ref().is_some_and(|v| v != value) {
                return Err(DataError("value changed without new source timestamp"));
            }
            return Ok((self.clone(), None));
        }
        let mut next = self.clone();
        let s = &mut next.movement;
        if self.phase == Phase::DataStale
            || stamp - self.last_ms > max_gap_ms
            || self.context != context
        {
            s.candidate = s.active;
            s.since_ms = 0;
        }
        let desired = rule.desired(s.active, value);
        next.phase = if s.active != 0 {
            Phase::Active
        } else if next.episode_id.is_some() {
            Phase::Resolved
        } else {
            Phase::Normal
        };
        let mut status = None;
        if desired != s.active {
            if s.candidate != desired || s.since_ms == 0 {
                s.candidate = desired;
                s.since_ms = stamp;
            }
            next.phase = if desired == 0 {
                Phase::Recovering
            } else if s.active == 0 {
                Phase::Pending
            } else {
                Phase::Active
            };
            if stamp - s.since_ms >= rule.confirm_ms {
                status = Some(if desired == 0 {
                    Status::Recovered
                } else if s.active == 0 {
                    Status::Entered
                } else {
                    Status::Escalated
                });
                if s.active == 0 {
                    next.episode_id = Some(format!("{key}:{stamp}"));
                    next.started_ms = Some(stamp);
                    next.peak = Some(value.clone());
                }
                *s = MoveState {
                    active: desired,
                    candidate: desired,
                    since_ms: stamp,
                    last_alert_ms: stamp,
                };
                next.phase = if desired == 0 {
                    Phase::Resolved
                } else {
                    Phase::Active
                };
            }
        } else {
            s.candidate = s.active;
            s.since_ms = stamp;
        }
        if (s.active != 0 || status == Some(Status::Recovered))
            && next.peak.as_ref().is_none_or(|v| value.abs() > v.abs())
        {
            next.peak = Some(value.clone());
        }
        next.last_ms = stamp;
        next.value = Some(value.clone());
        next.context = context.to_owned();
        next.unknown_since_ms = None;
        Ok((next, status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::decimal;
    #[test]
    fn stale_never_recovers_and_restarts_confirmation() {
        let rule = Rule::new(decimal("0.01").unwrap(), decimal("0.005").unwrap(), 30000).unwrap();
        let step = |s: &RiskState, v: &str, t| {
            s.evaluate(
                "move:BTC/USDT:300000",
                &decimal(v).unwrap(),
                t,
                &rule,
                45000,
                "300000",
                false,
            )
            .unwrap()
        };
        let (s, event) = step(&RiskState::default(), "0.01", 100000);
        assert_eq!(event, None);
        let (s, event) = step(&s, "0.01", 130000);
        assert_eq!(event, Some(Status::Entered));
        let s = s.stale(140000);
        assert_eq!(s.movement.active, 1);
        let (s, event) = step(&s, "0", 150000);
        assert_eq!(event, None);
        let (s, event) = step(&s, "0", 180000);
        assert_eq!(event, Some(Status::Recovered));
        assert_eq!(s.phase, Phase::Resolved);
    }
    #[test]
    fn duplicate_samples_cannot_confirm_and_changes_are_rejected() {
        let rule = Rule::new(decimal("0.01").unwrap(), decimal("0.005").unwrap(), 30000).unwrap();
        let (s, _) = RiskState::default()
            .evaluate(
                "key",
                &decimal("0.01").unwrap(),
                100000,
                &rule,
                45000,
                "context",
                false,
            )
            .unwrap();
        assert_eq!(
            s.evaluate(
                "key",
                &decimal("0.01").unwrap(),
                100000,
                &rule,
                45000,
                "context",
                false
            )
            .unwrap(),
            (s.clone(), None)
        );
        assert!(
            s.evaluate(
                "key",
                &decimal("0.02").unwrap(),
                100000,
                &rule,
                45000,
                "context",
                false
            )
            .is_err()
        );
    }
}
