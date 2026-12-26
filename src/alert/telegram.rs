//! The Telegram bot: Approve and Reject buttons, and commands such as /status.
//! Approving runs commands as root, so only configured people in the configured chat are heard.
use super::{
    Alerter, hostname, schedule,
    services::{Rejected, plain, read, telegram_call, title, truncate},
    summary,
};
use crate::{
    config::Telegram,
    duration::GoDuration,
    model::{AlertEvent, Approval, ApprovalStatus, AuditEntry, FixResult, Request, now},
    store::Store,
};
use anyhow::{Context, Result, ensure};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fmt::Write as _,
    time::{Duration, Instant},
};

const POLL_SECS: u64 = 50;
const MAX_ANSWER: usize = 4 * 1024 * 1024;
const FIRST_PAUSE_SECS: u64 = 5;
const MAX_PAUSE_SECS: u64 = 300;
/// Older commands were sent while the agent was down, and may no longer be wanted.
const MAX_COMMAND_AGE_SECS: i64 = 180;
/// Telegram forgets updates after a day, and may restart their numbering after a quiet week.
const OFFSET_TTL_SECS: i64 = 2 * 86_400;
const STRANGER_LOG_EVERY: Duration = Duration::from_secs(600);
const MAX_PAUSE_COMMAND_SECS: i64 = 30 * 86_400;
const MAX_TEXT: usize = 4096;
/// Longer actions can't be shown in full, and nobody should approve what they can't read.
const MAX_ACTIONS: usize = 2500;
const MAX_APPROVALS_SHOWN: usize = 10;
const TAG_KEY: &str = "telegram:tag";

const HELP: &str = "\
/status - how many checks are healthy, and what is not
/approvals - fixes waiting for your approval
/pause 1h - pause fixes and alerts for all checks
/resume - end every active pause
/run <check> - run a check now
/help - this list";

/// The chat that may use buttons and commands. In a group, only listed users may.
pub(super) fn control_chat(cfg: &Telegram) -> Option<i64> {
    let chat: i64 = cfg.chat_id.trim().parse().ok()?;
    (cfg.buttons && (chat > 0 || !cfg.allowed_users.is_empty())).then_some(chat)
}

