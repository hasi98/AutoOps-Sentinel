//! Ping, DNS and database servers.
use super::{
    first_line,
    network::{address, bare_host, millis},
    outcome, unhealthy,
};
use crate::{config::*, exec, model::Outcome};
use std::{
    collections::BTreeSet,
    io::{Error, ErrorKind},
    net::IpAddr,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpStream, lookup_host},
    time,
};

pub async fn ping(c: &Ping) -> Outcome {
    let host = bare_host(&c.host);
    let timeout = c.timeout.std();
    let (count, wait) = ping_plan(timeout);
    let (count, wait) = (count.to_string(), wait.to_string());
    // `env` keeps the output in English. `-q` leaves only the summary, so no reverse DNS lookups.
    let args = [
        "LC_ALL=C", "ping", "-q", "-c", &count, "-W", &wait, "--", host,
    ];
    let out = exec::run("env", &args, timeout).await;
    if out.code == Some(127) || out.error == exec::not_installed("env") {
        return unhealthy(
            "the ping program is not installed; install the package iputils-ping or iputils",
        );
    }
    match parse_ping(&out.text) {
        Some(summary) => judge_ping(c, &summary),
        None => unhealthy(format!("{host}: {}", ping_error(&out.text, &out.error))),
    }
}

/// Packets to send, a second apart, and seconds to wait for late answers, within the timeout.
fn ping_plan(timeout: Duration) -> (u64, u64) {
    let secs = timeout.as_secs();
    let count = if secs >= 4 { 3 } else { 1 };
    (count, secs.saturating_sub(count).clamp(1, 5))
}

#[derive(Debug, PartialEq)]
struct PingSummary {
    loss_percent: f64,
    average_ms: Option<f64>,
}

/// Understands the summary of both iputils and busybox.
fn parse_ping(text: &str) -> Option<PingSummary> {
    let loss_percent = text.lines().find_map(|line| {
        let (before, _) = line.split_once("% packet loss")?;
        before.rsplit(' ').next()?.parse().ok()
    })?;
    let average_ms = text.lines().find_map(|line| {
        let (_, values) = line.split_once("min/avg/max")?.1.split_once(" = ")?;
        values.split('/').nth(1)?.trim().parse().ok()
    });
    Some(PingSummary {
        loss_percent,
        average_ms,
    })
}

/// The line that says what went wrong, such as "ping: example.com: Name or service not known".
fn ping_error(text: &str, error: &str) -> String {
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("ping: "))
        .unwrap_or(text);
    match first_line(line) {
        line if line.is_empty() || error.starts_with("timed out") => error.to_owned(),
        line => line,
    }
}

fn judge_ping(c: &Ping, summary: &PingSummary) -> Outcome {
    let host = &c.host;
    if summary.loss_percent >= 100.0 {
        return unhealthy(format!("{host} did not answer any ping"));
    }
    let Some(ms) = summary.average_ms else {
        return unhealthy(format!("{host}: ping printed no answer time"));
    };
    let slow = c.max_ms.filter(|max| ms > *max);
    let limit = slow
        .map(|max| format!(", slower than the maximum of {max}ms"))
        .unwrap_or_default();
    let loss = if summary.loss_percent > 0.0 {
        format!(", {:.0}% of packets lost", summary.loss_percent)
    } else {
        String::new()
    };
    outcome(
        slow.is_none(),
        format!("{host} answered in {ms:.1}ms on average{limit}{loss}"),
        Some(ms),
    )
}

pub async fn dns(c: &Dns) -> Outcome {
    let begin = Instant::now();
    match time::timeout(c.timeout.std(), lookup_host((c.host.as_str(), 0))).await {
        Ok(Ok(found)) => {
            let found = found.map(|address| address.ip().to_canonical()).collect();
            judge_dns(c, &found, millis(begin))
        }
        Ok(Err(e)) => unhealthy(format!("{} does not resolve: {e}", c.host)),
        Err(_) => unhealthy(format!(
            "{}: no answer within {:?}",
            c.host,
            c.timeout.std()
        )),
    }
}

