//! `channel`: sets up where alerts go. Secrets are typed in, never passed on the command line.
use super::{command, file, saved_note, warn_if_shared};
use crate::{
    alert::{Alerter, describe, http},
    config::Config,
    store::Store,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use file::Map;
use serde_json::{Value, json};
use std::{
    io::{BufRead as _, Read as _, Write as _},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

const NAMES: [&str; 6] = ["telegram", "slack", "discord", "email", "ntfy", "pagerduty"];
const WAIT_FOR_MESSAGE: Duration = Duration::from_secs(5 * 60);
const MAX_ANSWER: usize = 1024 * 1024;

const HELP: &str = "\
Usage: autoops-sentinel channel <telegram|slack|discord|email|ntfy|pagerduty> [remove]

Sets up where alerts are sent. It asks for everything it needs, and passwords
and tokens stay invisible while you type or paste them.

  telegram    a Telegram bot, with buttons to approve fixes. Free
  ntfy        the ntfy app on your phone. Free, and needs no account
  slack       a Slack channel, through an incoming webhook
  discord     a Discord channel, through a webhook
  email       your own mail account
  pagerduty   PagerDuty, for on-call teams

Example: sudo autoops-sentinel channel telegram
";

pub fn help(config: &Path) -> Result<()> {
    print!("{HELP}");
    if let Ok(cfg) = Config::load(config) {
        let set_up = set_up(&cfg);
        let list = if set_up.is_empty() {
            "none".into()
        } else {
            set_up.join(", ")
        };
        println!("\nSet up now: {list}");
    }
    Ok(())
}

fn set_up(cfg: &Config) -> Vec<&'static str> {
    let c = &cfg.channels;
    let on = [
        c.telegram.is_some(),
        c.slack.is_some(),
        c.discord.is_some(),
        c.email.is_some(),
        c.ntfy.is_some(),
        c.pagerduty.is_some(),
    ];
    NAMES
        .into_iter()
        .zip(on)
        .filter_map(|(name, on)| on.then_some(name))
        .collect()
}

pub async fn run(config: &Path, words: &[&str]) -> Result<()> {
    let name = NAMES.into_iter().find(|n| *n == words[0].to_lowercase());
    let Some(name) = name else {
        bail!(
            "{:?} is not a channel. The channels are: {}",
            words[0],
            NAMES.join(", ")
        );
    };
    match words[1..] {
        [] => {}
        ["remove"] => return remove(config, name),
        _ => bail!(
            "write only: channel {name}, or: channel {name} remove. Anything secret is asked for"
        ),
    }
    // Problems with the file should come up before all the questions.
    if file::read(config)?.is_some() {
        file::load(config)?;
    }

    let fields = match name {
        "telegram" => telegram().await?,
        "slack" => hook(
            "In Slack, create an incoming webhook: https://api.slack.com/messaging/webhooks",
            "https://hooks.slack.com/",
        )?,
        "discord" => hook(
            "In Discord, open the channel's settings, then Integrations, Webhooks, New Webhook, Copy URL.",
            "https://discord.com/api/webhooks/",
        )?,
        "email" => email()?,
        "ntfy" => ntfy()?,
        _ => pagerduty()?,
    };
    if confirm("Send a test alert now?", true)?
        && let Err(e) = test(name, &fields).await
    {
        println!("The test failed: {e:#}");
        ensure!(
            confirm("Save it anyway?", false)?,
            "nothing was saved. Try again with: {}",
            command(config, &format!("channel {name}"))
        );
    }
    let (_, saved) = file::change(config, true, |root| put(root, name, fields))?;
    println!("Alerts now also go to {name}.");
    if saved.changed {
        println!("{}", saved_note(config, &saved));
    }
    warn_if_shared(config);
    println!(
        "\nTo undo this: {}",
        command(config, &format!("channel {name} remove"))
    );
    Ok(())
}

/// Other settings of the channel, such as `buttons`, stay.
fn put(root: &mut Map, name: &str, fields: Map) -> Result<()> {
    let channel = file::section(file::section(root, "channels")?, name)?;
    for (key, value) in fields {
        file::put(channel, &key, value);
    }
    Ok(())
}

fn remove(config: &Path, name: &str) -> Result<()> {
    let (was, saved) = file::change(config, false, |root| {
        Ok(file::get_mut(root, "channels")
            .and_then(Value::as_object_mut)
            .is_some_and(|channels| file::take(channels, name)))
    })?;
    ensure!(was, "{name} was not set up");
    println!("Removed {name}. Alerts no longer go there.");
    println!("{}", saved_note(config, &saved));
    println!("The backup file still holds the old secret until your next change.");
    Ok(())
}

async fn test(name: &str, fields: &Map) -> Result<()> {
    let cfg = Config::parse(&json!({"channels": {name: fields}}).to_string())?;
    let results = Alerter::new(Arc::new(cfg), Store::in_memory()?)
        .test()
        .await;
    match results.into_iter().next() {
        Some((_, None)) => {
            println!("Sent. Check that it arrived.");
            Ok(())
        }
        Some((_, Some(error))) => bail!(error),
        None => bail!("this version can't send to {name}"),
    }
}

fn object(value: Value) -> Map {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn hook(how: &str, start: &str) -> Result<Map> {
    println!("{how}");
    let url = secret("Paste the webhook address (it stays invisible)")?;
    ensure!(
        url.starts_with("https://"),
        "that is not a webhook address: it should start with {start}"
    );
    if !url.starts_with(start) {
        println!("Note: such an address usually starts with {start}");
    }
    Ok(object(json!({ "url": url })))
}

fn email() -> Result<Map> {
    println!(
        "Your mail provider's help pages list its SMTP server. With Gmail, use smtp.gmail.com and an app password."
    );
    let host = ask("SMTP server", None)?;
    let port: u16 = ask("Port", Some("587"))?
        .parse()
        .ok()
        .filter(|port| *port > 0)
        .context("the port must be a number, usually 587 or 465")?;
    let username = ask("User name", None)?;
    let password = secret("Password (it stays invisible)")?;
    let from = ask(
        "Send from",
        username.contains('@').then_some(username.as_str()),
    )?;
    let to = ask("Send to (separate several with commas)", Some(&from))?;
    let to: Vec<&str> = to
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    for address in to.iter().chain([&from.as_str()]) {
        ensure!(
            address.parse::<lettre::message::Mailbox>().is_ok(),
            "{address:?} is not an email address"
        );
    }
    Ok(object(json!({
        "smtp_host": host, "smtp_port": port, "username": username, "password": password,
        "from": from, "to": to,
    })))
}

fn ntfy() -> Result<Map> {
    println!(
        "Install the ntfy app on your phone. Anyone who knows the topic name can read your alerts, so it should be hard to guess."
    );
    let server = ask("Server", Some("https://ntfy.sh"))?;
    ensure!(
        server.starts_with("https://") || server.starts_with("http://"),
        "the server address must start with https://"
    );
    let mut topic = ask("Topic", Some("make one up"))?;
    if topic == "make one up" {
        topic = format!("autoops-{:016x}", rand::random::<u64>());
        println!("Your topic is {topic}\nIn the app, tap + and subscribe to it.");
    }
    ensure!(
        topic.len() <= 64
            && topic
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
        "a topic has only letters, digits, - and _, and at most 64 of them"
    );
    let token = secret_or_empty("Access token (just press Enter if you have none)")?;
    let mut fields = object(json!({"server": server.trim_end_matches('/'), "topic": topic}));
    // Also overwrites the token of an earlier setup.
    fields.insert("token".into(), token.into());
    Ok(fields)
}

fn pagerduty() -> Result<Map> {
    println!(
        "In PagerDuty, open your service, then Integrations, add \"Events API V2\" and copy its Integration Key."
    );
    let key = secret("Paste the key (it stays invisible)")?;
    ensure!(
        key.len() == 32 && key.chars().all(|c| c.is_ascii_alphanumeric()),
        "that is not an integration key: it has 32 letters and digits"
    );
    Ok(object(json!({ "routing_key": key })))
}

// ---- Telegram ----

async fn telegram() -> Result<Map> {
    println!(
        "1. In Telegram, open a chat with @BotFather, send /newbot and answer its questions.\n2. It gives you a token that looks like 123456789:AbC-dEf..."
    );
    let token = secret("Paste the token here (it stays invisible)")?;
    ensure!(
        is_bot_token(&token),
        "that is not a bot token: it has a number, a colon, and then about 35 letters and digits"
    );
    let me = telegram_call(&token, "getMe", json!({})).await?;
    let bot = me["username"].as_str().unwrap_or_default();
    let bot: String = bot
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();

    // Whoever is in the chat can approve commands that run as root, so a stranger who happens to
    // write to the bot must not be picked up. Only the person at this terminal knows the code.
    let code = rand::random_range(100_000..1_000_000).to_string();
    println!(
        "\nThe token works. Now open https://t.me/{bot}?start={code} and press Start,\nor send this message to @{bot}: {code}\n(For a group: add the bot to it, and send /start {code} there.)\n\nWaiting for your message..."
    );
    let chat = wait_for_code(&token, &code).await?;
    println!("Found it: {}.", chat.title);
    let mut fields = object(json!({"bot_token": token, "chat_id": chat.id.to_string()}));
    if chat.private {
        fields.insert("allowed_users".into(), json!([]));
    } else {
        fields.insert("allowed_users".into(), json!([chat.sender]));
        println!(
            "In this group, only you can use the buttons. To allow others, see channels.telegram.allowed_users in: set settings"
        );
    }
    Ok(fields)
}

fn is_bot_token(token: &str) -> bool {
    token.split_once(':').is_some_and(|(id, key)| {
        !id.is_empty()
            && id.chars().all(|c| c.is_ascii_digit())
            && (30..=64).contains(&key.len())
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    })
}

async fn wait_for_code(token: &str, code: &str) -> Result<Chat> {
    let begin = Instant::now();
    let mut offset = 0;
    while begin.elapsed() < WAIT_FOR_MESSAGE {
        let body = json!({"offset": offset, "timeout": 20, "allowed_updates": ["message", "channel_post"]});
        let updates = telegram_call(token, "getUpdates", body).await?;
        offset = next_offset(&updates).unwrap_or(offset);
        if let Some(chat) = find_chat(&updates, code) {
            // Marks the message as read, so that the agent doesn't see it as a command.
            let body = json!({"offset": offset, "timeout": 0});
            let _ = telegram_call(token, "getUpdates", body).await;
            return Ok(chat);
        }
    }
    bail!("no message arrived within 5 minutes. Nothing was saved; run the command again")
}

#[derive(Debug, PartialEq)]
struct Chat {
    id: i64,
    title: String,
    private: bool,
    sender: i64,
}

/// The chat whose message holds the code.
fn find_chat(updates: &Value, code: &str) -> Option<Chat> {
    updates.as_array()?.iter().find_map(|update| {
        let message = [&update["message"], &update["channel_post"]]
            .into_iter()
            .find(|m| m.is_object())?;
        message["text"]
            .as_str()?
            .split_whitespace()
            .any(|word| word == code)
            .then_some(())?;
        let chat = &message["chat"];
        let title = ["title", "first_name", "username"]
            .into_iter()
            .find_map(|key| chat[key].as_str())
            .unwrap_or("your chat");
        Some(Chat {
            id: chat["id"].as_i64()?,
            title: title.chars().filter(|c| !c.is_control()).take(60).collect(),
            private: chat["type"] == "private",
            sender: message["from"]["id"].as_i64().unwrap_or_default(),
        })
    })
}

fn next_offset(updates: &Value) -> Option<i64> {
    let ids = updates.as_array()?.iter();
    ids.filter_map(|u| u["update_id"].as_i64())
        .max()
        .map(|id| id + 1)
}

/// Errors never contain the address, which holds the token.
async fn telegram_call(token: &str, method: &str, body: Value) -> Result<Value> {
    let failed = |e: reqwest::Error| anyhow!("Telegram: {}", describe(&e.without_url()));
    let mut response = http()?
        .post(format!("https://api.telegram.org/bot{token}/{method}"))
        .timeout(Duration::from_secs(40))
        .json(&body)
        .send()
        .await
        .map_err(failed)?;
    let mut bytes = vec![];
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        bytes.extend_from_slice(&chunk);
        ensure!(
            bytes.len() <= MAX_ANSWER,
            "Telegram: the answer is too long"
        );
    }
    telegram_result(serde_json::from_slice(&bytes).unwrap_or_default())
}

fn telegram_result(mut answer: Value) -> Result<Value> {
    if answer["ok"] == true {
        return Ok(answer["result"].take());
    }
    let reason = answer["description"]
        .as_str()
        .unwrap_or("unexpected answer");
    match answer["error_code"].as_i64() {
        Some(401 | 404) => bail!("Telegram doesn't know this token. Copy it again from @BotFather"),
        Some(409) if reason.contains("webhook") => {
            bail!(
                "this bot is used by another program (it has a webhook). Create a new bot for AutoOps"
            )
        }
        Some(409) => bail!(
            "another program is reading this bot's messages, probably the running agent. Stop it with: sudo systemctl stop autoops-sentinel. Then run this again, and start it afterwards"
        ),
        _ => bail!("Telegram: {reason}"),
    }
}

// ---- questions ----

fn read_line() -> Result<String> {
    std::io::stdout().flush()?;
    let mut line = String::new();
    let read = std::io::stdin()
        .lock()
        .take(4096)
        .read_line(&mut line)
        .context("read your answer")?;
    ensure!(read > 0, "no answer was given, so nothing was changed");
    Ok(line.trim().to_owned())
}

/// Asks until there is an answer; Enter takes the default.
fn ask(question: &str, default: Option<&str>) -> Result<String> {
    loop {
        match default {
            Some(default) => print!("{question} [{default}]: "),
            None => print!("{question}: "),
        }
        let answer = read_line()?;
        if !answer.is_empty() {
            return Ok(answer);
        }
        if let Some(default) = default {
            return Ok(default.to_owned());
        }
    }
}

fn confirm(question: &str, default: bool) -> Result<bool> {
    loop {
        print!("{question} [{}]: ", if default { "Y/n" } else { "y/N" });
        match read_line()?.to_lowercase().as_str() {
            "" => return Ok(default),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => println!("Please answer y or n."),
        }
    }
}

/// Asks for something that must not appear on the screen.
pub fn secret(question: &str) -> Result<String> {
    let answer = secret_or_empty(question)?;
    ensure!(
        !answer.is_empty(),
        "nothing was entered, so nothing was changed"
    );
    Ok(answer)
}

fn secret_or_empty(question: &str) -> Result<String> {
    print!("{question}: ");
    let _hidden = Hidden::start()?;
    read_line()
}

/// Turns off the terminal's echo until dropped. Piped input has none.
struct Hidden {
    #[cfg(unix)]
    before: Option<nix::sys::termios::Termios>,
}

impl Hidden {
    #[cfg(unix)]
    fn start() -> Result<Self> {
        use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};
        let stdin = std::io::stdin();
        let Ok(before) = tcgetattr(&stdin) else {
            return Ok(Self { before: None });
        };
        let mut quiet = before.clone();
        quiet.local_flags.remove(LocalFlags::ECHO);
        quiet.local_flags.insert(LocalFlags::ECHONL);
        tcsetattr(&stdin, SetArg::TCSADRAIN, &quiet).context("hide what you type")?;
        Ok(Self {
            before: Some(before),
        })
    }

    #[cfg(not(unix))]
    fn start() -> Result<Self> {
        Ok(Self {})
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(before) = &self.before {
            use nix::sys::termios::{SetArg, tcsetattr};
            let _ = tcsetattr(std::io::stdin(), SetArg::TCSADRAIN, before);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_only_the_chat_that_sent_the_code() {
        let updates = json!([
            {"update_id": 7, "message": {"text": "hello 1234567", "from": {"id": 1}, "chat": {"id": 1, "type": "private", "first_name": "Stranger"}}},
            {"update_id": 8, "message": {"from": {"id": 1}, "chat": {"id": 1, "type": "private"}}},
            {"update_id": 9, "message": {"text": "/start 123456", "from": {"id": 5}, "chat": {"id": -100, "type": "supergroup", "title": "Ops\u{1b}"}}},
        ]);
        let chat = find_chat(&updates, "123456").unwrap();
        assert_eq!(
            chat,
            Chat {
                id: -100,
                title: "Ops".into(),
                private: false,
                sender: 5
            }
        );
        assert_eq!(find_chat(&updates, "999999"), None);
        assert_eq!(next_offset(&updates), Some(10));
        assert_eq!(next_offset(&json!([])), None);
    }

    #[test]
    fn telegram_answers() {
        let ok = telegram_result(json!({"ok": true, "result": [1]})).unwrap();
        assert_eq!(ok, json!([1]));
        for (answer, expected) in [
            (
                json!({"ok": false, "error_code": 401, "description": "Unauthorized"}),
                "doesn't know",
            ),
            (
                json!({"ok": false, "error_code": 409, "description": "Conflict: terminated by other getUpdates request"}),
                "systemctl stop",
            ),
            (
                json!({"ok": false, "error_code": 409, "description": "Conflict: can't use getUpdates method while webhook is active"}),
                "new bot",
            ),
            (Value::Null, "unexpected answer"),
        ] {
            let error = telegram_result(answer).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn recognizes_bot_tokens() {
        assert!(is_bot_token(&format!("123456:{}", "aB-_5".repeat(7))));
        for bad in [
            "",
            "123456",
            "123:short",
            "abc:aB-_5aB-_5aB-_5aB-_5aB-_5aB-_5",
        ] {
            assert!(!is_bot_token(bad), "{bad}");
        }
    }

    #[test]
    fn keeps_other_settings_of_a_channel() {
        let mut root = object(
            json!({"Channels": {"telegram": {"Bot_Token": "old", "chat_id": "1", "buttons": false}}}),
        );
        put(
            &mut root,
            "telegram",
            object(json!({"bot_token": "new", "chat_id": "2"})),
        )
        .unwrap();
        assert_eq!(
            Value::Object(root.clone()),
            json!({"Channels": {"telegram": {"Bot_Token": "new", "chat_id": "2", "buttons": false}}})
        );
        put(&mut root, "slack", object(json!({"url": "https://x"}))).unwrap();
        let cfg = Config::parse(&Value::Object(root).to_string()).unwrap();
        assert_eq!(set_up(&cfg), ["telegram", "slack"]);
    }
}