/// Answers the chat until dropped. Returns at once when buttons are off or not possible.
pub(super) async fn run(alerter: &Alerter) {
    let Some(cfg) = alerter.cfg.channels.telegram.as_ref() else {
        return;
    };
    if !cfg.buttons || cfg.bot_token.is_empty() {
        return;
    }
    let Some(chat) = control_chat(cfg) else {
        crate::warning!(
            "Telegram buttons and commands are off: in a group they need a numeric chat_id and allowed_users"
        );
        return;
    };
    let mut bot = Bot::new(alerter, cfg, chat);
    let mut failures = 0;
    let mut logged = String::new();
    loop {
        let started = Instant::now();
        match bot.poll().await {
            Ok(_) => {
                failures = 0;
                logged.clear();
                // A proxy that answers at once must not make this a busy loop.
                if started.elapsed() < Duration::from_secs(1) {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
            Err(err) => {
                let text = format!("{err:#}");
                // One failure is normal, for example right after a restart.
                if failures > 0 && text != logged {
                    crate::warning!("Telegram buttons and commands are not working", "error" => text, "hint" => hint(&err));
                    logged = text;
                }
                tokio::time::sleep(pause(failures, &err)).await;
                failures += 1;
            }
        }
    }
}

fn hint(err: &anyhow::Error) -> &'static str {
    match err.downcast_ref::<Rejected>().map(|r| r.status) {
        Some(StatusCode::CONFLICT) => {
            "each server needs its own bot, without a webhook; alerts are still sent"
        }
        Some(StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND) => "check bot_token",
        _ => "trying again; alerts are not affected",
    }
}

fn pause(failures: u32, err: &anyhow::Error) -> Duration {
    let asked = err
        .downcast_ref::<Rejected>()
        .and_then(|r| r.retry_after)
        .and_then(|secs| u64::try_from(secs).ok())
        .unwrap_or(0);
    let own = (FIRST_PAUSE_SECS << failures.min(10)).min(MAX_PAUSE_SECS);
    Duration::from_secs(own.max(asked.min(3600)))
}

/// Sends an approval request with its buttons.
pub(super) async fn send_approval(alerter: &Alerter, event: &AlertEvent, id: i64) -> Result<()> {
    let cfg = alerter
        .cfg
        .channels
        .telegram
        .as_ref()
        .context("telegram is not configured")?;
    let store = &alerter.store;
    // Ids start again when `state_dir` moves, and the queue moves along.
    let approval = store.approval(id)?.filter(|a| a.check == event.check);
    let body = match approval {
        Some(approval) => approval_message(store, &cfg.chat_id, &title(event), &approval)?,
        None => json!({ "chat_id": cfg.chat_id, "text": truncate(&plain(event), MAX_TEXT) }),
    };
    telegram_call(&alerter.apis, &cfg.bot_token, "sendMessage", &body)
        .await
        .map(drop)
}

/// The commands come first and in full, because approving runs them.
fn approval_message(
    store: &Store,
    chat_id: &str,
    title: &str,
    approval: &Approval,
) -> Result<Value> {
    let actions = approval.actions.join("\n");
    let mut text = format!("{title}\n\nTo fix it, this would run as root:\n");
    let readable = actions.encode_utf16().count() <= MAX_ACTIONS;
    text.push_str(&truncate(&actions, MAX_ACTIONS));
    let _ = write!(
        text,
        "\n\nProblem: {}\n\nApproval {}",
        truncate(approval.detail.trim(), 800),
        approval.id
    );
    let open = approval.status == ApprovalStatus::Pending && approval.expires_at > now();
    if open {
        let _ = write!(
            text,
            ", valid until {}",
            schedule::clock(approval.expires_at)
        );
        if !readable {
            text.push_str(". It is too long to show here; decide in the dashboard.");
        }
    } else {
        let _ = write!(text, ": {}", closed(approval));
    }
    let mut message = json!({
        "chat_id": chat_id,
        "text": truncate(&text, MAX_TEXT),
        "link_preview_options": { "is_disabled": true },
    });
    if open && readable {
        let tag = tag(store)?;
        let button = |text: &str, verb: &str| json!({ "text": text, "callback_data": format!("{verb}:{tag}:{}", approval.id) });
        message["reply_markup"] = json!({
            "inline_keyboard": [[button("Approve", "approve"), button("Reject", "reject")]]
        });
    }
    Ok(message)
}

/// Why an approval can't be decided any more.
fn closed(approval: &Approval) -> String {
    let by = approval.decided_by.as_deref().unwrap_or("someone");
    match approval.status {
        ApprovalStatus::Approved | ApprovalStatus::Used => format!("already approved by {by}"),
        ApprovalStatus::Denied => format!("already rejected by {by}"),
        ApprovalStatus::Pending | ApprovalStatus::Expired => {
            "it expired or is no longer needed".into()
        }
    }
}

/// Marks this database's buttons. Approval ids start at 1 everywhere, so without it a button from
/// another server with the same bot, or from before a reinstall, could approve something else.
fn tag(store: &Store) -> Result<String> {
    let fresh = format!("{:016x}", rand::random::<u64>());
    // Another process may store one at the same moment.
    store.execute(
        "INSERT OR IGNORE INTO settings (key, value) VALUES (?1, ?2)",
        [TAG_KEY, &fresh],
    )?;
    store.setting(TAG_KEY)?.context("read the button tag")
}

/// The approval id and decision of a button of this server.
fn parse_button(data: &str, tag: &str) -> Option<(i64, bool)> {
    let mut parts = data.split(':');
    let approve = match parts.next()? {
        "approve" => true,
        "reject" => false,
        _ => return None,
    };
    let ours = parts.next()? == tag;
    let id = parts.next()?.parse().ok()?;
    (ours && parts.next().is_none()).then_some((id, approve))
}

#[derive(Debug, PartialEq)]
enum Command<'a> {
    Status,
    Approvals,
    Pause(GoDuration),
    Resume,
    Run(&'a str),
    Help,
    /// Something like a command, with what to answer.
    Wrong(&'static str),
}

/// None for ordinary talk and for commands to another bot.
fn parse_command<'a>(text: &'a str, username: &str) -> Option<Command<'a>> {
    let text = text.trim();
    let (name, argument) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let name = name.strip_prefix('/')?;
    let name = match name.split_once('@') {
        Some((name, bot)) if bot.eq_ignore_ascii_case(username) => name,
        Some(_) => return None,
        None => name,
    };
    let argument = argument.trim();
    Some(match name.to_ascii_lowercase().as_str() {
        "status" => Command::Status,
        "approvals" => Command::Approvals,
        "pause" => match argument.parse::<GoDuration>() {
            Ok(time) if (1..=MAX_PAUSE_COMMAND_SECS).contains(&time.as_secs()) => {
                Command::Pause(time)
            }
            _ => Command::Wrong("Say how long, up to 720h. For example: /pause 1h or /pause 30m"),
        },
        "resume" => Command::Resume,
        "run" if argument.is_empty() => {
            Command::Wrong("Say which check to run. For example: /run nginx")
        }
        "run" => Command::Run(argument),
        "help" | "start" => Command::Help,
        _ => Command::Wrong("I don't know that command. /help lists what I can do."),
    })
}

