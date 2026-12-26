//! Reads crontabs: when each line runs next, and which program it runs.
//!
//! Commands often hold passwords, so nothing here returns any part of one except the file name of
//! the program. When that is not certain, there is no name at all.
use chrono::{
    DateTime, Datelike, MappedLocalTime, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Timelike,
};

/// Long enough to find any 29 February.
const MAX_DAYS: usize = 9 * 366;
const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// The five fields, as one bit for each value.
#[derive(Debug, Clone, PartialEq)]
pub struct Schedule {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// The hour field starts with "*", so the job follows the clock through changes of it.
    every_hour: bool,
    /// Neither the day nor the weekday field starts with "*", so either one is enough.
    either_day: bool,
}

struct Field {
    bits: u64,
    star: bool,
    /// Written in a way that not every cron understands the same.
    unsure: bool,
}

/// None when it is not valid.
fn field(text: &str, min: u32, max: u32, names: &[&str]) -> Option<Field> {
    let value = |text: &str| {
        let named = names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(text));
        // Months count from 1, days from 0.
        let named = named
            .and_then(|at| u32::try_from(at).ok())
            .map(|at| at + min);
        let digits = (1..=2).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit());
        named
            .or_else(|| text.parse().ok().filter(|_| digits))
            .filter(|n| (min..=max).contains(n))
    };
    let mut field = Field {
        bits: 0,
        star: text.starts_with('*'),
        unsure: false,
    };
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, Some(step.parse::<u32>().ok().filter(|n| *n > 0)?)),
            None => (part, None),
        };
        let (from, to) = if range == "*" {
            (min, max)
        } else if let Some((from, to)) = range.split_once('~') {
            // A random time, chosen anew when cron starts.
            field.unsure = true;
            (value(from)?, value(to)?)
        } else if let Some((from, to)) = range.split_once('-') {
            (value(from)?, value(to)?)
        } else {
            field.unsure |= step.is_some();
            (value(range)?, value(range)?)
        };
        field.unsure |= from > to;
        let step = usize::try_from(step.unwrap_or(1)).ok()?;
        for n in (from..=to).step_by(step) {
            field.bits |= 1 << n;
        }
    }
    Some(field)
}

fn has(bits: u64, n: u32) -> bool {
    bits >> n & 1 == 1
}

impl Schedule {
    /// The outer None means not valid, the inner one valid but not certain.
    fn parse(fields: [&str; 5]) -> Option<Option<Self>> {
        let [minutes, hours, days, months, weekdays] = [
            field(fields[0], 0, 59, &[])?,
            field(fields[1], 0, 23, &[])?,
            field(fields[2], 1, 31, &[])?,
            field(fields[3], 1, 12, &MONTHS)?,
            field(fields[4], 0, 7, &DAYS)?,
        ];
        let all = [&minutes, &hours, &days, &months, &weekdays];
        let sure = !all.iter().any(|field| field.unsure);
        Some(sure.then_some(Self {
            minutes: minutes.bits,
            hours: hours.bits,
            days: days.bits,
            months: months.bits,
            // 7 is Sunday too.
            weekdays: weekdays.bits | weekdays.bits >> 7 & 1,
            every_hour: hours.star,
            either_day: !days.star && !weekdays.star,
        }))
    }

    fn on(&self, date: NaiveDate) -> bool {
        let day = has(self.days, date.day());
        let weekday = has(self.weekdays, date.weekday().num_days_from_sunday());
        has(self.months, date.month())
            && if self.either_day {
                day || weekday
            } else {
                day && weekday
            }
    }

    fn at(&self, time: NaiveDateTime) -> bool {
        self.on(time.date()) && has(self.hours, time.hour()) && has(self.minutes, time.minute())
    }

