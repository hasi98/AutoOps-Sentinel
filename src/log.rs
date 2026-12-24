//! Log lines in the format of Go's slog TextHandler, which existing log parsers expect.
use std::{fmt::Write as _, io::Write as _};

pub fn write(level: &str, msg: &str, fields: &[(&str, &dyn std::fmt::Display)]) {
    let time = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut line = format!("time={time} level={level} msg={}", quote(msg));
    for (key, value) in fields {
        let _ = write!(line, " {key}={}", quote(&value.to_string()));
    }
    line.push('\n');
    // A closed stdout must not stop the agent.
    let _ = std::io::stdout().lock().write_all(line.as_bytes());
}

fn quote(s: &str) -> String {
    let plain =
        |c: char| !(c.is_whitespace() || c.is_control() || matches!(c, '"' | '=' | '\u{fffd}'));
    if !s.is_empty() && s.chars().all(plain) {
        return s.to_owned();
    }
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `info!("check healthy", "check" => name, "detail" => detail)`
#[macro_export]
macro_rules! info { ($m:expr $(, $k:literal => $v:expr)* $(,)?) => { $crate::log::write("INFO", $m, &[$(($k, &$v)),*]) } }
#[macro_export]
macro_rules! warning { ($m:expr $(, $k:literal => $v:expr)* $(,)?) => { $crate::log::write("WARN", $m, &[$(($k, &$v)),*]) } }
#[macro_export]
macro_rules! error { ($m:expr $(, $k:literal => $v:expr)* $(,)?) => { $crate::log::write("ERROR", $m, &[$(($k, &$v)),*]) } }

#[cfg(test)]
mod tests {
    #[test]
    fn quotes_only_when_needed() {
        assert_eq!(super::quote("root-disk"), "root-disk");
        assert_eq!(super::quote("a b=\"c\"\n"), "\"a b=\\\"c\\\"\\n\"");
        assert_eq!(super::quote(""), "\"\"");
    }
}