fn judge_dns(c: &Dns, found: &BTreeSet<IpAddr>, ms: f64) -> Outcome {
    const SHOWN: usize = 10;
    let host = &c.host;
    if found.is_empty() {
        return unhealthy(format!("{host} has no addresses"));
    }
    let list = |ips: &mut dyn Iterator<Item = &IpAddr>| {
        let ips: Vec<String> = ips.map(IpAddr::to_string).collect();
        match ips.len().saturating_sub(SHOWN) {
            0 => ips.join(", "),
            more => format!("{} and {more} more", ips[..SHOWN].join(", ")),
        }
    };
    let missing = list(
        &mut c
            .expect
            .iter()
            .filter(|ip| !found.contains(&ip.to_canonical())),
    );
    let note = if missing.is_empty() {
        String::new()
    } else {
        format!(", expected but not found: {missing}")
    };
    outcome(
        missing.is_empty(),
        format!(
            "{host} resolves to {} in {ms:.0}ms{note}",
            list(&mut found.iter())
        ),
        Some(ms),
    )
}

/// What a server said about itself, or why it cannot serve anyone.
type Answer = Result<String, String>;

pub async fn database(c: &Database) -> Outcome {
    let (label, usual_port) = match c.engine {
        DatabaseEngine::Postgres => ("PostgreSQL", 5432),
        DatabaseEngine::Mysql => ("MySQL", 3306),
        DatabaseEngine::Redis => ("Redis", 6379),
    };
    let host = bare_host(&c.host);
    let port = if c.port == 0 { usual_port } else { c.port };
    let shown = format!("{label} at {}", address(host, port));

    let begin = Instant::now();
    let talk = async {
        let mut stream = TcpStream::connect((host, port)).await?;
        let answer = match c.engine {
            DatabaseEngine::Postgres => postgres(&mut stream).await,
            DatabaseEngine::Mysql => mysql(&mut stream).await,
            DatabaseEngine::Redis => redis(&mut stream).await,
        }?;
        let ms = millis(begin);
        let _ = stream.shutdown().await;
        Ok::<_, Error>((answer, ms))
    };
    match time::timeout(c.timeout.std(), talk).await {
        Ok(Ok((Ok(note), ms))) => outcome(true, format!("{shown} {note} in {ms:.0}ms"), Some(ms)),
        Ok(Ok((Err(problem), _))) => unhealthy(format!("{shown}: {}", first_line(&problem))),
        Ok(Err(e)) if e.kind() == ErrorKind::UnexpectedEof => {
            unhealthy(format!("{shown} closed the connection without answering"))
        }
        Ok(Err(e)) => unhealthy(format!("{shown}: {e}")),
        Err(_) => unhealthy(format!("{shown}: timed out after {:?}", c.timeout.std())),
    }
}

/// More than any first answer needs.
const MAX_ANSWER: usize = 16 * 1024;

