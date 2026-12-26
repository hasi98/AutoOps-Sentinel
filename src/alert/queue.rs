//! The delivery queue in the database: what may go out now, in which order, and what goes out together.
use super::{
    Severity, epoch, schedule,
    services::{body, title, truncate},
};
use crate::{
    model::{AlertEvent, OutboxItem},
    store::Store,
};
use anyhow::Result;
use rusqlite::params;
use std::collections::{BTreeSet, HashMap};

/// Longest wait of any item. A later time means the clock was set back, so the item is due.
pub(super) const MAX_WAIT_SECS: i64 = 24 * 3600;
/// Fits in one message of every service; ntfy has the smallest limit, 4096 bytes.
const GROUP_BYTES: usize = 2800;
/// Longest detail or message stored per item, in UTF-16 units.
const MAX_TEXT: usize = 16 * 1024;

pub(super) struct Queued {
    pub item: OutboxItem,
    /// The approval this alert asks for. Stored next to the event, whose JSON format is public.
    pub approval: Option<i64>,
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct Plan {
    /// Positions of the items that go out now, as one message.
    pub send: Vec<usize>,
    /// Item ids that must wait, and until when.
    pub postpone: Vec<(i64, i64)>,
}

pub(super) fn add(
    store: &Store,
    channel: &str,
    event: &AlertEvent,
    approval: Option<i64>,
    not_before: i64,
) -> Result<()> {
    let mut json = serde_json::to_value(AlertEvent {
        detail: truncate(&event.detail, MAX_TEXT),
        message: truncate(&event.message, MAX_TEXT),
        ..event.clone()
    })?;
    if let Some(id) = approval {
        json["approval_id"] = id.into();
    }
    store.execute(
        "INSERT INTO outbox (channel, event, attempts, next_try_at) VALUES (?1, ?2, 0, ?3)",
        params![channel, json.to_string(), not_before],
    )?;
    Ok(())
}

pub(super) fn due_channels(store: &Store, now: i64) -> Result<BTreeSet<String>> {
    let rows = store.rows(
        "SELECT DISTINCT channel FROM outbox WHERE next_try_at <= ?1 OR next_try_at > ?1 + ?2",
        [now, MAX_WAIT_SECS],
        |r| r.get(0),
    )?;
    Ok(rows.into_iter().collect())
}

/// Everything still queued for a channel, oldest first.
pub(super) fn pending(store: &Store, channel: &str) -> Result<Vec<Queued>> {
    type Raw = (i64, String, u32, i64);
    let rows: Vec<Raw> = store.rows(
        "SELECT id, event, attempts, next_try_at FROM outbox WHERE channel = ?1 ORDER BY id",
        [channel],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    rows.into_iter()
        .map(|(id, event, attempts, next_try_at)| {
            let json: serde_json::Value = serde_json::from_str(&event)?;
            Ok(Queued {
                approval: json["approval_id"].as_i64(),
                item: OutboxItem {
                    id,
                    channel: channel.to_owned(),
                    event: serde_json::from_value(json)?,
                    attempts,
                    next_try_at,
                },
            })
        })
        .collect()
}

/// One statement, so that a group is never removed by halves.
pub(super) fn remove(store: &Store, ids: &[i64]) -> Result<()> {
    store.execute(
        "DELETE FROM outbox WHERE id IN (SELECT value FROM json_each(?1))",
        [serde_json::to_string(ids)?],
    )?;
    Ok(())
}

pub(super) fn retry(store: &Store, ids: &[i64], at: i64) -> Result<()> {
    store.execute(
        "UPDATE outbox SET attempts = attempts + 1, next_try_at = ?2
         WHERE id IN (SELECT value FROM json_each(?1))",
        params![serde_json::to_string(ids)?, at],
    )?;
    Ok(())
}

pub(super) fn postpone(store: &Store, id: i64, until: i64) -> Result<()> {
    store.execute(
        "UPDATE outbox SET next_try_at = ?2 WHERE id = ?1",
        [id, until],
    )?;
    Ok(())
}

/// Ends the grouping wait of everything not tried yet.
pub(super) fn release(store: &Store, now: i64) -> Result<()> {
    store.execute(
        "UPDATE outbox SET next_try_at = ?1 WHERE attempts = 0 AND next_try_at > ?1",
        [now],
    )?;
    Ok(())
}

fn is_due(item: &OutboxItem, now: i64) -> bool {
    item.next_try_at <= now || item.next_try_at > now + MAX_WAIT_SECS
}

/// Decides what a channel sends next. `held` tells whether quiet hours hold back an event now.
/// An alert never overtakes an older one of the same check that waits for a retry: the other way
/// round, a problem would seem to follow its own recovery.
pub(super) fn plan(
    channel: &str,
    items: &[Queued],
    now: i64,
    group: bool,
    held: impl Fn(&AlertEvent) -> bool,
) -> Plan {
    let mut plan = Plan::default();
    let mut ready = vec![];
    let mut blocked: HashMap<&str, i64> = HashMap::new();
    // Quiet hours start and end on a full minute.
    let next_minute = (now.div_euclid(60) + 1) * 60;
    for (i, Queued { item, .. }) in items.iter().enumerate() {
        let check = item.event.check.as_str();
        let due = is_due(item, now);
        let quiet = if channel == "pagerduty" {
            incident_held(&items[i..], &held)
        } else {
            held(&item.event)
        };
        let wait = if quiet {
            if channel == "pagerduty" {
                blocked.entry(check).or_insert(next_minute);
            }
            Some(next_minute)
        } else if item.attempts > 0 && !due {
            Some(*blocked.entry(check).or_insert(item.next_try_at))
        } else {
            blocked.get(check).copied()
        };
        match wait {
            Some(until) if due => plan.postpone.push((item.id, until)),
            Some(_) => {}
            None => ready.push(i),
        }
    }
    if !ready.iter().any(|&i| is_due(&items[i].item, now)) {
        return plan;
    }
    let alone = |i: usize| {
        let queued = &items[i];
        // Buttons belong to one message.
        !group || queued.item.event.status == "summary" || queued.approval.is_some()
    };
    let mut bytes = 0;
    for i in ready {
        bytes += entry(&items[i].item.event).len();
        if !plan.send.is_empty() && (alone(i) || bytes > GROUP_BYTES) {
            break;
        }
        plan.send.push(i);
        if alone(i) {
            break;
        }
    }
    plan
}

/// PagerDuty keeps one open incident per check. Closing it disturbs nobody, so that is not held.
/// A held problem goes out together with a later one that may, or it would reopen the incident in
/// the morning. `items` starts at the item in question.
fn incident_held(items: &[Queued], held: impl Fn(&AlertEvent) -> bool) -> bool {
    let first = &items[0].item.event;
    !schedule::is_recovery(first)
        && items
            .iter()
            .map(|queued| &queued.item.event)
            .filter(|event| event.check == first.check && !schedule::is_recovery(event))
            .all(held)
}

/// Several alerts as one event, for the message formats of the channels.
pub(super) fn group(events: &[&AlertEvent]) -> AlertEvent {
    let last = events[events.len() - 1];
    let entries: Vec<_> = events.iter().map(|event| entry(event)).collect();
    AlertEvent {
        check: format!("{} alerts", events.len()),
        status: "group".into(),
        detail: entries.join("\n"),
        message: String::new(),
        severity: events
            .iter()
            .map(|event| event.severity)
            .max_by_key(|severity| schedule::rank(*severity))
            .unwrap_or(Severity::Info),
        ..last.clone()
    }
}

fn entry(event: &AlertEvent) -> String {
    // An approval names the exact command to run and how to allow it.
    let max = if event.status == "approval_needed" {
        900
    } else {
        250
    };
    let body = body(event).split_whitespace().collect::<Vec<_>>().join(" ");
    let time = epoch(event).map_or_else(|| event.time.clone(), schedule::clock);
    format!(
        "- {} {}\n  {}",
        time,
        truncate(&title(event), 150),
        truncate(&body, max)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued(id: i64, check: &str, status: &str, severity: Severity) -> Queued {
        Queued {
            item: OutboxItem {
                id,
                channel: "slack".into(),
                event: AlertEvent {
                    check: check.into(),
                    status: status.into(),
                    detail: "d".into(),
                    time: "2026-01-01T00:00:00Z".into(),
                    message: String::new(),
                    severity,
                    host: "web1".into(),
                },
                attempts: 0,
                next_try_at: 1000,
            },
            approval: None,
        }
    }

    fn wait(mut queued: Queued, attempts: u32, next_try_at: i64) -> Queued {
        queued.item.attempts = attempts;
        queued.item.next_try_at = next_try_at;
        queued
    }

    const W: Severity = Severity::Warning;
    const C: Severity = Severity::Critical;
    const I: Severity = Severity::Info;
    fn below_critical(event: &AlertEvent) -> bool {
        event.severity != C
    }

    #[test]
    fn sends_one_by_one_without_grouping() {
        let items = [
            queued(1, "a", "unhealthy", C),
            queued(2, "b", "unhealthy", C),
        ];
        assert_eq!(plan("slack", &items, 1000, false, |_| false).send, [0]);
    }

    #[test]
    fn groups_what_arrived_within_the_window() {
        let items = [
            queued(1, "a", "unhealthy", C),
            wait(queued(2, "b", "unhealthy", C), 0, 1050),
        ];
        assert_eq!(
            plan("slack", &items, 999, true, |_| false),
            Plan::default(),
            "the window is still open"
        );
        assert_eq!(plan("slack", &items, 1000, true, |_| false).send, [0, 1]);
    }

    #[test]
    fn alerts_do_not_overtake_a_failed_one_of_the_same_check() {
        let items = [
            wait(queued(1, "a", "unhealthy", C), 2, 1040),
            queued(2, "a", "recovered", I),
            queued(3, "b", "unhealthy", C),
        ];
        let plan = plan("slack", &items, 1000, false, |_| false);
        assert_eq!(plan.send, [2]);
        assert_eq!(plan.postpone, [(2, 1040)]);
    }

    #[test]
    fn quiet_hours_hold_until_the_next_minute() {
        let items = [
            queued(1, "a", "unhealthy", W),
            wait(queued(2, "b", "unhealthy", C), 0, 1010),
        ];
        // The look at a held alert doesn't cut the other's window short.
        let first = plan("slack", &items, 1000, true, below_critical);
        assert_eq!((first.send, first.postpone), (vec![], vec![(1, 1020)]));
        assert_eq!(plan("slack", &items, 1010, true, below_critical).send, [1]);
        assert_eq!(plan("slack", &items, 1020, true, |_| false).send, [0, 1]);
    }

    #[test]
    fn pagerduty_incidents_close_during_quiet_hours() {
        let held = |items: &[Queued]| plan("pagerduty", items, 1000, false, below_critical);
        assert_eq!(held(&[queued(1, "a", "recovered", I)]).send, [0]);
        // The problem was never sent, so its recovery waits behind it.
        let plan = held(&[
            queued(1, "a", "unhealthy", W),
            queued(2, "a", "recovered", I),
        ]);
        assert!(plan.send.is_empty());
        assert_eq!(plan.postpone, [(1, 1020), (2, 1020)]);
        // A critical alert takes the older warning along.
        let plan = held(&[queued(1, "a", "unhealthy", W), queued(2, "a", "gave_up", C)]);
        assert_eq!(plan.send, [0]);
    }

    #[test]
    fn approvals_with_buttons_and_summaries_go_alone() {
        let mut items = [
            queued(1, "a", "unhealthy", C),
            queued(2, "b", "approval_needed", C),
            queued(3, "c", "unhealthy", C),
        ];
        items[1].approval = Some(7);
        let send = |items: &[Queued]| plan("telegram", items, 1000, true, |_| false).send;
        assert_eq!(send(&items), [0]);
        assert_eq!(send(&items[1..]), [0]);
        assert_eq!(send(&items[2..]), [0]);
    }

    #[test]
    fn groups_fit_in_one_message() {
        let items: Vec<_> = (0..40)
            .map(|i| {
                let mut queued = queued(i, "c", "unhealthy", C);
                queued.item.event.detail = "é".repeat(5000);
                queued
            })
            .collect();
        let send = plan("ntfy", &items, 1000, true, |_| false).send;
        assert!((2..10).contains(&send.len()), "{}", send.len());
        let events: Vec<_> = send.iter().map(|&i| &items[i].item.event).collect();
        assert!(group(&events).detail.len() < GROUP_BYTES + 100);
    }

    #[test]
    fn a_group_is_one_readable_list() {
        let (a, b) = (queued(1, "a", "gave_up", C), queued(2, "b", "recovered", I));
        let event = group(&[&a.item.event, &b.item.event]);
        assert_eq!(title(&event), "[CRITICAL] 2 alerts on web1");
        let lines: Vec<_> = event.detail.lines().collect();
        assert!(lines[0].ends_with("[CRITICAL] a: gave up on web1"));
        assert_eq!(lines[1], "  d");
        assert!(lines[2].ends_with("[INFO] b: recovered on web1"));
    }

    #[test]
    fn a_clock_set_back_does_not_strand_items() {
        let items = [wait(queued(1, "a", "unhealthy", C), 3, 1_000_000)];
        assert_eq!(plan("slack", &items, 1000, false, |_| false).send, [0]);
    }

    #[test]
    fn the_approval_id_survives_the_database() {
        let store = Store::in_memory().unwrap();
        let event = queued(0, "a", "approval_needed", C).item.event;
        add(&store, "telegram", &event, Some(42), 5).unwrap();
        add(&store, "telegram", &event, None, 9).unwrap();
        let items = pending(&store, "telegram").unwrap();
        assert_eq!(items[0].approval, Some(42));
        assert_eq!(items[1].approval, None);
        assert_eq!(items[0].item.event, event);
        assert!(due_channels(&store, 4).unwrap().is_empty());
        assert_eq!(due_channels(&store, 5).unwrap().len(), 1);
        remove(&store, &[items[0].item.id, items[1].item.id]).unwrap();
        assert!(pending(&store, "telegram").unwrap().is_empty());
    }
}
