//! Docker or Podman containers.
use super::watch::{Watch, Watches};
use crate::{
    discover::{clean, container_engine},
    exec,
};
use serde::Serialize;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(8);
const MAX_CONTAINERS: usize = 300;
/// `.State` would be easier, but older versions of Docker don't have it.
const FORMAT: &str = "{{.Names}}\t{{.Image}}\t{{.Status}}";

#[derive(Debug, PartialEq, Serialize)]
pub struct Container {
    name: String,
    image: String,
    state: &'static str,
    status: String,
    #[serde(flatten)]
    watch: Watch,
}

/// The second part is a note for the user.
pub async fn collect(watches: &Watches<'_>) -> (Vec<Container>, Option<String>) {
    let (engine, out) = container_engine(&["ps", "-a", "--format", FORMAT], TIMEOUT).await;
    if out.error == exec::not_installed(engine) {
        let note = "Neither Docker nor Podman is installed on this server.";
        return (vec![], Some(note.into()));
    }
    if !out.ok() {
        let engine = if engine == "docker" {
            "Docker"
        } else {
            "Podman"
        };
        let note = format!("{engine} is installed but did not answer. It may not be running.");
        return (vec![], Some(note));
    }
    (read(&out.text, watches), None)
}

fn read(ps: &str, watches: &Watches) -> Vec<Container> {
    let mut containers: Vec<_> = ps
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let (names, image, status) = (fields.next()?, fields.next()?, fields.next()?);
            // Old links between containers add names such as "web/db".
            let name = names.split(',').find(|name| !name.contains('/'))?;
            let state = state(status);
            // One that was made but never started, or ended well, is not meant to run.
            let done = state == "created" || status.starts_with("Exited (0)");
            Some(Container {
                name: clean(name),
                image: clean(image),
                state,
                status: clean(status),
                watch: watches.container(name, !done && !name.contains("autoops")),
            })
        })
        .take(MAX_CONTAINERS)
        .collect();
    containers.sort_by(|a, b| a.name.cmp(&b.name));
    containers
}

/// In one word, as Docker names them, from a text such as "Up 3 hours (healthy)".
fn state(status: &str) -> &'static str {
    let first = status.split_whitespace().next().unwrap_or_default();
    match first.to_lowercase().as_str() {
        "up" if status.contains("(Paused)") => "paused",
        "up" => "running",
        "exited" => "exited",
        "created" | "initialized" | "configured" => "created",
        "restarting" => "restarting",
        "paused" => "paused",
        "removal" | "removing" => "removing",
        "stopping" => "stopping",
        "stopped" => "exited",
        "dead" => "dead",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::path::Path;

    #[test]
    fn reads_containers() {
        let checks =
            Config::parse(r#"{"container_checks":[{"name":"site","container":"web"}]}"#).unwrap();
        let checks = checks.checks();
        let watches = Watches {
            checks: &checks,
            config: Path::new(""),
        };
        let found = read(
            "WARNING: something odd\n\
             web\tnginx:1.27\tUp 3 hours (healthy)\n\
             app/db,db\tpostgres:17\tExited (1) 2 minutes ago\n\
             job\tbusybox\tExited (0) 2 days ago\n\
             slow\tbusybox\tUp 2 hours (Paused)\n\
             new\tbusybox\tCreated\n",
            &watches,
        );
        let seen: Vec<_> = found
            .iter()
            .map(|c| (&*c.name, c.state, c.watch.add.is_some()))
            .collect();
        assert_eq!(
            seen,
            [
                ("db", "exited", true),
                ("job", "exited", false),
                ("new", "created", false),
                ("slow", "paused", true),
                ("web", "running", false),
            ]
        );
        assert_eq!(found[4].watch.watched, ["site"]);
        assert_eq!(found[4].status, "Up 3 hours (healthy)");
    }
}