async fn postgres(stream: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> std::io::Result<Answer> {
    // A missing role is fine: the answer still shows that the server accepts connections.
    const PARAMETERS: &[u8] =
        b"user\0autoops\0database\0postgres\0application_name\0autoops-sentinel\0\0";
    let mut startup = Vec::new();
    startup.extend((PARAMETERS.len() as u32 + 8).to_be_bytes());
    startup.extend(196_608u32.to_be_bytes()); // Protocol 3.0
    startup.extend(PARAMETERS);
    stream.write_all(&startup).await?;

    let kind = stream.read_u8().await?;
    if !matches!(kind, b'R' | b'E') {
        return Ok(Err("the answer is not from PostgreSQL".into()));
    }
    let len = stream.read_u32().await? as usize;
    if !(8..=MAX_ANSWER).contains(&len) {
        // A server that cannot start a process for the connection sends an old-style plain error.
        return Ok(Err(if kind == b'E' {
            "the server refused the connection".into()
        } else {
            "the answer is not from PostgreSQL".into()
        }));
    }
    let mut body = vec![0; len - 4];
    stream.read_exact(&mut body).await?;
    if kind == b'E' {
        return Ok(judge_postgres_error(&body));
    }
    if body.starts_with(&[0; 4]) {
        // Let in without a password: say goodbye. Otherwise closing is what clients normally do.
        stream.write_all(b"X\0\0\0\x04").await?;
        let rest = stream.take(MAX_ANSWER as u64);
        let _ = time::timeout(Duration::from_secs(1), read_all(rest)).await;
    }
    Ok(Ok("accepts connections, answered".into()))
}

async fn read_all(mut from: impl AsyncRead + Unpin) {
    let mut rest = Vec::new();
    let _ = from.read_to_end(&mut rest).await;
}

/// The body is a list of NUL-terminated fields, each starting with a letter that names it.
fn judge_postgres_error(body: &[u8]) -> Answer {
    let field = |name: u8| {
        body.split(|byte| *byte == 0)
            .find(|field| field.first() == Some(&name))
            .map(|field| String::from_utf8_lossy(&field[1..]).into_owned())
            .unwrap_or_default()
    };
    let (code, message) = (field(b'C'), field(b'M'));
    // Out of resources, starting or stopping, system errors, internal errors. Anything else, such
    // as an unknown role or an address that may not connect, comes from a working server.
    if code.is_empty() || ["53", "57", "58", "XX"].iter().any(|c| code.starts_with(c)) {
        Err(format!("{message} ({code})"))
    } else {
        Ok("is running, answered".into())
    }
}

/// Tries to sign in as a user that does not exist, and is refused.
///
/// Hanging up after the greeting, as a plain tcp check does too, is a handshake error to the server.
/// After `max_connect_errors` of those (100 by default) it blocks the address, for every program on
/// this machine. A finished attempt that ends in "Access denied" is not counted, so the exchange
/// always runs to its end. Only a server that stalls beyond the timeout still counts one.
async fn mysql(stream: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> std::io::Result<Answer> {
    /// MariaDB may ask for one method after another.
    const MAX_ROUNDS: usize = 20;

    let Some((sequence, greeting)) = read_mysql(stream).await? else {
        return Ok(Err(NOT_MYSQL.into()));
    };
    let version = match greeting.as_slice() {
        [10, rest @ ..] => mysql_version(rest),
        [0xff, error @ ..] => return Ok(judge_mysql_error(error)),
        _ => return Ok(Err(NOT_MYSQL.into())),
    };
    let up = Ok(format!("(version {version}) answered"));

    write_mysql(stream, sequence, &mysql_sign_in()).await?;
    for _ in 0..MAX_ROUNDS {
        let Some((sequence, packet)) = read_mysql(stream).await? else {
            return Ok(Err(NOT_MYSQL.into()));
        };
        let reply = match packet.as_slice() {
            // Let in, because the server has an account for anyone or checks nobody: say goodbye.
            [0, ..] => {
                stream.write_all(&[1, 0, 0, 0, 1]).await?;
                return Ok(up);
            }
            [0xff, error @ ..] => return Ok(judge_mysql_error(error).and(up)),
            [0xfe, request @ ..] => {
                mysql_wrong_password(request.split(|byte| *byte == 0).next().unwrap_or_default())
            }
            // A further question from the same method, such as a password prompt.
            _ => &[],
        };
        write_mysql(stream, sequence, reply).await?;
    }
    Ok(Err("the server never finished the sign-in".into()))
}

const NOT_MYSQL: &str = "the answer is not from MySQL or MariaDB";

/// The sequence number and content of a packet, or None if it cannot be one.
async fn read_mysql(
    stream: &mut (impl AsyncRead + Unpin),
) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let header = stream.read_u32_le().await?;
    let len = (header & 0xff_ffff) as usize;
    if len == 0 || len > MAX_ANSWER {
        return Ok(None);
    }
    let mut packet = vec![0; len];
    stream.read_exact(&mut packet).await?;
    Ok(Some(((header >> 24) as u8, packet)))
}

/// Answers the packet numbered `sequence`.
async fn write_mysql(
    stream: &mut (impl AsyncWrite + Unpin),
    sequence: u8,
    content: &[u8],
) -> std::io::Result<()> {
    let header = content.len() as u32 | u32::from(sequence.wrapping_add(1)) << 24;
    let mut packet = header.to_le_bytes().to_vec();
    packet.extend(content);
    stream.write_all(&packet).await
}

/// HandshakeResponse41 with an empty password.
fn mysql_sign_in() -> Vec<u8> {
    const LONG_PASSWORD: u32 = 1;
    const PROTOCOL_41: u32 = 1 << 9;
    const SECURE_CONNECTION: u32 = 1 << 15;
    // Without it, servers whose accounts use newer methods count a handshake error.
    const PLUGIN_AUTH: u32 = 1 << 19;
    let mut packet = Vec::new();
    packet.extend((LONG_PASSWORD | PROTOCOL_41 | SECURE_CONNECTION | PLUGIN_AUTH).to_le_bytes());
    packet.extend((MAX_ANSWER as u32).to_le_bytes());
    packet.push(33); // utf8, known to every version
    packet.extend([0; 23]);
    packet.extend(b"autoops-probe\0");
    packet.push(0); // Length of the password
    // Naming mysql_native_password could make MariaDB fall back to the pre-4.1 method and give up.
    packet.extend(b"caching_sha2_password\0");
    packet
}

/// An answer the method refuses as a wrong password and not as a protocol error. An empty one works
/// for all but two methods of MariaDB, since even unknown users are asked for an existing
/// account's method.
fn mysql_wrong_password(method: &[u8]) -> &'static [u8] {
    match method {
        // Wants a signature of exactly this length.
        b"client_ed25519" => &[0; 64],
        // Any later answer counts as a protocol error; one that is not empty ends it here.
        b"parsec" => &[0],
        _ => &[],
    }
}