struct Bot<'a> {
    alerter: &'a Alerter,
    cfg: &'a Telegram,
    chat: i64,
    username: Option<String>,
    stranger_logged: Option<Instant>,
}

impl<'a> Bot<'a> {
    fn new(alerter: &'a Alerter, cfg: &'a Telegram, chat: i64) -> Self {
        Self {
            alerter,
            cfg,
            chat,
            username: None,
            stranger_logged: None,
        }
    }

    async fn call(&self, method: &str, body: &Value) -> Result<Value> {
        let apis = &self.alerter.apis;
        let response = telegram_call(apis, &self.cfg.bot_token, method, body).await?;
        let mut answer: Value = serde_json::from_slice(&read(response, MAX_ANSWER).await?)
            .context("telegram sent an unreadable answer")?;
        ensure!(answer["ok"] == true, "telegram refused {method}");
        Ok(answer["result"].take())
    }

    /// Waits for updates and handles them. Returns how many there were.
    async fn poll(&mut self) -> Result<usize> {
        if self.username.is_none() {
            let me = self.call("getMe", &json!({})).await?;
            self.username = Some(me["username"].as_str().unwrap_or_default().to_owned());
        }
        let store = &self.alerter.store;
        let key = self.offset_key();
        let mut request = json!({
            "timeout": POLL_SECS,
            "limit": 20,
            "allowed_updates": ["message", "callback_query"],
        });
        if let Some(offset) = store
            .setting(&key)?
            .and_then(|saved| next_offset(&saved, now()))
        {
            request["offset"] = offset.into();
        }
        let updates = self.call("getUpdates", &request).await?;
        let updates = updates.as_array().context("telegram sent no updates")?;
        for update in updates {
            let id = update["update_id"]
                .as_i64()
                .context("telegram sent an update without a number")?;
            // Saved first: after a crash, a lost command is better than a repeated one.
            self.alerter
                .store
                .set_setting(&key, Some(&format!("{} {}", id + 1, now())))?;
            if let Err(err) = self.handle(update).await {
                crate::warning!("Telegram request failed", "error" => format!("{err:#}"));
            }
        }
        Ok(updates.len())
    }

    /// Each bot numbers its updates itself. The token is a secret, so the key has only its hash.
    fn offset_key(&self) -> String {
        let hash = format!("{:x}", Sha256::digest(&self.cfg.bot_token));
        format!("telegram:offset:{}", &hash[..16])
    }

    async fn handle(&mut self, update: &Value) -> Result<()> {
        if let Some(query) = update.get("callback_query") {
            if self.may(&query["message"]["chat"], &query["from"]) {
                return self.button(query).await;
            }
        } else if let Some(message) = update.get("message") {
            // Without text it is a photo, somebody joining, and so on.
            let Some(text) = message["text"].as_str() else {
                return Ok(());
            };
            if self.may(&message["chat"], &message["from"]) {
                return self.message(message, text).await;
            }
        }
        Ok(())
    }

    fn may(&mut self, chat: &Value, from: &Value) -> bool {
        if allowed(self.cfg, self.chat, chat, from) {
            return true;
        }
        if self
            .stranger_logged
            .is_none_or(|at| at.elapsed() >= STRANGER_LOG_EVERY)
        {
            self.stranger_logged = Some(Instant::now());
            crate::warning!("ignored a Telegram user who is not allowed to use the bot", "user_id" => from["id"], "chat_id" => chat["id"]);
        }
        false
    }