    /// The first time after `after`, on a clock that never changes.
    fn next_plain(&self, after: NaiveDateTime) -> Option<NaiveDateTime> {
        let mut date = after.date();
        let mut from = (after.hour(), after.minute() + 1);
        for _ in 0..MAX_DAYS {
            if self.on(date) {
                let hours = (from.0..24).filter(|hour| has(self.hours, *hour));
                let time = hours
                    .flat_map(|hour| {
                        let start = if hour == from.0 { from.1 } else { 0 };
                        (start..60).map(move |minute| (hour, minute))
                    })
                    .find(|(_, minute)| has(self.minutes, *minute));
                if let Some((hour, minute)) = time {
                    return date.and_hms_opt(hour, minute, 0);
                }
            }
            date = date.succ_opt()?;
            from = (0, 0);
        }
        None
    }

    /// The next run in unix seconds. When the clock jumps ahead, a job at a skipped hour runs right
    /// after the jump. When it goes back, a job at a repeated hour runs once. Jobs that run every
    /// hour, or every few minutes, just follow the clock.
    pub fn next<Tz: TimeZone>(&self, after: &DateTime<Tz>) -> Option<i64> {
        let zone = after.timezone();
        if self.every_hour {
            // Minute by minute in real time, past any change of the clock nearby.
            let start = after.timestamp().div_euclid(60) * 60;
            for minute in 1..=180 {
                let time = start + minute * 60;
                let local = zone.timestamp_opt(time, 0).single()?.naive_local();
                if self.at(local) {
                    return Some(time);
                }
            }
        }
        let mut plain = after.naive_local();
        // More than one only when the clock changes.
        for _ in 0..200 {
            plain = self.next_plain(plain)?;
            let time = match zone.from_local_datetime(&plain) {
                MappedLocalTime::Single(time) => Some(time),
                MappedLocalTime::Ambiguous(first, _) => Some(first),
                MappedLocalTime::None if self.every_hour => None,
                MappedLocalTime::None => (1..=180).find_map(|minutes| {
                    zone.from_local_datetime(&(plain + TimeDelta::minutes(minutes)))
                        .earliest()
                }),
            };
            if let Some(time) = time.filter(|time| time > after) {
                return Some(time.timestamp());
            }
        }
        None
    }

    /// The longest time between two of the next runs, in seconds.
    pub fn period(&self, after: NaiveDateTime) -> Option<i64> {
        let mut before = self.next_plain(after)?;
        let mut longest = 0;
        for _ in 0..10 {
            let next = self.next_plain(before)?;
            longest = longest.max((next - before).num_seconds());
            before = next;
        }
        Some(longest)
    }
}

pub struct Line {
    /// As written.
    pub schedule: String,
    /// None when it can't be known, such as "@reboot".
    pub times: Option<Schedule>,
    /// Runs by another clock than this server's.
    pub other_zone: bool,
    /// Only in files that have this column.
    pub user: Option<String>,
    /// Never show this: it can hold secrets.
    pub command: String,
}

#[derive(Default)]
pub struct Table {
    pub lines: Vec<Line>,
    /// How many lines make no sense.
    pub skipped: usize,
}

/// `known_user` keeps a line that lacks its user from being misread: then the next word would be
/// taken for the program, while it is an argument.
pub fn parse(text: &str, user_column: bool, known_user: &dyn Fn(&str) -> bool) -> Table {
    let mut table = Table::default();
    let mut other_zone = false;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = variable(line) {
            other_zone |= name == "CRON_TZ";
            continue;
        }
        match entry(line, user_column, known_user) {
            Some(line) => table.lines.push(Line { other_zone, ..line }),
            None => table.skipped += 1,
        }
    }
    table
}

/// The name in a line such as `MAILTO = root`.
fn variable(line: &str) -> Option<&str> {
    let (name, _) = line.split_once('=')?;
    let name = name.trim().trim_matches(['"', '\'']);
    is_identifier(name).then_some(name)
}

fn is_identifier(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Takes the first word off.
fn word<'a>(rest: &mut &'a str) -> Option<&'a str> {
    let text = rest.trim_start();
    let end = text.find([' ', '\t']).unwrap_or(text.len());
    let (word, after) = text.split_at(end);
    *rest = after.trim_start();
    (!word.is_empty()).then_some(word)
}

