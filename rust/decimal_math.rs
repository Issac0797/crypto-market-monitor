//! Python Decimal's default 28 significant digits with ties to even.
//! Division rounds the exact integer ratio once, without a binary float or reciprocal.
use crate::models::{DataError, Result};
use bigdecimal::{BigDecimal, Context, RoundingMode};
use num_bigint::BigInt;
use num_traits::{Signed, Zero};

/// Persist Python Decimal's notation, including zero scale and scientific exponents.
pub trait PythonDecimal {
    fn python_string(&self) -> String;
    fn python_normalized(&self) -> String;
}
impl PythonDecimal for BigDecimal {
    fn python_string(&self) -> String {
        let (n, scale) = self.as_bigint_and_exponent();
        let digits = n.abs().to_str_radix(10);
        let sign = if n.is_negative() { "-" } else { "" };
        let adjusted = digits.len() as i64 - 1 - scale;
        if scale >= 0 && adjusted >= -6 {
            let point = digits.len() as i64 - scale;
            if scale == 0 {
                return format!("{sign}{digits}");
            }
            if point > 0 {
                let p = point as usize;
                return format!("{sign}{}.{}", &digits[..p], &digits[p..]);
            }
            return format!("{sign}0.{}{digits}", "0".repeat((-point) as usize));
        }
        let fraction = if digits.len() > 1 {
            format!(".{}", &digits[1..])
        } else {
            String::new()
        };
        format!("{sign}{}{fraction}E{adjusted:+}", &digits[..1])
    }
    fn python_normalized(&self) -> String {
        round(self.clone()).normalized().python_string()
    }
}
fn context() -> Context {
    Context::default()
        .with_prec(28)
        .unwrap()
        .with_rounding_mode(RoundingMode::HalfEven)
}
pub fn add(a: &BigDecimal, b: &BigDecimal) -> BigDecimal {
    round(
        (a + b).with_scale(
            a.as_bigint_and_exponent()
                .1
                .max(b.as_bigint_and_exponent().1),
        ),
    )
}
pub fn sub(a: &BigDecimal, b: &BigDecimal) -> BigDecimal {
    round(
        (a - b).with_scale(
            a.as_bigint_and_exponent()
                .1
                .max(b.as_bigint_and_exponent().1),
        ),
    )
}
pub fn mul(a: &BigDecimal, b: &BigDecimal) -> BigDecimal {
    let (an, as_) = a.as_bigint_and_exponent();
    let (bn, bs) = b.as_bigint_and_exponent();
    round(BigDecimal::new(an * bn, as_ + bs))
}
fn round(value: BigDecimal) -> BigDecimal {
    let (coefficient, _) = value.as_bigint_and_exponent();
    if coefficient.abs().to_str_radix(10).len() > 28 {
        let rounded = context().round_decimal(value);
        let (coefficient, scale) = rounded.as_bigint_and_exponent();
        let excess = coefficient.abs().to_str_radix(10).len().saturating_sub(28);
        rounded.with_scale(scale - excess as i64)
    } else {
        value
    }
}
pub fn div(a: &BigDecimal, b: &BigDecimal) -> Result<BigDecimal> {
    if b.is_zero() {
        return Err(DataError("division by zero"));
    }
    if a.is_zero() {
        return Ok(BigDecimal::new(
            BigInt::from(0),
            a.as_bigint_and_exponent().1 - b.as_bigint_and_exponent().1,
        ));
    }
    let (n, ns) = a.as_bigint_and_exponent();
    let (d, ds) = b.as_bigint_and_exponent();
    let negative = n.is_negative() != d.is_negative();
    let (mut n, mut d) = (n.abs(), d.abs());
    let exponent = n.to_str_radix(10).len() as i64 - d.to_str_radix(10).len() as i64;
    let power = |e: i64| BigInt::from(10).pow(e as u32);
    let smaller = if exponent >= 0 {
        n < &d * power(exponent)
    } else {
        &n * power(-exponent) < d
    };
    let shift = 27 - exponent + i64::from(smaller);
    if shift >= 0 {
        n *= power(shift);
    } else {
        d *= power(-shift);
    }
    let mut q = &n / &d;
    let twice_remainder = (&n % &d) * 2_u8;
    if twice_remainder > d || twice_remainder == d && &q % 2 != BigInt::from(0) {
        q += 1;
    }
    if negative {
        q = -q;
    }
    let mut scale = ns - ds + shift;
    if twice_remainder.is_zero() {
        while scale > ns - ds && (&q % 10_u8).is_zero() {
            q /= 10;
            scale -= 1;
        }
    }
    Ok(BigDecimal::new(q, scale))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::decimal;
    #[test]
    fn division_matches_python_precision_and_half_even() {
        for (a, b, expected) in [
            ("1", "3", "0.3333333333333333333333333333"),
            ("2", "3", "0.6666666666666666666666666667"),
            ("-1", "8", "-0.125"),
            ("1e-50", "2", "5e-51"),
            (
                "1.2345678901234567890123456785",
                "1",
                "1.234567890123456789012345678",
            ),
            (
                "1.2345678901234567890123456795",
                "1",
                "1.234567890123456789012345680",
            ),
        ] {
            assert_eq!(
                div(&decimal(a).unwrap(), &decimal(b).unwrap()).unwrap(),
                decimal(expected).unwrap()
            );
        }
        assert!(div(&BigDecimal::from(1), &BigDecimal::from(0)).is_err());
    }
}
