//! The services alerts go to, and the message format of each.
use super::schedule;
use crate::{
    config::{Config, Email, Ntfy},
    model::{AlertEvent, Severity},
};
use anyhow::{Context, Result, anyhow, bail};
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor, message::header::ContentType,
    transport::smtp::authentication::Credentials,
};
use reqwest::{
    Client, RequestBuilder, Response, StatusCode, header::RETRY_AFTER, redirect::Policy,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{error::Error, fmt, sync::OnceLock, time::Duration};

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const EMAIL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Fixed service addresses, replaced in tests.
pub(super) struct Apis {
    pub telegram: String,
    pub pagerduty: String,
}

impl Default for Apis {
    fn default() -> Self {
        Self {
            telegram: "https://api.telegram.org".into(),
            pagerduty: "https://events.pagerduty.com".into(),
        }
    }
}

/// Names of configured channels: webhook, slack, discord, telegram, email, ntfy, pagerduty.
pub fn channels(cfg: &Config) -> Vec<&'static str> {
    let c = &cfg.channels;
    [
        ("webhook", !cfg.webhook_url.is_empty()),
        (
            "slack",
            c.slack.as_ref().is_some_and(|hook| !hook.url.is_empty()),
        ),
        (
            "discord",
            c.discord.as_ref().is_some_and(|hook| !hook.url.is_empty()),
        ),
        ("telegram", c.telegram.is_some()),
        ("email", c.email.is_some()),
        ("ntfy", c.ntfy.is_some()),
        ("pagerduty", c.pagerduty.is_some()),
    ]
    .into_iter()
    .filter_map(|(name, configured)| configured.then_some(name))
    .collect()
}

/// Channels read by programs, which get every event on its own and at once.
pub(super) fn is_machine(channel: &str) -> bool {
    matches!(channel, "webhook" | "pagerduty")
}

/// Delivers one event to one channel. Errors never contain URLs or tokens.
pub(super) async fn deliver(
    cfg: &Config,
    apis: &Apis,
    channel: &str,
    event: &AlertEvent,
) -> Result<()> {
    let c = &cfg.channels;
    let missing = || anyhow!("{channel} is not configured");
    match channel {
        "webhook" if !cfg.webhook_url.is_empty() => {
            post(channel, &cfg.webhook_url, &json!(event)).await
        }
        "slack" => {
            post(
                channel,
                &c.slack.as_ref().with_context(missing)?.url,
                &slack(event),
            )
            .await
        }
        "discord" => {
            post(
                channel,
                &c.discord.as_ref().with_context(missing)?.url,
                &discord(event),
            )
            .await
        }
        "telegram" => {
            let telegram = c.telegram.as_ref().with_context(missing)?;
            let message = telegram_message(&telegram.chat_id, event);
            telegram_call(apis, &telegram.bot_token, "sendMessage", &message)
                .await
                .map(drop)
        }
        "ntfy" => {
            let ntfy = c.ntfy.as_ref().with_context(missing)?;
            // The topic goes in the body: a URL ends up in the logs of proxies.
            let mut request = http()?.post(&ntfy.server).json(&ntfy_message(ntfy, event));
            if !ntfy.token.is_empty() {
                request = request.bearer_auth(&ntfy.token);
            }
            send(channel, request, &[&ntfy.topic, &ntfy.token])
                .await
                .map(drop)
        }
        "pagerduty" => {
            let key = &c.pagerduty.as_ref().with_context(missing)?.routing_key;
            let url = format!("{}/v2/enqueue", apis.pagerduty);
            for action in pagerduty_actions(event) {
                let body = pagerduty_event(key, action, event);
                send(channel, http()?.post(&url).json(&body), &[key]).await?;
            }
            Ok(())
        }
        "email" => email(c.email.as_ref().with_context(missing)?, event).await,
        _ => Err(missing()),
    }
}