fn entry(line: &str, user_column: bool, known_user: &dyn Fn(&str) -> bool) -> Option<Line> {
    // In some versions a dash in front means: don't log this.
    let mut rest = line.strip_prefix('-').unwrap_or(line);
    let (schedule, times) = if rest.starts_with('@') {
        let name = word(&mut rest)?.to_ascii_lowercase();
        let fields = match name.as_str() {
            "@reboot" => None,
            "@yearly" | "@annually" => Some(["0", "0", "1", "1", "*"]),
            "@monthly" => Some(["0", "0", "1", "*", "*"]),
            "@weekly" => Some(["0", "0", "*", "*", "0"]),
            "@daily" | "@midnight" => Some(["0", "0", "*", "*", "*"]),
            "@hourly" => Some(["0", "*", "*", "*", "*"]),
            _ => return None,
        };
        (name, fields.and_then(Schedule::parse).flatten())
    } else {
        let mut fields = [""; 5];
        for field in &mut fields {
            *field = word(&mut rest)?;
        }
        (fields.join(" "), Schedule::parse(fields)?)
    };
    let user = if user_column {
        let user = word(&mut rest)?;
        if !known_user(user) {
            return None;
        }
        Some(user.to_owned())
    } else {
        None
    };
    (!rest.is_empty()).then(|| Line {
        schedule,
        times,
        other_zone: false,
        user,
        command: rest.to_owned(),
    })
}

// ---- which program a command runs ----

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    /// Such as "&&" or "|".
    Operator(String),
}

/// Splits a shell command into words. Stops early at anything it does not fully understand, so
/// what it returns is always read right.
fn tokens(command: &str) -> Vec<Token> {
    let mut tokens = vec![];
    let mut word: Option<String> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => tokens.extend(word.take().map(Token::Word)),
            '\'' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return tokens,
                    }
                }
            }
            '"' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => word.extend(chars.next()),
                        Some('`') | None => return tokens,
                        Some('$') if chars.peek() == Some(&'(') => return tokens,
                        Some(c) => word.push(c),
                    }
                }
            }
            '\\' => match chars.next() {
                Some(c) => word.get_or_insert_default().push(c),
                None => return tokens,
            },
            // Cron sends the rest to the program as input.
            '%' => break,
            '`' | '\n' => return tokens,
            '$' if chars.peek() == Some(&'(') => return tokens,
            '#' if word.is_none() => break,
            ';' | '&' | '|' | '(' | ')' | '<' | '>' => {
                tokens.extend(word.take().map(Token::Word));
                let mut operator = c.to_string();
                while let Some(c) = chars.next_if_eq(&c) {
                    operator.push(c);
                }
                tokens.push(Token::Operator(operator));
            }
            c => word.get_or_insert_default().push(c),
        }
    }
    tokens.extend(word.map(Token::Word));
    tokens
}

/// Programs that run another one.
struct Wrapper {
    name: &'static str,
    /// Options without a value, by letter.
    flags: &'static str,
    /// Options with a value.
    values: &'static str,
    /// Words before the command.
    skip: usize,
}

const fn wrapper(
    name: &'static str,
    flags: &'static str,
    values: &'static str,
    skip: usize,
) -> Wrapper {
    Wrapper {
        name,
        flags,
        values,
        skip,
    }
}