    async fn button(&self, query: &Value) -> Result<()> {
        let store = &self.alerter.store;
        let data = query["data"].as_str().unwrap_or_default();
        let actor = actor(&query["from"]);
        let mut done = None;
        let answer = match tag(store).map(|tag| parse_button(data, &tag)) {
            Ok(None) => {
                "This button belongs to another server or an older installation. Nothing was done."
                    .into()
            }
            Ok(Some((id, approve))) => match decide(store, id, approve, &actor) {
                Ok(text) => {
                    done = Some(text.clone());
                    text
                }
                Err(err) => {
                    crate::error!("Telegram decision not saved", "error" => format!("{err:#}"));
                    "Your decision could not be saved. Please try again.".into()
                }
            },
            Err(err) => {
                crate::error!("Telegram decision not saved", "error" => format!("{err:#}"));
                "Your decision could not be saved. Please try again.".into()
            }
        };
        let answered = self
            .call(
                "answerCallbackQuery",
                &json!({ "callback_query_id": query["id"], "text": truncate(&answer, 200) }),
            )
            .await;
        if let Some(done) = done {
            let message = &query["message"];
            let before = message["text"].as_str().unwrap_or_default();
            let line = format!("\n\n{done} ({})", schedule::clock(now()));
            let room = MAX_TEXT - line.encode_utf16().count().min(MAX_TEXT);
            // Leaving out reply_markup removes the buttons.
            let edit = json!({
                "chat_id": self.chat,
                "message_id": message["message_id"],
                "text": format!("{}{line}", truncate(before, room)).trim(),
                "link_preview_options": { "is_disabled": true },
            });
            self.call("editMessageText", &edit).await?;
        }
        answered.map(drop)
    }

    async fn message(&self, message: &Value, text: &str) -> Result<()> {
        let username = self.username.as_deref().unwrap_or_default();
        let Some(command) = parse_command(text, username) else {
            return Ok(());
        };
        let age = now() - message["date"].as_i64().unwrap_or(0);
        if age > MAX_COMMAND_AGE_SECS {
            crate::info!("ignored an old Telegram command", "age" => format!("{age}s"));
            return Ok(());
        }
        let actor = actor(&message["from"]);
        let reply = match command {
            Command::Approvals => return self.approvals().await,
            command => self.execute(command, &actor).unwrap_or_else(|err| {
                crate::error!("Telegram command failed", "error" => format!("{err:#}"));
                "That did not work: the agent's database is not available.".into()
            }),
        };
        self.say(&reply).await
    }

    async fn say(&self, text: &str) -> Result<()> {
        let body = json!({
            "chat_id": self.chat,
            "text": truncate(text, MAX_TEXT),
            "link_preview_options": { "is_disabled": true },
        });
        self.call("sendMessage", &body).await.map(drop)
    }

    async fn approvals(&self) -> Result<()> {
        let store = &self.alerter.store;
        let pending = store.pending_approvals()?;
        if pending.is_empty() {
            return self.say("Nothing is waiting for your approval.").await;
        }
        for approval in pending.iter().take(MAX_APPROVALS_SHOWN) {
            let title = format!("{} on {}", approval.check, hostname());
            let body = approval_message(store, &self.cfg.chat_id, &title, approval)?;
            self.call("sendMessage", &body).await?;
        }
        if pending.len() > MAX_APPROVALS_SHOWN {
            let more = pending.len() - MAX_APPROVALS_SHOWN;
            self.say(&format!("{more} more are waiting; see the dashboard."))
                .await?;
        }
        Ok(())
    }

    /// Does what the command line does, and returns the answer.
    fn execute(&self, command: Command<'_>, actor: &str) -> Result<String> {
        let store = &self.alerter.store;
        Ok(match command {
            Command::Status => self.status()?,
            // Sent as messages with buttons instead.
            Command::Approvals => String::new(),
            Command::Pause(time) => {
                let until = now() + time.as_secs();
                store.add_maintenance("paused from Telegram", &[], now(), until, actor)?;
                record(store, "", &format!("pause {time}"), actor)?;
                format!(
                    "Fixes and alerts are paused until {}. Checks still run. /resume ends it.",
                    schedule::clock(until)
                )
            }
            Command::Resume => {
                let mut ended = 0;
                for window in store.maintenance()?.iter().filter(|w| w.starts_at <= now()) {
                    if !store.end_maintenance(window.id)? {
                        continue;
                    }
                    ended += 1;
                    if window.checks.is_empty() {
                        record(store, "", "resume", actor)?;
                    }
                    for check in &window.checks {
                        record(store, check, "resume", actor)?;
                    }
                }
                match ended {
                    0 => "Nothing was paused.".into(),
                    1 => "The pause is over. Fixes and alerts are on.".into(),
                    n => format!("{n} pauses are over. Fixes and alerts are on."),
                }
            }
            Command::Run(check) => {
                let names = summary::names(&self.alerter.cfg);
                if !names.iter().any(|name| name == check) {
                    return Ok(format!(
                        "There is no check with that name. The checks are: {}",
                        names.join(", ")
                    ));
                }
                store.add_request(&Request::RunNow(check.into()))?;
                record(store, check, "run", actor)?;
                format!("Running {check} now. /status shows the result.")
            }
            Command::Help => HELP.into(),
            Command::Wrong(answer) => answer.into(),
        })
    }