/// A non-2xx answer.
#[derive(Debug)]
pub(super) struct Rejected {
    channel: String,
    pub status: StatusCode,
    reason: String,
    /// Seconds, from a 429's Retry-After header.
    pub retry_after: Option<i64>,
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} returned {}", self.channel, self.status)?;
        if !self.reason.is_empty() {
            write!(f, ": {}", self.reason)?;
        }
        Ok(())
    }
}

impl Error for Rejected {}

/// The shared HTTP client.
pub(crate) fn http() -> Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    // Other redirects turn a POST into a GET, which would look delivered but send nothing.
    let redirects = Policy::custom(|attempt| match attempt.status().as_u16() {
        307 | 308 if attempt.previous().len() <= 5 => attempt.follow(),
        _ => attempt.stop(),
    });
    let client = Client::builder()
        .user_agent(concat!("autoops-sentinel/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(HTTP_TIMEOUT)
        .redirect(redirects)
        .build()
        .map_err(|e| anyhow!("set up HTTP client: {}", describe(&e)))?;
    Ok(CLIENT.get_or_init(|| client))
}

async fn post(channel: &str, url: &str, body: &Value) -> Result<()> {
    send(channel, http()?.post(url).json(body), &[])
        .await
        .map(drop)
}

/// Calls a Bot API method.
pub(super) async fn telegram_call(
    apis: &Apis,
    token: &str,
    method: &str,
    body: &Value,
) -> Result<Response> {
    let url = format!("{}/bot{token}/{method}", apis.telegram);
    let mut request = http()?.post(url).json(body);
    if let Some(wait) = body["timeout"].as_u64() {
        // Telegram answers a long poll only when that time is over.
        request = request.timeout(HTTP_TIMEOUT + Duration::from_secs(wait));
    }
    send("telegram", request, &[token]).await
}

/// Reasons that contain one of `secrets` are left out of the error.
async fn send(channel: &str, request: RequestBuilder, secrets: &[&str]) -> Result<Response> {
    let (client, request) = request.build_split();
    let mut request = request.map_err(|e| anyhow!(describe(&e.without_url())))?;
    request.timeout_mut().get_or_insert(HTTP_TIMEOUT);
    let response = client
        .execute(request)
        .await
        .map_err(|e| anyhow!(describe(&e.without_url())))?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = (status == StatusCode::TOO_MANY_REQUESTS)
        .then(|| {
            response
                .headers()
                .get(RETRY_AFTER)?
                .to_str()
                .ok()?
                .trim()
                .parse::<f64>()
                .ok()
        })
        .flatten()
        .map(|secs| secs.ceil() as i64);
    let body = read(response, MAX_ERROR_BODY).await.unwrap_or_default();
    let mut reason = reason(channel, &String::from_utf8_lossy(&body));
    if secrets.iter().any(|s| !s.is_empty() && reason.contains(s)) {
        reason.clear();
    }
    Err(Rejected {
        channel: channel.into(),
        status,
        reason,
        retry_after,
    }
    .into())
}

/// A response body of at most `max` bytes.
pub(super) async fn read(mut response: Response, max: usize) -> Result<Vec<u8>> {
    let mut body = vec![];
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| anyhow!(describe(&e.without_url())))?
    {
        if body.len() + chunk.len() > max {
            bail!("the answer is too long");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The service's own explanation. Arbitrary webhooks may echo their secret URL, so theirs is left out.
fn reason(channel: &str, body: &str) -> String {
    let field = |name: &str| {
        let value: Value = serde_json::from_str(body).unwrap_or_default();
        value[name].as_str().unwrap_or_default().to_owned()
    };
    let reason = match channel {
        "slack" if body.chars().all(|c| c.is_ascii_lowercase() || c == '_') => body.to_owned(),
        "discord" => field("message"),
        "telegram" => field("description"),
        "ntfy" => field("error"),
        "pagerduty" => field("message"),
        _ => String::new(),
    };
    truncate(&reason, 200)
}

/// An error with its causes; many libraries only name the real problem in the innermost one.
pub(crate) fn describe(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text = format!("{text}: {cause_text}");
        }
        source = cause.source();
    }
    text
}

/// Shortens to `max` UTF-16 units, the way these services count characters.
pub(super) fn truncate(text: &str, max: usize) -> String {
    if text.encode_utf16().count() <= max {
        return text.to_owned();
    }
    let mut left = max.saturating_sub(1);
    let mut out: String = text
        .chars()
        .take_while(|c| {
            let fits = c.len_utf16() <= left;
            left = left.saturating_sub(c.len_utf16());
            fits
        })
        .collect();
    out.push('…');
    out
}

fn severity(event: &AlertEvent) -> &'static str {
    match event.severity {
        Severity::Info => "INFO",
        Severity::Warning => "WARNING",
        Severity::Critical => "CRITICAL",
    }
}