const WRAPPERS: [Wrapper; 13] = [
    wrapper("sudo", "nEHSbkPA", "ugCpDRrthT", 0),
    wrapper("nice", "0123456789", "n", 0),
    wrapper("ionice", "t", "cn", 0),
    wrapper("nohup", "", "", 0),
    wrapper("setsid", "cfw", "", 0),
    wrapper("chronic", "ev", "", 0),
    wrapper("env", "i0v", "uC", 0),
    wrapper("time", "pv", "fo", 0),
    wrapper("stdbuf", "", "ioe", 0),
    wrapper("timeout", "v", "ks", 1),
    wrapper("flock", "nxsoFuv", "wE", 1),
    wrapper("exec", "", "", 0),
    wrapper("command", "", "", 0),
];
const LONG_FLAGS: [&str; 9] = [
    "--foreground",
    "--preserve-status",
    "--nonblock",
    "--nb",
    "--exclusive",
    "--shared",
    "--non-interactive",
    "--preserve-env",
    "--ignore-environment",
];
const SHELLS: [&str; 5] = ["sh", "bash", "dash", "zsh", "ksh"];
const INTERPRETERS: [&str; 5] = ["python", "perl", "php", "ruby", "node"];
const SCRIPT_ENDINGS: [&str; 7] = [".sh", ".py", ".pl", ".php", ".rb", ".js", ".bash"];
/// Only prepare for the command that follows.
const PREPARE: [&str; 7] = ["cd", ".", "source", "umask", "ulimit", "export", "sleep"];
/// Parts of the shell's language, not programs.
const LANGUAGE: [&str; 17] = [
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "function",
    "exit", "return", "eval", "trap", "read",
];

/// The file name of the program a command runs. None when not certain.
pub fn program(command: &str) -> Option<String> {
    find_program(command, 3)
}

fn find_program(command: &str, depth: u32) -> Option<String> {
    let tokens = tokens(command);
    let word = |at: usize| match tokens.get(at) {
        Some(Token::Word(word)) => Some(word.as_str()),
        _ => None,
    };
    let operator = |from: usize| {
        let at = (from..tokens.len()).find(|at| matches!(tokens[*at], Token::Operator(_)))?;
        match &tokens[at] {
            Token::Operator(operator) => Some((at, operator.as_str())),
            Token::Word(_) => None,
        }
    };
    let mut at = 0;
    loop {
        if tokens.get(at) == Some(&Token::Operator("(".into())) || word(at) == Some("{") {
            at += 1;
            continue;
        }
        let first = word(at)?;
        // Such as PASSWORD=x in front of the program.
        if first
            .split_once('=')
            .is_some_and(|(name, _)| is_identifier(name))
        {
            at += 1;
            continue;
        }
        let name = file_name(first)?;
        if PREPARE.contains(&name) {
            let (end, "&&" | ";") = operator(at)? else {
                return None;
            };
            at = end + 1;
        } else if name == "test" || name == "[" {
            let (end, "&&" | "||") = operator(at)? else {
                return None;
            };
            at = end + 1;
        } else if let Some(wrapper) = WRAPPERS.iter().find(|w| w.name == name) {
            at = skip_options(&word, at + 1, wrapper)? + wrapper.skip;
        } else if SHELLS.contains(&name) {
            at += 1;
            while let Some(option) = word(at).and_then(|word| word.strip_prefix('-')) {
                at += 1;
                match option.strip_suffix('c') {
                    Some(rest) if is_letters(rest) && depth > 0 => {
                        return find_program(word(at)?, depth - 1);
                    }
                    None if is_letters(option) && !option.contains(['c', 'o', 'O']) => {}
                    _ => return None,
                }
            }
            return script(word(at)?);
        } else if INTERPRETERS.iter().any(|i| {
            let version = name.strip_prefix(i);
            version.is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'))
        }) {
            return word(at + 1)
                .and_then(script)
                .or_else(|| Some(name.to_owned()));
        } else {
            return (!LANGUAGE.contains(&name)).then(|| name.to_owned());
        }
    }
}

fn is_letters(text: &str) -> bool {
    text.chars().all(|c| c.is_ascii_alphabetic())
}

/// Where the words after a wrapper's options start.
fn skip_options<'a>(
    word: &impl Fn(usize) -> Option<&'a str>,
    mut at: usize,
    wrapper: &Wrapper,
) -> Option<usize> {
    while let Some(option) = word(at).filter(|word| word.starts_with('-')) {
        at += 1;
        if option == "--" {
            break;
        }
        if option.starts_with("--") {
            if !option.contains('=') && !LONG_FLAGS.contains(&option) {
                return None;
            }
            continue;
        }
        let letters = &option[1..];
        let end = letters.find(|c| !wrapper.flags.contains(c));
        match end {
            None if !letters.is_empty() => {}
            Some(end) if letters[end..].starts_with(|c| wrapper.values.contains(c)) => {
                // The value is the rest of this word, or the next one.
                if letters.len() == end + 1 {
                    word(at)?;
                    at += 1;
                }
            }
            _ => return None,
        }
    }
    Some(at)
}

