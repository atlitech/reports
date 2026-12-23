//! Numbers as .NET formats them, because they are part of messages clients see.

use reports_core::TimeSpan;

/// `TotalSeconds` with the format `0.###`.
pub(crate) fn seconds(span: TimeSpan) -> String {
    let ticks = span.ticks();
    let millis = (ticks.unsigned_abs() + 5_000) / 10_000;
    let sign = if ticks < 0 && millis > 0 { "-" } else { "" };
    let text = format!("{sign}{}.{:03}", millis / 1000, millis % 1000);
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// `double.ToString()` with the invariant culture: the shortest digits that round-trip, in
/// scientific notation outside 1e-4 to 1e15. Also a valid JSON number for finite values.
pub(crate) fn double(value: f64) -> String {
    let magnitude = value.abs();
    if magnitude != 0.0 && !(1e-4..1e15).contains(&magnitude) && value.is_finite() {
        let text = format!("{value:E}");
        let (digits, exponent) = text.split_once('E').unwrap_or((&text, "0"));
        let (sign, exponent) = match exponent.strip_prefix('-') {
            Some(exponent) => ('-', exponent),
            None => ('+', exponent),
        };
        return format!("{digits}E{sign}{exponent:0>2}");
    }
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_have_at_most_three_decimals() {
        for (ticks, expected) in [
            (300_000_000, "30"),
            (2_000_000, "0.2"),
            (12_345_678, "1.235"),
            (625_000, "0.063"),
            (4_000, "0"),
            (1_000_000_000, "100"),
        ] {
            assert_eq!(seconds(TimeSpan::from_ticks(ticks)), expected);
        }
    }

    #[test]
    fn doubles_print_their_shortest_digits() {
        for (value, expected) in [
            (0.0, "0"),
            (11.0, "11"),
            (8.27, "8.27"),
            (0.0001, "0.0001"),
            (0.000_01, "1E-05"),
            (0.000_001_5, "1.5E-06"),
            (1e15, "1E+15"),
            (-2.5, "-2.5"),
        ] {
            assert_eq!(double(value), expected);
            assert!(serde_json::from_str::<f64>(&double(value)).is_ok());
        }
    }
}