pub(super) fn title(event: &AlertEvent) -> String {
    let (check, host) = (&event.check, &event.host);
    let what = match event.status.as_str() {
        "summary" => return printable(&format!("Daily summary for {host}")),
        "group" => check.clone(),
        "forecast" => format!("{check}: likely to cause trouble soon"),
        "anomaly" => format!("{check}: unusual value"),
        "server_silent" => format!("{check}: server stopped reporting, noticed"),
        status => format!("{check}: {}", status.replace('_', " ")),
    };
    printable(&format!("[{}] {what} on {host}", severity(event)))
}

fn printable(text: &str) -> String {
    text.replace(char::is_control, " ")
}

pub(super) fn body(event: &AlertEvent) -> String {
    let mut parts = vec![event.detail.trim(), event.message.trim()];
    parts.dedup();
    parts.retain(|part| !part.is_empty());
    parts.join("\n")
}

pub(super) fn plain(event: &AlertEvent) -> String {
    [title(event), body(event), event.time.clone()].join("\n")
}

fn slack(event: &AlertEvent) -> Value {
    // Shortened before escaping, so an entity is never cut in half. Slack allows 40,000 characters.
    let (title, body) = (truncate(&title(event), 300), truncate(&body(event), 3000));
    json!({ "text": format!("*{}*\n{}", escape_mrkdwn(&title), escape_mrkdwn(&body)), "unfurl_links": false })
}

fn escape_mrkdwn(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn discord(event: &AlertEvent) -> Value {
    let color = match (event.status.as_str(), event.severity) {
        ("recovered" | "remediated", _) => 0x2eb67d,
        (_, Severity::Info) => 0x3b82f6,
        (_, Severity::Warning) => 0xf59e0b,
        (_, Severity::Critical) => 0xdc2626,
    };
    json!({
        "embeds": [{
            "title": truncate(&title(event), 256),
            "description": truncate(&body(event), 4096),
            "color": color,
            "timestamp": event.time,
        }],
        "allowed_mentions": { "parse": [] },
    })
}

fn ntfy_message(cfg: &Ntfy, event: &AlertEvent) -> Value {
    let recovery = schedule::is_recovery(event);
    let priority = match event.severity {
        Severity::Info => 3,
        Severity::Warning => 4,
        Severity::Critical => 5,
    };
    // ntfy shows tags with these names as pictures.
    let tag = match (event.status.as_str(), event.severity) {
        _ if recovery => "white_check_mark",
        ("summary", _) => "bar_chart",
        ("approval_needed", _) => "raised_hand",
        (_, Severity::Info) => "information_source",
        (_, Severity::Warning) => "warning",
        (_, Severity::Critical) => "rotating_light",
    };
    let body = match body(event) {
        // ntfy replaces an empty message by "triggered".
        body if body.is_empty() => event.time.clone(),
        body => body,
    };
    json!({
        "topic": cfg.topic,
        "title": truncate(&title(event), 200),
        "message": truncate_bytes(&body, 4000),
        "priority": priority,
        "tags": [tag],
    })
}

/// ntfy turns messages over 4096 bytes into attachments.
fn truncate_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max - '…'.len_utf8();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// What an event does to the incident of its check. Purely informational ones don't page.
pub(super) fn pagerduty_actions(event: &AlertEvent) -> &'static [&'static str] {
    match (event.status.as_str(), event.severity) {
        // Opened and closed at once: a test should reach the phone, but leave nothing behind.
        ("test", _) => &["trigger", "resolve"],
        ("recovered" | "remediated", _) => &["resolve"],
        // The engine never announces the end of a forecast or anomaly, so an incident would stay open.
        ("summary" | "group" | "forecast" | "anomaly", _) | (_, Severity::Info) => &[],
        _ => &["trigger"],
    }
}