/// The name of a script given to an interpreter, if the word surely is one.
fn script(word: &str) -> Option<String> {
    let path = ["/", "./", "~/", "$HOME/"]
        .iter()
        .any(|start| word.starts_with(start));
    let ending = SCRIPT_ENDINGS.iter().any(|end| word.ends_with(end));
    if !(path || ending) {
        return None;
    }
    file_name(word).map(str::to_owned)
}

/// The last part of a path without anything unusual in it.
fn file_name(path: &str) -> Option<&str> {
    let usual = |c: char| c.is_ascii_alphanumeric() || "/._+-~$[{}".contains(c);
    let name = path.rsplit('/').next()?;
    (path.chars().all(usual)
        && !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && (name == "[" || !name.contains(['$', '~', '{', '}', '['])))
    .then_some(name)
}

/// "backup.sh" is better known as "backup".
pub fn stem(file: &str) -> &str {
    let ending = SCRIPT_ENDINGS.iter().find_map(|end| file.strip_suffix(end));
    ending.filter(|stem| !stem.is_empty()).unwrap_or(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, NaiveTime, Utc};

    /// UTC+1, and UTC+2 from 02:00 on 29 March to 03:00 on 25 October 2026.
    #[derive(Debug, Clone)]
    struct Summer;

    impl Summer {
        fn offset(hours: i32) -> FixedOffset {
            FixedOffset::east_opt(hours * 3600).unwrap()
        }
    }

    impl TimeZone for Summer {
        type Offset = FixedOffset;
        fn from_offset(_: &FixedOffset) -> Self {
            Self
        }
        fn offset_from_local_date(&self, date: &NaiveDate) -> MappedLocalTime<FixedOffset> {
            self.offset_from_local_datetime(&date.and_time(NaiveTime::MIN))
        }
        fn offset_from_local_datetime(
            &self,
            local: &NaiveDateTime,
        ) -> MappedLocalTime<FixedOffset> {
            let fits = |hours| {
                let offset = Self::offset(hours);
                let utc = *local - offset;
                (self.offset_from_utc_datetime(&utc) == offset).then_some(offset)
            };
            match (fits(2), fits(1)) {
                (Some(a), Some(b)) => MappedLocalTime::Ambiguous(a, b),
                (Some(a), None) | (None, Some(a)) => MappedLocalTime::Single(a),
                (None, None) => MappedLocalTime::None,
            }
        }
        fn offset_from_utc_date(&self, date: &NaiveDate) -> FixedOffset {
            self.offset_from_utc_datetime(&date.and_time(NaiveTime::MIN))
        }
        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
            let summer = plain("2026-03-29 01:00")..plain("2026-10-25 01:00");
            Self::offset(if summer.contains(utc) { 2 } else { 1 })
        }
    }

    fn plain(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap()
    }

    fn schedule(text: &str) -> Schedule {
        let fields: Vec<&str> = text.split(' ').collect();
        Schedule::parse(fields.try_into().unwrap())
            .unwrap()
            .unwrap()
    }

    #[test]
    fn finds_the_next_run() {
        // A Thursday.
        let now = "2026-01-15 10:30";
        for (fields, expected) in [
            ("* * * * *", "2026-01-15 10:31"),
            ("30 10 * * *", "2026-01-16 10:30"),
            ("*/15 * * * *", "2026-01-15 10:45"),
            ("0 */4 * * *", "2026-01-15 12:00"),
            ("5,50 8-9 * * *", "2026-01-16 08:05"),
            ("0 0-23/6 * * *", "2026-01-15 12:00"),
            ("0 9 * * mon-fri", "2026-01-16 09:00"),
            ("0 9 * * 6", "2026-01-17 09:00"),
            ("0 9 * * 0", "2026-01-18 09:00"),
            ("0 9 * * 7", "2026-01-18 09:00"),
            ("0 9 * * 5-7", "2026-01-16 09:00"),
            ("0 0 1 JAN,mar *", "2026-03-01 00:00"),
            ("0 0 31 * *", "2026-01-31 00:00"),
            ("0 0 31 4-6 *", "2026-05-31 00:00"),
            ("0 0 29 2 *", "2028-02-29 00:00"),
            // Either the 20th or a Saturday.
            ("0 0 20 * sat", "2026-01-17 00:00"),
            ("0 0 16 * sat", "2026-01-16 00:00"),
            // Both, because one starts with a star.
            ("0 0 */10 * sat", "2026-01-31 00:00"),
        ] {
            let next = schedule(fields).next(&plain(now).and_utc());
            let expected = plain(expected).and_utc().timestamp();
            assert_eq!(next, Some(expected), "{fields}");
        }
        let never = schedule("0 0 31 2 *");
        assert_eq!(never.next(&Utc::now()), None);
        assert_eq!(never.period(plain(now)), None);
    }

    #[test]
    fn follows_changes_of_the_clock() {
        for (fields, after, expected) in [
            // 02:30 does not exist on this day.
            ("30 2 * * *", "2026-03-29 00:00", "2026-03-29 01:00"),
            ("30 2 * * *", "2026-03-29 02:00", "2026-03-30 00:30"),
            ("5 * * * *", "2026-03-29 00:10", "2026-03-29 01:05"),
            // 02:30 comes twice, at 00:30 and 01:30 UTC.
            ("30 2 * * *", "2026-10-25 00:00", "2026-10-25 00:30"),
            ("30 2 * * *", "2026-10-25 00:40", "2026-10-26 01:30"),
            ("30 * * * *", "2026-10-25 00:40", "2026-10-25 01:30"),
            ("0 4 * * *", "2026-10-25 00:40", "2026-10-25 03:00"),
        ] {
            let after = Summer.from_utc_datetime(&plain(after));
            let next = schedule(fields).next(&after).unwrap();
            let next = DateTime::from_timestamp(next, 0).unwrap().naive_utc();
            assert_eq!(next, plain(expected), "{fields} after {after:?}");
        }
    }

    #[test]
    fn knows_the_time_between_runs() {
        let now = plain("2026-01-15 10:30");
        for (fields, seconds) in [
            ("* * * * *", 60),
            ("0 3 * * *", 86_400),
            ("0 9 * * 1-5", 3 * 86_400),
            ("0 0 1 * *", 31 * 86_400),
        ] {
            assert_eq!(schedule(fields).period(now), Some(seconds), "{fields}");
        }
    }

    #[test]
    fn refuses_fields_that_are_wrong() {
        for bad in [
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "hunter2 * * * *",
            "* * jan * *",
            "1,,2 * * * *",
            "- * * * *",
            "+5 * * * *",
        ] {
            let fields: Vec<&str> = bad.split(' ').collect();
            assert_eq!(Schedule::parse(fields.try_into().unwrap()), None, "{bad}");
        }
        for unsure in ["0~30 * * * *", "5/15 * * * *", "0 22-4 * * *"] {
            let fields: Vec<&str> = unsure.split(' ').collect();
            assert_eq!(
                Schedule::parse(fields.try_into().unwrap()),
                Some(None),
                "{unsure}"
            );
        }
    }

    #[test]
    fn reads_crontabs() {
        let known = |user: &str| matches!(user, "root" | "www-data");
        let system = "\
# /etc/crontab: system-wide crontab
SHELL=/bin/sh
MAILTO = \"admin@example.com\"

17 *\t* * *\troot\tcd / && run-parts --report /etc/cron.hourly
  @Daily www-data   /opt/app/cleanup.sh --token=SECRET
0 5 * * * /opt/forgot-user.sh SECRET
0 5 * * SECRET root x
@reboot root /opt/start
CRON_TZ=Asia/Tokyo
0 5 * * * root /opt/tokyo
";
        let table = parse(system, true, &known);
        let seen: Vec<_> = table
            .lines
            .iter()
            .map(|l| (l.schedule.as_str(), l.user.as_deref(), l.times.is_some()))
            .collect();
        assert_eq!(
            seen,
            [
                ("17 * * * *", Some("root"), true),
                ("@daily", Some("www-data"), true),
                ("@reboot", Some("root"), false),
                ("0 5 * * *", Some("root"), true),
            ]
        );
        assert_eq!(table.skipped, 2);
        assert!(!table.lines[0].other_zone && table.lines[3].other_zone);

        let own = parse("*/5 * * * * PASS=x /usr/bin/job a b\n", false, &known);
        assert_eq!(own.lines[0].user, None);
        assert_eq!(own.lines[0].command, "PASS=x /usr/bin/job a b");
    }

    #[test]
    fn names_only_the_program() {
        for (command, expected) in [
            ("/opt/backup.sh --password SECRET", "backup.sh"),
            ("PASS='a SECRET b' OTHER=\"SECRET x\" /opt/run it", "run"),
            ("A=1 B=SECRET\\ more job", "job"),
            ("cd / && run-parts --report /etc/cron.hourly", "run-parts"),
            (
                "test -x /usr/sbin/anacron || ( cd / && run-parts --report /etc/cron.daily )",
                "run-parts",
            ),
            (
                "test -x /usr/sbin/anacron || { cd / && run-parts --report /etc/cron.daily; }",
                "run-parts",
            ),
            (
                "[ -x /usr/lib/php/sessionclean ] && /usr/lib/php/sessionclean",
                "sessionclean",
            ),
            ("sudo -u www-data php /srv/artisan schedule:run", "artisan"),
            ("sudo -nu app -- /opt/x SECRET", "x"),
            ("nice -n 19 ionice -c2 -n7 /usr/bin/restic backup", "restic"),
            ("nice -10 tar cf SECRET", "tar"),
            ("env -i TOKEN=SECRET /opt/y", "y"),
            ("flock -n /tmp/lock /opt/z.py SECRET", "z.py"),
            ("flock -w 5 /tmp/lock -c 'x'", ""),
            ("timeout -k 5 1h /opt/slow", "slow"),
            ("/bin/bash -c \"cd /srv && ./deploy SECRET\"", "deploy"),
            ("bash -lc '/opt/a b'", "a"),
            ("sh -eu /opt/check.sh SECRET", "check.sh"),
            ("bash SECRET", ""),
            ("python3 /opt/report.py SECRET", "report.py"),
            ("python3.11 -m SECRET", "python3.11"),
            ("node SECRET", "node"),
            ("$HOME/bin/sync SECRET", "sync"),
            ("curl -fsS https://example.com/ping/SECRET", "curl"),
            ("https://example.com/SECRET", ""),
            ("$SECRET", ""),
            ("${SECRET}/x$SECRET", ""),
            ("`cat SECRET` x", ""),
            ("$(cat SECRET) x", ""),
            ("TOKEN=$(cat /SECRET) /opt/x", ""),
            ("TOKEN=\"SECRET", ""),
            ("sleep 5; /opt/late", "late"),
            ("sleep $((RANDOM % 60)); SECRET", ""),
            ("if [ -e SECRET ]; then SECRET; fi", ""),
            ("sudo --user SECRET x", ""),
            ("--password=SECRET", ""),
            ("'SECRET with spaces' x", ""),
            ("job%SECRET", "job"),
            ("", ""),
        ] {
            let found = program(command);
            let expected = (!expected.is_empty()).then_some(expected);
            assert_eq!(found.as_deref(), expected, "{command}");
        }
    }

    #[test]
    fn shortens_script_names() {
        assert_eq!(stem("backup.sh"), "backup");
        assert_eq!(stem(".sh"), ".sh");
        assert_eq!(stem("run-parts"), "run-parts");
    }
}