    fn status(&self) -> Result<String> {
        let store = &self.alerter.store;
        let health = summary::health(&self.alerter.cfg, store)?;
        let mut out = format!("{}: {health}", hostname());
        let time = now();
        for window in store.maintenance()?.iter().filter(|w| w.starts_at <= time) {
            let what = match window.checks.as_slice() {
                [] => "all checks".into(),
                checks => checks.join(", "),
            };
            let until = schedule::clock(window.ends_at);
            let _ = write!(out, "\nPaused until {until}: {what}");
        }
        let waiting = store.pending_approvals()?.len();
        if waiting > 0 {
            let _ = write!(
                out,
                "\nWaiting for your approval: {waiting}. See /approvals"
            );
        }
        Ok(out)
    }
}

/// Both the chat and the person must be right.
fn allowed(cfg: &Telegram, control: i64, chat: &Value, from: &Value) -> bool {
    let (Some(chat_id), Some(user)) = (chat["id"].as_i64(), from["id"].as_i64()) else {
        return false;
    };
    // Anonymous group admins and channel posts all come from the same few bot accounts.
    if chat_id != control || from["is_bot"] != false {
        return false;
    }
    if cfg.allowed_users.is_empty() {
        user > 0 && user == chat_id && chat["type"] == "private"
    } else {
        cfg.allowed_users.contains(&user)
    }
}

/// Decides through the store, which allows each request to be decided once and only in time.
fn decide(store: &Store, id: i64, approve: bool, actor: &str) -> Result<String> {
    if store.decide_approval(id, approve, actor)?.is_some() {
        let verb = if approve { "Approved" } else { "Rejected" };
        let name = actor.trim_start_matches("telegram:");
        return Ok(format!("{verb} by {name}"));
    }
    Ok(match store.approval(id)? {
        Some(approval) => format!("Not changed: {}", closed(&approval)),
        None => "Not changed: this request no longer exists".into(),
    })
}

/// "telegram:<name>" for the audit log. People choose their names, so they are cleaned.
fn actor(from: &Value) -> String {
    let name = ["username", "first_name"]
        .iter()
        .filter_map(|field| from[*field].as_str())
        .map(|name| name.replace(char::is_control, "").trim().to_owned())
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| from["id"].to_string());
    format!("telegram:{}", truncate(&name, 64))
}

/// `saved` is the offset and the time it was saved.
fn next_offset(saved: &str, now: i64) -> Option<i64> {
    let (offset, time) = saved.split_once(' ')?;
    let time: i64 = time.parse().ok()?;
    (now - time < OFFSET_TTL_SECS)
        .then(|| offset.parse().ok())
        .flatten()
}