fn pagerduty_event(routing_key: &str, action: &str, event: &AlertEvent) -> Value {
    let mut dedup_key = format!("{}/{}", event.host, event.check);
    if dedup_key.len() > 255 {
        dedup_key = format!("{:x}", Sha256::digest(&dedup_key));
    }
    let mut message = json!({
        "routing_key": routing_key,
        "event_action": action,
        "dedup_key": dedup_key,
    });
    if action == "trigger" {
        message["payload"] = json!({
            "summary": truncate(&title(event), 1000),
            "source": event.host,
            "severity": event.severity,
            "timestamp": event.time,
            "component": event.check,
            "class": event.status,
            "custom_details": {
                "detail": truncate(&event.detail, 8000),
                "message": truncate(&event.message, 8000),
            },
        });
    }
    message
}

fn telegram_message(chat_id: &str, event: &AlertEvent) -> Value {
    json!({ "chat_id": chat_id, "text": truncate(&plain(event), 4096), "link_preview_options": { "is_disabled": true } })
}

fn email_message(cfg: &Email, event: &AlertEvent) -> Result<Message> {
    let mut message = Message::builder()
        .from(cfg.from.parse().context("email from address")?)
        .subject(truncate(&title(event), 200))
        .message_id(None)
        .header(ContentType::TEXT_PLAIN);
    for to in &cfg.to {
        message = message.to(to.parse().context("email to address")?);
    }
    Ok(message.body(plain(event))?)
}

