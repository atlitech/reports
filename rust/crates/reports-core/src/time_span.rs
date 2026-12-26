use std::{fmt, str::FromStr, time::Duration};

const TICKS_PER_SECOND: i64 = 10_000_000;

/// A .NET `TimeSpan`: signed, in 100 ns ticks, with -1 ms standing for "infinite".
///
/// Settings and the `waitTimeoutSeconds` option accept negative values that validation has to see,
/// so [`Duration`] cannot hold them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimeSpan(i64);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("'{0}' is not a valid time span")]
pub struct ParseTimeSpanError(String);

impl TimeSpan {
    pub const ZERO: Self = Self(0);
    pub const INFINITE: Self = Self(-10_000);

    pub const fn from_ticks(ticks: i64) -> Self {
        Self(ticks)
    }

    pub const fn from_secs(seconds: i64) -> Self {
        Self(seconds * TICKS_PER_SECOND)
    }

    pub const fn from_millis(milliseconds: i64) -> Self {
        Self(milliseconds * 10_000)
    }

    /// Like `TimeSpan.FromSeconds(double)`: rounds to the nearest tick, `None` when out of range.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "rounded, and checked to be in range"
    )]
    pub fn from_secs_f64(seconds: f64) -> Option<Self> {
        let ticks = seconds * TICKS_PER_SECOND as f64;
        (ticks.is_finite() && ticks.abs() < i64::MAX as f64).then(|| Self(ticks.round() as i64))
    }

    pub const fn ticks(self) -> i64 {
        self.0
    }

    pub const fn is_infinite(self) -> bool {
        self.0 == Self::INFINITE.0
    }

    /// Below zero and not [`Self::INFINITE`].
    pub const fn is_negative(self) -> bool {
        self.0 < 0 && !self.is_infinite()
    }

    #[expect(clippy::cast_precision_loss, reason = "exact up to 28 years")]
    pub fn as_secs_f64(self) -> f64 {
        self.0 as f64 / TICKS_PER_SECOND as f64
    }

    /// The time to wait, or `None` for no limit. Negative values count as zero.
    pub fn limit(self) -> Option<Duration> {
        if self.is_infinite() {
            return None;
        }
        Some(Duration::from_nanos(
            u64::try_from(self.0).unwrap_or(0).saturating_mul(100),
        ))
    }
}

impl FromStr for TimeSpan {
    type Err = ParseTimeSpanError;

    /// Parses `[-][d.]hh:mm[:ss[.fffffff]]` and plain `d`, as `TimeSpan.Parse` does.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        parse(text.trim()).ok_or_else(|| ParseTimeSpanError(text.to_owned()))
    }
}

fn number(text: &str) -> Option<i64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok())?
}

fn parse(text: &str) -> Option<TimeSpan> {
    let (sign, rest) = text.strip_prefix('-').map_or((1, text), |rest| (-1, rest));
    let mut parts = rest.split(':');
    let first = parts.next()?;
    let remaining: Vec<&str> = parts.collect();
    if remaining.is_empty() {
        return number(first)?
            .checked_mul(86_400 * TICKS_PER_SECOND)
            .map(|t| TimeSpan(sign * t));
    }
    let (days, hours) = match first.split_once('.') {
        Some((days, hours)) => (number(days)?, number(hours)?),
        None => (0, number(first)?),
    };
    let minutes = number(remaining[0])?;
    let (seconds, fraction) = match remaining.len() {
        1 => (0, 0),
        2 => match remaining[1].split_once('.') {
            None => (number(remaining[1])?, 0),
            Some((seconds, digits)) if digits.len() <= 7 => {
                let exponent = u32::try_from(7 - digits.len()).ok()?;
                (number(seconds)?, number(digits)? * 10_i64.pow(exponent))
            }
            Some(_) => return None,
        },
        _ => return None,
    };
    if hours > 23 || minutes > 59 || seconds > 59 {
        return None;
    }
    let ticks = days
        .checked_mul(86_400)?
        .checked_add(hours * 3600 + minutes * 60 + seconds)?
        .checked_mul(TICKS_PER_SECOND)?
        .checked_add(fraction)?;
    Some(TimeSpan(sign * ticks))
}

/// The constant ("c") format, for example `00:00:30` or `1.02:00:00.5000000`.
impl fmt::Display for TimeSpan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ticks = self.0.unsigned_abs();
        let per_second = TICKS_PER_SECOND.unsigned_abs();
        let (seconds, fraction) = (ticks / per_second, ticks % per_second);
        if self.0 < 0 {
            f.write_str("-")?;
        }
        if seconds >= 86_400 {
            write!(f, "{}.", seconds / 86_400)?;
        }
        let (h, m, s) = (seconds / 3600 % 24, seconds / 60 % 60, seconds % 60);
        write!(f, "{h:02}:{m:02}:{s:02}")?;
        if fraction > 0 {
            write!(f, ".{fraction:07}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for TimeSpan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_prints_the_constant_format() {
        for (text, ticks) in [
            ("00:00:30", 300_000_000),
            ("-00:00:00.0010000", -10_000),
            ("1.02:03:04.5000000", 937_845_000_000),
            ("00:01:10", 700_000_000),
        ] {
            let span: TimeSpan = text.parse().unwrap();
            assert_eq!(span.ticks(), ticks, "{text}");
            assert_eq!(span.to_string(), text);
        }
        assert!("-00:00:00.001".parse::<TimeSpan>().unwrap().is_infinite());
        assert_eq!(
            "2".parse::<TimeSpan>().unwrap(),
            TimeSpan::from_secs(172_800)
        );
        for bad in [
            "",
            "x",
            "00:60:00",
            "24:00:00",
            "1:2:3:4:5",
            "00:00:00.12345678",
        ] {
            assert!(bad.parse::<TimeSpan>().is_err(), "{bad}");
        }
    }

    #[test]
    fn limits_waits() {
        assert_eq!(TimeSpan::INFINITE.limit(), None);
        assert_eq!(
            TimeSpan::from_millis(1500).limit(),
            Some(Duration::from_millis(1500))
        );
        assert!(TimeSpan::from_secs(-5).is_negative());
        assert_eq!(TimeSpan::from_secs_f64(-0.001), Some(TimeSpan::INFINITE));
    }
}