fn record(store: &Store, check: &str, action: &str, actor: &str) -> Result<()> {
    store.add_audit(&AuditEntry {
        id: 0,
        time: now(),
        check: check.into(),
        action: action.into(),
        level: 0,
        attempt: 0,
        result: FixResult::Succeeded,
        output: String::new(),
        duration_ms: 0,
        actor: actor.into(),
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::services::{Apis, tests::serve_with};
    use super::*;
    use crate::{config::Config, model::Severity};
    use std::sync::{Arc, Mutex};

    const OWNER: i64 = 42;

    fn telegram(chat_id: &str, allowed_users: &[i64]) -> Telegram {
        Telegram {
            bot_token: "1:SECRET".into(),
            chat_id: chat_id.into(),
            buttons: true,
            allowed_users: allowed_users.into(),
        }
    }

    fn user(id: i64) -> Value {
        json!({ "id": id, "is_bot": false, "first_name": "Sam", "username": "sam" })
    }

    /// A server that hands out `updates` once, and the (method, body) of every request.
    struct Fake {
        alerter: Alerter,
        updates: Arc<Mutex<Vec<Value>>>,
        calls: Arc<Mutex<Vec<(String, Value)>>>,
    }

    impl Fake {
        async fn new(telegram: Telegram) -> Self {
            let updates = Arc::new(Mutex::new(vec![]));
            let calls = Arc::new(Mutex::new(vec![]));
            let (queue, seen) = (updates.clone(), calls.clone());
            let (url, _) = serve_with("200 OK", "", move |raw| {
                let (head, body) = raw.split_once("\r\n\r\n").unwrap();
                let path = head.split(' ').nth(1).unwrap();
                assert!(path.contains("/bot1:SECRET/"), "{path}");
                let method = path.rsplit('/').next().unwrap().to_owned();
                let result = match method.as_str() {
                    "getMe" => json!({ "id": 1, "is_bot": true, "username": "ops_bot" }),
                    "getUpdates" => json!(std::mem::take(&mut *queue.lock().unwrap())),
                    _ => json!({}),
                };
                let body = serde_json::from_str(body).unwrap();
                seen.lock().unwrap().push((method, body));
                json!({ "ok": true, "result": result }).to_string()
            })
            .await;
            let mut cfg =
                Config::parse(r#"{"tcp_checks":[{"name":"my db","host":"127.0.0.1","port":1}]}"#)
                    .unwrap();
            cfg.channels.telegram = Some(telegram);
            let mut alerter = Alerter::new(Arc::new(cfg), Store::in_memory().unwrap());
            alerter.apis = Arc::new(Apis {
                telegram: url,
                ..Apis::default()
            });
            Self {
                alerter,
                updates,
                calls,
            }
        }

        /// Handles the updates and returns the calls made because of them.
        async fn handle(&self, updates: &[Value]) -> Vec<(String, Value)> {
            *self.updates.lock().unwrap() = updates.to_vec();
            let cfg = self.alerter.cfg.channels.telegram.as_ref().unwrap();
            let mut bot = Bot::new(&self.alerter, cfg, control_chat(cfg).unwrap());
            assert_eq!(bot.poll().await.unwrap(), updates.len());
            let mut calls = std::mem::take(&mut *self.calls.lock().unwrap());
            calls.retain(|(method, _)| !method.starts_with("get"));
            calls
        }

        fn request(&self) -> i64 {
            self.alerter
                .store
                .request_approval("my db", 0, &["systemctl restart db".into()], "down", 600)
                .unwrap()
                .id
        }

        fn status(&self, id: i64) -> ApprovalStatus {
            self.alerter.store.approval(id).unwrap().unwrap().status
        }
    }

    fn command(text: &str) -> Value {
        let chat = json!({ "id": OWNER, "type": "private" });
        json!({ "update_id": 7, "message": {
            "message_id": 1, "date": now(), "chat": chat, "from": user(OWNER), "text": text } })
    }

    fn press(data: &str, from: i64) -> Value {
        json!({ "update_id": 8, "callback_query": { "id": "q", "from": user(from), "data": data,
            "message": { "message_id": 5, "text": "please approve", "chat": { "id": OWNER, "type": "private" } } } })
    }

    #[test]
    fn who_may_use_it() {
        let private = json!({ "id": 42, "type": "private" });
        let group = json!({ "id": -100, "type": "supergroup" });

        assert_eq!(control_chat(&telegram("42", &[])), Some(42));
        assert_eq!(control_chat(&telegram("-100", &[])), None);
        assert_eq!(control_chat(&telegram("@channel", &[1])), None);
        assert_eq!(control_chat(&telegram("-100", &[7])), Some(-100));

        let owner = telegram("42", &[]);
        assert!(allowed(&owner, 42, &private, &user(42)));
        assert!(!allowed(&owner, 42, &private, &user(43)));
        assert!(!allowed(&owner, 42, &group, &user(42)));
        assert!(!allowed(&owner, 42, &json!({ "id": 42 }), &user(42)));
        assert!(!allowed(&owner, 42, &Value::Null, &Value::Null));

        let team = telegram("-100", &[7]);
        assert!(allowed(&team, -100, &group, &user(7)));
        assert!(!allowed(&team, -100, &group, &user(8)));
        assert!(!allowed(&team, -100, &private, &user(7)));
        let bot = json!({ "id": 7, "is_bot": true });
        assert!(!allowed(&team, -100, &group, &bot));
        // A listed user replaces the owner of the private chat.
        assert!(!allowed(&telegram("42", &[7]), 42, &private, &user(42)));
    }

    #[test]
    fn parses_commands() {
        let parse = |text| parse_command(text, "ops_bot");
        assert_eq!(parse("/status"), Some(Command::Status));
        assert_eq!(parse("/Status@Ops_Bot"), Some(Command::Status));
        assert_eq!(parse("/status@other_bot"), None);
        assert_eq!(parse("status"), None);
        assert_eq!(parse(""), None);
        assert_eq!(
            parse("/pause 1h30m"),
            Some(Command::Pause(GoDuration::secs(5400)))
        );
        for bad in ["/pause", "/pause 0s", "/pause -1h", "/pause 9999h", "/run"] {
            assert!(matches!(parse(bad), Some(Command::Wrong(_))), "{bad}");
        }
        assert_eq!(parse("/run  my db "), Some(Command::Run("my db")));
        assert_eq!(parse("/start"), Some(Command::Help));
    }

    #[test]
    fn buttons_name_their_server_and_approval() {
        assert_eq!(parse_button("approve:ab:12", "ab"), Some((12, true)));
        assert_eq!(parse_button("reject:ab:12", "ab"), Some((12, false)));
        for bad in [
            "approve:cd:12",
            "approve:ab:x",
            "approve:ab",
            "run:ab:12",
            "approve:ab:12:1",
            "",
        ] {
            assert_eq!(parse_button(bad, "ab"), None, "{bad}");
        }
        let store = Store::in_memory().unwrap();
        assert_eq!(tag(&store).unwrap(), tag(&store).unwrap());
        assert_ne!(
            tag(&store).unwrap(),
            tag(&Store::in_memory().unwrap()).unwrap()
        );
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(actor(&user(1)), "telegram:sam");
        let from = json!({ "id": 5, "first_name": "A\nB" });
        assert_eq!(actor(&from), "telegram:AB");
        assert_eq!(actor(&json!({ "id": 5 })), "telegram:5");
    }

    #[test]
    fn old_offsets_are_dropped() {
        assert_eq!(next_offset("12 1000", 1000 + 3600), Some(12));
        assert_eq!(next_offset("12 1000", 1000 + 3 * 86_400), None);
        assert_eq!(next_offset("junk", 0), None);
    }

    #[tokio::test]
    async fn a_button_decides_exactly_one_approval() {
        let fake = Fake::new(telegram("42", &[])).await;
        let (first, second) = (fake.request(), fake.request());
        let event = super::super::new_event("my db", Severity::Critical, "approval_needed", "", "");
        send_approval(&fake.alerter, &event, first).await.unwrap();
        let sent = std::mem::take(&mut *fake.calls.lock().unwrap());
        let text = sent[0].1["text"].as_str().unwrap();
        assert!(text.contains("systemctl restart db"), "{text}");
        let buttons = &sent[0].1["reply_markup"]["inline_keyboard"][0];
        let approve = buttons[0]["callback_data"].as_str().unwrap().to_owned();
        let reject = buttons[1]["callback_data"].as_str().unwrap();
        assert!(approve.len() <= 64);

        // Somebody else, and a button of another server.
        assert!(fake.handle(&[press(&approve, 666)]).await.is_empty());
        let foreign = format!("approve:0123456789abcdef:{first}");
        let calls = fake.handle(&[press(&foreign, OWNER)]).await;
        assert_eq!(calls.len(), 1);
        assert_eq!(fake.status(first), ApprovalStatus::Pending);

        let calls = fake.handle(&[press(&approve, OWNER)]).await;
        let methods: Vec<_> = calls.iter().map(|(method, _)| method.as_str()).collect();
        assert_eq!(methods, ["answerCallbackQuery", "editMessageText"]);
        let edit = &calls[1].1;
        assert_eq!(edit["message_id"], 5);
        assert!(
            edit["text"]
                .as_str()
                .unwrap()
                .starts_with("please approve\n\nApproved by sam (")
        );
        assert_eq!(fake.status(first), ApprovalStatus::Approved);
        assert_eq!(fake.status(second), ApprovalStatus::Pending);
        let decided = fake.alerter.store.approval(first).unwrap().unwrap();
        assert_eq!(decided.decided_by.as_deref(), Some("telegram:sam"));

        // The first decision stands.
        let calls = fake.handle(&[press(reject, OWNER)]).await;
        assert_eq!(
            calls[0].1["text"],
            "Not changed: already approved by telegram:sam"
        );
        assert_eq!(fake.status(first), ApprovalStatus::Approved);
    }

    #[tokio::test]
    async fn expired_or_unreadable_requests_have_no_buttons() {
        let store = Store::in_memory().unwrap();
        let message = |action: &str, ttl| {
            let approval = store
                .request_approval("a", 0, &[action.into()], &"d".repeat(9000), ttl)
                .unwrap();
            approval_message(&store, "42", "t", &approval).unwrap()
        };
        assert!(message("true", 600).get("reply_markup").is_some());
        assert!(message("true", 0).get("reply_markup").is_none());
        let long = message(&"x".repeat(9000), 600);
        assert!(long.get("reply_markup").is_none());
        assert!(
            long["text"]
                .as_str()
                .unwrap()
                .ends_with("decide in the dashboard.")
        );
    }

    #[tokio::test]
    async fn commands_act_and_are_audited() {
        let fake = Fake::new(telegram("42", &[])).await;
        let store = &fake.alerter.store;
        let calls = fake.handle(&[command("/pause 1h")]).await;
        assert_eq!(calls[0].0, "sendMessage");
        let window = store.maintenance().unwrap().remove(0);
        assert_eq!(window.created_by, "telegram:sam");
        assert!(window.checks.is_empty() && window.ends_at > now() + 3500);

        fake.handle(&[command("/run my db"), command("/resume")])
            .await;
        assert!(store.maintenance().unwrap().is_empty());
        assert_eq!(
            store.take_requests().unwrap(),
            [Request::RunNow("my db".into())]
        );
        let audit = store.audit(None, None, 10).unwrap();
        let actions: Vec<_> = audit.iter().map(|e| e.action.as_str()).collect();
        assert_eq!(actions, ["resume", "run", "pause 1h0m0s"]);
        assert!(audit.iter().all(|e| e.actor == "telegram:sam"));

        fake.request();
        let calls = fake
            .handle(&[command("/status"), command("/approvals")])
            .await;
        let text = calls[0].1["text"].as_str().unwrap();
        assert!(text.contains("0 of 1 checks are healthy."), "{text}");
        assert!(calls[1].1.get("reply_markup").is_some());
    }

    #[tokio::test]
    async fn old_and_foreign_commands_do_nothing() {
        let fake = Fake::new(telegram("42", &[])).await;
        let mut old = command("/pause 1h");
        old["message"]["date"] = (now() - 3600).into();
        let mut stranger = command("/pause 1h");
        stranger["message"]["from"] = user(666);
        let odd = json!({ "update_id": 20, "poll": {} });
        assert!(fake.handle(&[old, stranger, odd]).await.is_empty());
        assert!(fake.alerter.store.maintenance().unwrap().is_empty());

        // The next poll confirms them.
        let cfg = fake.alerter.cfg.channels.telegram.as_ref().unwrap();
        Bot::new(&fake.alerter, cfg, OWNER).poll().await.unwrap();
        let calls = fake.calls.lock().unwrap();
        let (_, last) = calls.last().unwrap();
        assert_eq!(last["offset"], 21);
        assert_eq!(
            last["allowed_updates"],
            json!(["message", "callback_query"])
        );
    }

    #[tokio::test]
    async fn conflicts_back_off_without_leaking_the_token() {
        let (url, _) = serve_with("409 Conflict", "", |_| {
            r#"{"ok":false,"error_code":409,"description":"Conflict: webhook is active"}"#.into()
        })
        .await;
        let fake = Fake::new(telegram("42", &[])).await;
        let mut alerter = fake.alerter.clone();
        for (address, expected) in [
            (url.as_str(), "409 Conflict: Conflict: webhook is active"),
            ("http://127.0.0.1:1", ""),
        ] {
            alerter.apis = Arc::new(Apis {
                telegram: address.into(),
                ..Apis::default()
            });
            let cfg = alerter.cfg.channels.telegram.as_ref().unwrap();
            let err = Bot::new(&alerter, cfg, OWNER).poll().await.unwrap_err();
            let text = format!("{err:?}");
            assert!(text.contains(expected), "{text}");
            assert!(!text.contains("SECRET"), "{text}");
            assert_eq!(pause(0, &err), Duration::from_secs(5));
            assert_eq!(pause(50, &err), Duration::from_secs(300));
        }
    }

    #[tokio::test]
    async fn approval_alerts_carry_their_own_id() {
        let fake = Fake::new(telegram("42", &[])).await;
        let first = fake.request();
        let send = || {
            fake.alerter
                .send("my db", Severity::Critical, "approval_needed", "down", "m")
                .unwrap()
        };
        assert!(send());
        // A newer request replaces it before the message goes out.
        fake.alerter.store.cancel_approvals("my db").unwrap();
        let newer = fake.request();
        fake.alerter.flush(Duration::from_secs(20)).await;
        let calls = fake.calls.lock().unwrap();
        let body = &calls[0].1;
        assert!(body.get("reply_markup").is_none());
        let text = body["text"].as_str().unwrap();
        assert!(text.contains(&format!("Approval {first}: it expired")));
        assert_ne!(first, newer);
    }
}