fn mysql_version(greeting: &[u8]) -> String {
    let version = greeting.split(|byte| *byte == 0).next().unwrap_or_default();
    String::from_utf8_lossy(version)
        .chars()
        .filter(char::is_ascii_graphic)
        .take(60)
        .collect()
}

/// The content of an error packet after its first byte.
fn judge_mysql_error(error: &[u8]) -> Answer {
    // Refusing this user, address or method is a rule of a working server: access denied (three
    // kinds), address not allowed, method too new or not loaded, encryption required, and
    // MariaDB's blocked and locked accounts.
    const UP: [u16; 9] = [1044, 1045, 1698, 1130, 1251, 1524, 3159, 4150, 4151];
    let [low, high, message @ ..] = error else {
        return Err(NOT_MYSQL.into());
    };
    let code = u16::from_le_bytes([*low, *high]);
    if UP.contains(&code) {
        return Ok("is running, answered".into());
    }
    // An SQL state such as "#08004" may come first.
    let message = match message {
        [b'#', rest @ ..] if rest.len() >= 5 => &rest[5..],
        message => message,
    };
    Err(format!("{} ({code})", String::from_utf8_lossy(message)))
}

async fn redis(stream: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> std::io::Result<Answer> {
    stream.write_all(b"*1\r\n$4\r\nPING\r\n").await?;
    let mut answer = Vec::new();
    let mut chunk = [0; 512];
    while !answer.contains(&b'\n') && answer.len() < MAX_ANSWER {
        match stream.read(&mut chunk).await? {
            0 if answer.is_empty() => return Err(ErrorKind::UnexpectedEof.into()),
            0 => break,
            n => answer.extend_from_slice(&chunk[..n]),
        }
    }
    Ok(judge_redis(&first_line(&String::from_utf8_lossy(&answer))))
}

fn judge_redis(line: &str) -> Answer {
    // These refuse the command, not the service: a password, a rule or protected mode is in the way.
    const UP: [&str; 4] = [
        "-NOAUTH",
        "-NOPERM",
        "-DENIED",
        "-ERR operation not permitted",
    ];
    if line == "+PONG" || UP.iter().any(|up| line.starts_with(up)) {
        Ok("answered".into())
    } else if let Some(error) = line.strip_prefix('-') {
        Err(error.into())
    } else {
        Err("the answer is not from Redis".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duration::GoDuration;
    use tokio::net::TcpListener;

    fn ping_check(max_ms: Option<f64>) -> Ping {
        Ping {
            host: "example.com".into(),
            max_ms,
            timeout: GoDuration::secs(10),
        }
    }

    #[test]
    fn reads_ping_summaries() {
        let iputils = "PING example.com (192.0.2.1) 56(84) bytes of data.\n\n--- example.com ping statistics ---\n3 packets transmitted, 3 received, 0% packet loss, time 2003ms\nrtt min/avg/max/mdev = 11.030/12.341/13.053/0.809 ms, pipe 2\n";
        let busybox = "PING example.com (192.0.2.1): 56 data bytes\n\n--- example.com ping statistics ---\n3 packets transmitted, 2 packets received, 33% packet loss\nround-trip min/avg/max = 0.069/0.084/0.093 ms\n";
        let down = "PING 192.0.2.1 (192.0.2.1) 56(84) bytes of data.\n\n--- 192.0.2.1 ping statistics ---\n3 packets transmitted, 0 received, +3 errors, 100% packet loss, time 2046ms\n";
        for (text, loss, average) in [
            (iputils, 0.0, Some(12.341)),
            (busybox, 33.0, Some(0.084)),
            (down, 100.0, None),
        ] {
            let summary = parse_ping(text).unwrap();
            assert_eq!((summary.loss_percent, summary.average_ms), (loss, average));
        }
        let text = "3 packets transmitted, 2 received, 33.3333% packet loss, time 2ms";
        assert_eq!(parse_ping(text).unwrap().loss_percent, 33.3333);

        let unknown = "ping: nowhere.example.com: Name or service not known\n";
        assert_eq!(parse_ping(unknown), None);
        assert_eq!(
            ping_error(unknown, "exit status 2"),
            "nowhere.example.com: Name or service not known"
        );
        assert_eq!(ping_error("", "exit status 2"), "exit status 2");
        assert_eq!(
            ping_error("PING x", "timed out after 1s"),
            "timed out after 1s"
        );
    }

    #[test]
    fn judges_ping() {
        let summary = |loss_percent, average_ms| PingSummary {
            loss_percent,
            average_ms,
        };
        let out = judge_ping(&ping_check(Some(50.0)), &summary(0.0, Some(12.34)));
        assert_eq!((out.healthy, out.metric), (true, Some(12.34)));
        assert_eq!(out.detail, "example.com answered in 12.3ms on average");
        let out = judge_ping(&ping_check(Some(10.0)), &summary(33.0, Some(12.0)));
        assert!(!out.healthy);
        assert_eq!(
            out.detail,
            "example.com answered in 12.0ms on average, slower than the maximum of 10ms, 33% of packets lost"
        );
        assert!(!judge_ping(&ping_check(None), &summary(100.0, None)).healthy);
    }

    #[test]
    fn ping_fits_in_the_timeout() {
        for secs in 2..60 {
            let (count, wait) = ping_plan(Duration::from_secs(secs));
            assert!(count - 1 + wait < secs, "{secs}: {count} {wait}");
        }
    }

    #[test]
    fn every_expected_address_must_be_found() {
        let mut check = Dns {
            host: "example.com".into(),
            expect: vec![],
            timeout: GoDuration::secs(10),
        };
        let found = ["192.0.2.1", "2001:db8::1"]
            .map(|ip| ip.parse().unwrap())
            .into();
        let out = judge_dns(&check, &found, 3.0);
        assert_eq!((out.healthy, out.metric), (true, Some(3.0)));
        assert_eq!(
            out.detail,
            "example.com resolves to 192.0.2.1, 2001:db8::1 in 3ms"
        );
        check.expect = vec!["192.0.2.1".parse().unwrap(), "192.0.2.9".parse().unwrap()];
        let out = judge_dns(&check, &found, 3.0);
        assert!(!out.healthy);
        assert!(out.detail.ends_with("expected but not found: 192.0.2.9"));
        assert!(!judge_dns(&check, &BTreeSet::new(), 3.0).healthy);
    }

    #[tokio::test]
    async fn resolves_an_address_literal() {
        let out = dns(&Dns {
            host: "127.0.0.1".into(),
            expect: vec!["127.0.0.1".parse().unwrap()],
            timeout: GoDuration::secs(5),
        })
        .await;
        assert!(out.healthy, "{}", out.detail);
    }

    /// Runs the check against a server that sends `answer`, after a request if it expects one.
    async fn probe(engine: DatabaseEngine, answer: &[u8]) -> Outcome {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let answer = answer.to_vec();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 512];
            if engine != DatabaseEngine::Mysql {
                assert!(stream.read(&mut request).await.unwrap() > 0);
            }
            stream.write_all(&answer).await.unwrap();
            stream.shutdown().await.unwrap();
            while matches!(stream.read(&mut request).await, Ok(n) if n > 0) {}
        });
        let out = database(&Database {
            engine,
            host: "127.0.0.1".into(),
            port,
            timeout: GoDuration::secs(5),
        })
        .await;
        server.await.unwrap();
        out
    }

    fn postgres_error(code: &str, message: &str) -> Vec<u8> {
        let body = format!("SFATAL\0VFATAL\0C{code}\0M{message}\0Fpostmaster.c\0\0");
        let mut packet = vec![b'E'];
        packet.extend((body.len() as u32 + 4).to_be_bytes());
        packet.extend(body.as_bytes());
        packet
    }

    #[tokio::test]
    async fn judges_postgres() {
        use DatabaseEngine::Postgres;
        for (answer, healthy, text) in [
            (b"R\0\0\0\x08\0\0\0\x05".to_vec(), true, "accepts"),
            (b"R\0\0\0\x08\0\0\0\0".to_vec(), true, "accepts"),
            (
                postgres_error("57P03", "the database system is starting up"),
                false,
                "the database system is starting up (57P03)",
            ),
            (
                postgres_error("53300", "sorry, too many clients already"),
                false,
                "too many clients",
            ),
            (
                postgres_error("28000", "no pg_hba.conf entry"),
                true,
                "running",
            ),
            (
                postgres_error("3D000", "database does not exist"),
                true,
                "running",
            ),
            (b"Ecould not fork\n\0".to_vec(), false, "refused"),
            (b"HTTP/1.1 400".to_vec(), false, "not from PostgreSQL"),
            (vec![], false, "without answering"),
        ] {
            let out = probe(Postgres, &answer).await;
            assert_eq!(out.healthy, healthy, "{}", out.detail);
            assert!(out.detail.contains(text), "{}", out.detail);
            assert_eq!(out.metric.is_some(), healthy);
        }
    }

    fn mysql_packet(sequence: u8, content: &[u8]) -> Vec<u8> {
        let mut packet = (content.len() as u32).to_le_bytes().to_vec();
        packet[3] = sequence;
        packet.extend(content);
        packet
    }

    const GREETING: &[u8] = b"\x0a8.0.36\0\x01\0\0\0abcdefgh\0";
    const DENIED: &[u8] = b"\xff\x15\x04#28000Access denied for user";

    /// Greets, then sends each packet and expects that answer to it. The first answer, to the
    /// greeting, must be a sign-in. Fails if the client hangs up while an answer is due.
    async fn mysql_server(rounds: Vec<(Vec<u8>, Option<Vec<u8>>)>) -> Outcome {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(&mysql_packet(0, GREETING)).await.unwrap();
            let mut answer = read_answer(&mut stream, 1).await;
            assert_eq!(answer, mysql_sign_in());
            let mut sequence = 1;
            for (packet, expected) in rounds {
                sequence += 1;
                stream
                    .write_all(&mysql_packet(sequence, &packet))
                    .await
                    .unwrap();
                if let Some(expected) = expected {
                    sequence += 1;
                    answer = read_answer(&mut stream, sequence).await;
                    assert_eq!(answer, expected);
                }
            }
            let mut rest = Vec::new();
            stream.read_to_end(&mut rest).await.unwrap();
            rest
        });
        let out = database(&Database {
            engine: DatabaseEngine::Mysql,
            host: "127.0.0.1".into(),
            port,
            timeout: GoDuration::secs(5),
        })
        .await;
        let rest = server.await.unwrap();
        // Only someone who was let in says goodbye.
        assert!(rest.is_empty() || rest == [1, 0, 0, 0, 1], "{rest:?}");
        out
    }

    async fn read_answer(stream: &mut TcpStream, sequence: u8) -> Vec<u8> {
        let header = stream.read_u32_le().await.unwrap();
        assert_eq!((header >> 24) as u8, sequence);
        let mut answer = vec![0; (header & 0xff_ffff) as usize];
        stream.read_exact(&mut answer).await.unwrap();
        answer
    }

    #[test]
    fn mysql_sign_in_is_laid_out_as_documented() {
        let packet = mysql_sign_in();
        assert_eq!(packet[..4], 0x0008_8201u32.to_le_bytes());
        assert_eq!(packet[8], 33);
        assert_eq!(packet[9..32], [0; 23]);
        assert_eq!(&packet[32..], b"autoops-probe\0\0caching_sha2_password\0");
    }

    #[tokio::test]
    async fn mysql_sign_in_always_ends() {
        let switch = |method: &str| [b"\xfe", method.as_bytes(), b"\0salt\0"].concat();
        let denied = || (DENIED.to_vec(), None);
        for rounds in [
            vec![denied()],
            vec![(switch("mysql_native_password"), Some(vec![])), denied()],
            // The pre-4.1 method has no name.
            vec![(vec![0xfe], Some(vec![])), denied()],
            vec![(switch("client_ed25519"), Some(vec![0; 64])), denied()],
            vec![(switch("parsec"), Some(vec![0])), denied()],
            // Two methods in turn, the second with a further prompt.
            vec![
                (switch("mysql_native_password"), Some(vec![])),
                (switch("dialog"), Some(vec![])),
                (b"\x04Password: ".to_vec(), Some(vec![])),
                denied(),
            ],
            // An account for anyone.
            vec![(b"\0\0\0\x02\0\0\0".to_vec(), None)],
        ] {
            let out = mysql_server(rounds).await;
            assert!(out.healthy, "{}", out.detail);
            assert!(out.detail.contains("(version 8.0.36) answered"));
        }
    }

    #[tokio::test]
    async fn judges_mysql() {
        for (code, message, healthy) in [
            (1040, "Too many connections", false),
            (1129, "Host '192.0.2.1' is blocked", false),
            (1053, "Server shutdown in progress", false),
            (1130, "Host '192.0.2.1' is not allowed", true),
            (1251, "Client does not support authentication", true),
            (1524, "Plugin is not loaded", true),
        ] {
            for state in ["", "#08004"] {
                let mut packet = vec![0xff];
                packet.extend(u16::to_le_bytes(code));
                packet.extend(state.as_bytes());
                packet.extend(message.as_bytes());
                // Instead of the greeting, and in reply to the sign-in.
                let first = probe(DatabaseEngine::Mysql, &mysql_packet(0, &packet)).await;
                let later = mysql_server(vec![(packet, None)]).await;
                for out in [first, later] {
                    assert_eq!(out.healthy, healthy, "{}", out.detail);
                    let shown = out.detail.ends_with(&format!(": {message} ({code})"));
                    assert_eq!(shown, !healthy, "{}", out.detail);
                }
            }
        }
        for answer in [b"SSH-2.0-x\r\n".as_slice(), b""] {
            assert!(!probe(DatabaseEngine::Mysql, answer).await.healthy);
        }
    }

    #[tokio::test]
    async fn judges_redis() {
        for (answer, healthy) in [
            ("+PONG\r\n", true),
            ("-NOAUTH Authentication required.\r\n", true),
            ("-DENIED Redis is running in protected mode\r\n", true),
            ("-LOADING Redis is loading the dataset in memory\r\n", false),
            ("-ERR max number of clients reached\r\n", false),
            ("HTTP/1.1 400 Bad Request\r\n", false),
        ] {
            let out = probe(DatabaseEngine::Redis, answer.as_bytes()).await;
            assert_eq!(out.healthy, healthy, "{}", out.detail);
        }
    }
}