async fn email(cfg: &Email, event: &AlertEvent) -> Result<()> {
    type Smtp = AsyncSmtpTransport<Tokio1Executor>;
    let message = email_message(cfg, event)?;
    let relay = if cfg.smtp_port == 465 {
        Smtp::relay(&cfg.smtp_host)
    } else {
        Smtp::starttls_relay(&cfg.smtp_host)
    };
    let mut smtp = relay
        .map_err(|e| anyhow!(describe(&e)))?
        .port(cfg.smtp_port)
        .timeout(Some(EMAIL_TIMEOUT));
    if !cfg.username.is_empty() {
        smtp = smtp.credentials(Credentials::new(cfg.username.clone(), cfg.password.clone()));
    }
    // lettre's own timeout is per step; this one covers the whole delivery.
    match tokio::time::timeout(EMAIL_TIMEOUT, smtp.build().send(message)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(anyhow!(describe(&e))),
        Err(_) => bail!("email timed out after {}s", EMAIL_TIMEOUT.as_secs()),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::config::Hook;
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    /// Answers every request the same way. Returns a URL with a secret path, and the bodies received.
    pub async fn serve(
        status: &'static str,
        headers: &'static str,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        serve_with(status, headers, |_| "SECRET".into()).await
    }

    /// Like `serve`, with an answer for each request, given as its head and body.
    pub async fn serve_with(
        status: &'static str,
        headers: &'static str,
        answer: impl Fn(&str) -> String + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/SECRET", listener.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(vec![]));
        let received = bodies.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut bytes = vec![];
                let (raw, body) = loop {
                    assert!(socket.read_buf(&mut bytes).await.unwrap() > 0, "cut off");
                    // A read may end in the middle of a character.
                    let Ok(raw) = std::str::from_utf8(&bytes) else {
                        continue;
                    };
                    let Some((head, body)) = raw.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let head = head.to_ascii_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    if body.len() >= length {
                        break (raw, body.to_owned());
                    }
                };
                received.lock().unwrap().push(body);
                let text = answer(raw);
                let answer = format!(
                    "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
                socket.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        (url, bodies)
    }

    async fn deliver(cfg: &Config, channel: &str, event: &AlertEvent) -> Result<()> {
        super::deliver(cfg, &Apis::default(), channel, event).await
    }

    pub fn event(detail: &str) -> AlertEvent {
        AlertEvent {
            check: "root-disk".into(),
            status: "gave_up".into(),
            detail: detail.into(),
            time: "2026-01-01T00:00:00Z".into(),
            message: "look & see".into(),
            severity: Severity::Critical,
            host: "web1".into(),
        }
    }

    fn webhook(url: &str) -> Config {
        Config {
            webhook_url: url.into(),
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn webhook_posts_the_event() {
        let (url, bodies) = serve("200 OK", "").await;
        deliver(&webhook(&url), "webhook", &event("91%"))
            .await
            .unwrap();
        let sent: AlertEvent = serde_json::from_str(&bodies.lock().unwrap()[0]).unwrap();
        assert_eq!(sent, event("91%"));
    }

    #[tokio::test]
    async fn errors_name_the_status_and_hide_the_url() {
        let (url, _) = serve("500 Internal Server Error", "").await;
        let err = deliver(&webhook(&url), "webhook", &event(""))
            .await
            .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "webhook returned 500 Internal Server Error"
        );

        let mut cfg = webhook("http://127.0.0.1:1/SECRET");
        cfg.channels.slack = Some(Hook {
            url: "not a url SECRET".into(),
        });
        for channel in ["webhook", "slack"] {
            let text = format!(
                "{:?}",
                deliver(&cfg, channel, &event("")).await.unwrap_err()
            );
            assert!(
                !text.contains("SECRET") && !text.contains("127.0.0.1"),
                "{text}"
            );
        }
    }

    #[tokio::test]
    async fn redirects_to_get_are_failures() {
        let (url, _) = serve("302 Found", "location: /SECRET\r\n").await;
        let err = deliver(&webhook(&url), "webhook", &event(""))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "webhook returned 302 Found");
    }

    #[tokio::test]
    async fn rate_limits_carry_the_wait() {
        let (url, _) = serve("429 Too Many Requests", "retry-after: 42\r\n").await;
        let err = deliver(&webhook(&url), "webhook", &event(""))
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<Rejected>().unwrap().retry_after,
            Some(42)
        );
    }

    #[test]
    fn truncates_on_char_boundaries() {
        assert_eq!(truncate("héllo", 5), "héllo");
        assert_eq!(truncate("héllo!", 5), "héll…");
        assert_eq!(truncate("🦀🦀🦀", 4), "🦀…");
        assert_eq!(
            truncate(&"x".repeat(5000), 4096).encode_utf16().count(),
            4096
        );
    }

    #[test]
    fn slack_is_escaped() {
        let text = slack(&event("<!channel> a>b"))["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            text,
            "*[CRITICAL] root-disk: gave up on web1*\n&lt;!channel&gt; a&gt;b\nlook &amp; see"
        );
    }

    #[test]
    fn discord_fits_limits_and_mentions_nobody() {
        let message = discord(&event(&"é".repeat(9000)));
        assert_eq!(
            message["embeds"][0]["description"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            4096
        );
        assert_eq!(message["embeds"][0]["color"], 0xdc2626);
        assert_eq!(message["allowed_mentions"], json!({ "parse": [] }));
    }

    #[test]
    fn telegram_is_plain_text() {
        let message = telegram_message("42", &event(&"<b>".repeat(3000)));
        assert_eq!(message["text"].as_str().unwrap().chars().count(), 4096);
        assert!(message.get("parse_mode").is_none());
    }

    #[test]
    fn reasons_come_from_known_services_only() {
        assert_eq!(
            reason("telegram", r#"{"ok":false,"description":"chat not found"}"#),
            "chat not found"
        );
        assert_eq!(reason("slack", "no_service"), "no_service");
        assert_eq!(reason("slack", "<html>"), "");
        assert_eq!(reason("webhook", "/SECRET not found"), "");
    }

    #[test]
    fn email_headers_cannot_be_injected() {
        let cfg = Email {
            smtp_host: "localhost".into(),
            smtp_port: 25,
            username: String::new(),
            password: String::new(),
            from: "AutoOps <a@example.com>".into(),
            to: vec!["b@example.com".into(), "c@example.com".into()],
        };
        let mut event = event("d");
        event.check = "x\r\nBcc: evil@example.com".into();
        let raw = String::from_utf8(email_message(&cfg, &event).unwrap().formatted()).unwrap();
        assert!(raw.contains("To: b@example.com, c@example.com"), "{raw}");
        assert!(!raw.contains("\nBcc:"), "{raw}");
    }

    #[test]
    fn every_status_has_a_title() {
        let title = |status: &str| {
            title(&AlertEvent {
                status: status.into(),
                severity: Severity::Warning,
                ..event("")
            })
        };
        for (status, expected) in [
            ("unhealthy", "[WARNING] root-disk: unhealthy on web1"),
            (
                "forecast",
                "[WARNING] root-disk: likely to cause trouble soon on web1",
            ),
            ("anomaly", "[WARNING] root-disk: unusual value on web1"),
            (
                "server_silent",
                "[WARNING] root-disk: server stopped reporting, noticed on web1",
            ),
            ("summary", "Daily summary for web1"),
        ] {
            assert_eq!(title(status), expected);
        }
    }

    #[tokio::test]
    async fn ntfy_keeps_its_topic_secret() {
        let (url, bodies) = serve_with("403 Forbidden", "", |_| {
            r#"{"error":"topic TOPIC is forbidden"}"#.into()
        })
        .await;
        let mut cfg = Config::default();
        cfg.channels.ntfy = Some(Ntfy {
            server: url,
            topic: "TOPIC".into(),
            token: "tk_1".into(),
        });
        let err = deliver(&cfg, "ntfy", &event("é".repeat(5000).as_str()))
            .await
            .unwrap_err();
        assert_eq!(format!("{err:#}"), "ntfy returned 403 Forbidden");
        let sent: Value = serde_json::from_str(&bodies.lock().unwrap()[0]).unwrap();
        assert_eq!(sent["topic"], "TOPIC");
        assert_eq!(sent["priority"], 5);
        assert_eq!(sent["tags"], json!(["rotating_light"]));
        assert!(sent["message"].as_str().unwrap().len() <= 4000);
    }

    #[tokio::test]
    async fn pagerduty_opens_and_closes_one_incident_per_check() {
        let (url, bodies) = serve("202 Accepted", "").await;
        let apis = Apis {
            pagerduty: url,
            ..Apis::default()
        };
        let mut cfg = Config::default();
        cfg.channels.pagerduty = Some(crate::config::Pagerduty {
            routing_key: "KEY".into(),
        });
        for (status, severity) in [
            ("gave_up", Severity::Critical),
            ("unhealthy", Severity::Info),
            ("summary", Severity::Info),
            ("recovered", Severity::Info),
            ("test", Severity::Info),
        ] {
            let event = AlertEvent {
                status: status.into(),
                severity,
                ..event("91%")
            };
            super::deliver(&cfg, &apis, "pagerduty", &event)
                .await
                .unwrap();
        }
        let sent: Vec<Value> = bodies
            .lock()
            .unwrap()
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        let actions: Vec<_> = sent.iter().map(|s| &s["event_action"]).collect();
        assert_eq!(actions, ["trigger", "resolve", "trigger", "resolve"]);
        assert!(sent.iter().all(|s| s["dedup_key"] == "web1/root-disk"));
        assert_eq!(sent[0]["payload"]["severity"], "critical");
        assert_eq!(sent[0]["payload"]["custom_details"]["detail"], "91%");
        assert!(sent[1].get("payload").is_none());
    }

    #[tokio::test]
    async fn long_answers_are_refused() {
        let (url, _) = serve_with("200 OK", "", |_| "x".repeat(100)).await;
        for (max, ok) in [(100, true), (99, false)] {
            let response = http().unwrap().post(&url).body("x").send().await.unwrap();
            assert_eq!(read(response, max).await.is_ok(), ok);
        }
    }
}
