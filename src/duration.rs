//! Go-style durations ("1h30m", "1.5s", "-1s"), so existing configs keep working.
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{fmt, str::FromStr, time::Duration};

/// Nanoseconds. Negative values are legal, as in Go, and act as zero when waited on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct GoDuration(pub i64);

impl GoDuration {
    pub const fn secs(s: i64) -> Self {
        Self(s * 1_000_000_000)
    }
    pub fn std(self) -> Duration {
        Duration::from_nanos(self.0.max(0) as u64)
    }
    /// Whole seconds, rounded down.
    pub fn as_secs(self) -> i64 {
        self.0 / 1_000_000_000
    }
}

impl FromStr for GoDuration {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, String> {
        let bad = || format!("invalid duration {raw:?}");
        let (negative, mut rest) = match raw.as_bytes().first() {
            Some(b'-') => (true, &raw[1..]),
            Some(b'+') => (false, &raw[1..]),
            _ => (false, raw),
        };
        if rest == "0" {
            return Ok(Self(0));
        }
        if rest.is_empty() {
            return Err(bad());
        }
        let mut total = 0f64;
        while !rest.is_empty() {
            let end = rest
                .find(|c: char| !c.is_ascii_digit() && c != '.')
                .ok_or_else(|| format!("missing unit in duration {raw:?}"))?;
            let value: f64 = rest[..end].parse().map_err(|_| bad())?;
            rest = &rest[end..];
            let unit_len = rest
                .find(|c: char| c.is_ascii_digit() || c == '.')
                .unwrap_or(rest.len());
            let scale = match &rest[..unit_len] {
                "ns" => 1.0,
                "us" | "µs" | "μs" => 1e3,
                "ms" => 1e6,
                "s" => 1e9,
                "m" => 60e9,
                "h" => 3600e9,
                unit => return Err(format!("unknown unit {unit:?} in duration {raw:?}")),
            };
            total += value * scale;
            rest = &rest[unit_len..];
        }
        if total >= i64::MAX as f64 {
            return Err(bad());
        }
        let nanos = total.round() as i64;
        Ok(Self(if negative { -nanos } else { nanos }))
    }
}

/// Same text as Go's `Duration.String` for whole seconds; sub-second parts print as decimals.
impl fmt::Display for GoDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 < 0 {
            f.write_str("-")?;
        }
        let nanos = self.0.unsigned_abs();
        if nanos > 0 && nanos < 1_000_000_000 {
            return write!(f, "{}ms", nanos as f64 / 1e6);
        }
        let secs = nanos / 1_000_000_000;
        let (h, m) = (secs / 3600, secs / 60 % 60);
        if h > 0 {
            write!(f, "{h}h")?;
        }
        if h > 0 || m > 0 {
            write!(f, "{m}m")?;
        }
        write!(f, "{}s", (nanos % 60_000_000_000) as f64 / 1e9)
    }
}

impl<'de> Deserialize<'de> for GoDuration {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl Serialize for GoDuration {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_like_go() {
        for (raw, nanos) in [
            ("30s", 30_000_000_000),
            ("1h30m", 5_400_000_000_000),
            ("1.5s", 1_500_000_000),
            ("250ms", 250_000_000),
            ("-1s", -1_000_000_000),
            ("0", 0),
        ] {
            assert_eq!(raw.parse::<GoDuration>().unwrap().0, nanos, "{raw}");
        }
        for raw in ["", "5", "s", "1x", "1.2.3s", "-"] {
            assert!(raw.parse::<GoDuration>().is_err(), "{raw}");
        }
    }

    #[test]
    fn prints_like_go() {
        assert_eq!(GoDuration::secs(30).to_string(), "30s");
        assert_eq!(GoDuration::secs(600).to_string(), "10m0s");
        assert_eq!(GoDuration::secs(3600).to_string(), "1h0m0s");
        assert_eq!(GoDuration(1_500_000_000).to_string(), "1.5s");
    }
}
