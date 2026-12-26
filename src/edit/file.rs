//! Reads and writes the config file: one writer at a time, always valid, always whole.
use crate::config::Config;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
};

pub type Map = serde_json::Map<String, Value>;

#[derive(Debug, PartialEq)]
pub struct Saved {
    pub created: bool,
    pub changed: bool,
}

/// Applies `edit` to the JSON in the file. When the result isn't a valid config, nothing is written.
pub fn change<T>(
    path: &Path,
    create: bool,
    edit: impl FnOnce(&mut Map) -> Result<T>,
) -> Result<(T, Saved)> {
    let shown = path;
    // Writing replaces the file, so a link must be followed first or it would be lost.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let dir = parent(path);
    if create {
        fs::create_dir_all(dir).map_err(|e| denied(e, dir))?;
    }
    let _lock = lock(dir)?;
    let old = read(path)?;
    let mut root = match &old {
        Some(raw) => root(raw, shown)?,
        None if create => Map::new(),
        None => bail!("there is no config file at {} yet", shown.display()),
    };
    let result = edit(&mut root)?;

    if let Some(raw) = &old
        && serde_json::from_str::<Value>(raw).is_ok_and(|before| before.as_object() == Some(&root))
    {
        let saved = Saved {
            created: false,
            changed: false,
        };
        return Ok((result, saved));
    }
    let text = serde_json::to_string_pretty(&root)? + "\n";
    let before = old.as_deref().map(Config::parse);
    if let Err(e) = Config::parse(&text) {
        if let Some(Err(problem)) = before {
            bail!(
                "{} already has a problem that needs fixing first: {problem:#}. Nothing was changed",
                shown.display()
            );
        }
        bail!("{e:#}. Nothing was changed");
    }
    // A file that did not work must not replace a backup that does.
    if let (Some(raw), Some(Ok(_))) = (&old, before) {
        replace(&backup_path(path), raw.as_bytes(), 0o600, Some(path))?;
    }
    let mode = if old.is_some() { mode(path)? } else { 0o600 };
    replace(path, text.as_bytes(), mode, old.is_some().then_some(path))?;
    let saved = Saved {
        created: old.is_none(),
        changed: true,
    };
    Ok((result, saved))
}

/// Like `Config::load`, but says in plain words what is wrong with a file that isn't JSON.
pub fn load(path: &Path) -> Result<Config> {
    let raw = read(path)?.with_context(|| {
        format!(
            "there is no config file at {} yet. To create one, run: sudo autoops-sentinel install",
            path.display()
        )
    })?;
    root(&raw, path)?;
    Config::parse(&raw).with_context(|| format!("{} has a problem", path.display()))
}

pub fn read(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => Ok(Some(text)),
            Err(_) => bail!(
                "{} is not a plain text (UTF-8) file.{}",
                path.display(),
                restore_hint(path)
            ),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(denied(e, path)),
    }
}

fn root(raw: &str, path: &Path) -> Result<Map> {
    serde_json::from_str(raw).map_err(|e| {
        anyhow!(
            "{} can't be read. {}{}",
            path.display(),
            explain(raw, &e, path),
            restore_hint(path)
        )
    })
}

/// Never quotes the file at length: it holds passwords.
fn explain(raw: &str, error: &serde_json::Error, path: &Path) -> String {
    if raw.trim().is_empty() {
        return "The file is empty.".into();
    }
    if let Some(at) = raw.find('{')
        && !raw[..at].trim().is_empty()
        && serde_json::from_str::<Map>(&raw[at..]).is_ok()
    {
        let stray = raw[..at].trim();
        let line = raw[..at].matches('\n').count() + 1;
        let what = if stray.chars().all(|c| c.is_control() || !c.is_ascii()) {
            "an invisible or special character".into()
        } else if stray.chars().count() <= 3 {
            format!("a stray {stray:?}")
        } else {
            "some stray text".into()
        };
        let mut text = format!(
            "The only problem is {what} before the first {{ (line {line}). Delete it and the file works again."
        );
        if line == 1 {
            text += &format!(
                "\nThis command does that for you: sudo sed -i '1s/^[^{{]*//' {}",
                quote(&path.display().to_string())
            );
        }
        return text;
    }
    let message = error.to_string();
    let message = message.split(" at line ").next().unwrap_or_default();
    let hint = if error.is_eof() {
        "the file ends too early, so a closing }, ] or quote is missing"
    } else if message.starts_with("expected `,`") {
        "a comma is missing just before this place, often at the end of the line above"
    } else if message.starts_with("trailing comma") {
        "there is a comma too many just before this place"
    } else if message.starts_with("trailing characters") {
        "there is extra text after the end of the config"
    } else if message.starts_with("key must be a string") {
        "a name in double quotes belongs here"
    } else if message.starts_with("expected `:`") {
        "a colon is missing between a name and its value"
    } else if message.starts_with("control character") {
        "a closing double quote is missing on this line"
    } else if message.starts_with("invalid type") {
        "the config must start with { and end with }"
    } else {
        "there is something here that doesn't belong"
    };
    format!(
        "The mistake is at line {}, column {}: {hint}.",
        error.line(),
        error.column()
    )
}

fn restore_hint(path: &Path) -> String {
    let backup = backup_path(path);
    let works = fs::read_to_string(&backup).is_ok_and(|raw| Config::parse(&raw).is_ok());
    if works {
        format!(
            "\nOr go back to the version before the last change: sudo cp {} {}",
            quote(&backup.display().to_string()),
            quote(&path.display().to_string())
        )
    } else {
        String::new()
    }
}

pub fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".bak");
    name.into()
}

/// Quotes a word for a command line the user can copy.
pub fn quote(word: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "_-./:@%+=,".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

fn denied(error: std::io::Error, path: &Path) -> anyhow::Error {
    if error.kind() == ErrorKind::PermissionDenied {
        anyhow!(
            "no permission to use {}. Run the command again with sudo in front",
            path.display()
        )
    } else {
        anyhow!("{}: {error}", path.display())
    }
}

/// Held until dropped. Locks the folder itself, so no lock file is left behind.
#[cfg(unix)]
pub fn lock(dir: &Path) -> Result<nix::fcntl::Flock<fs::File>> {
    use nix::{
        errno::Errno,
        fcntl::{Flock, FlockArg},
    };
    let mut file = fs::File::open(dir).map_err(|e| denied(e, dir))?;
    for _ in 0..50 {
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => return Ok(lock),
            Err((back, Errno::EWOULDBLOCK | Errno::EINTR)) => file = back,
            Err((_, e)) => bail!("lock {}: {e}", dir.display()),
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    bail!("another autoops-sentinel command is making changes right now. Try again in a moment")
}

#[cfg(not(unix))]
pub struct NoLock;

#[cfg(not(unix))]
pub fn lock(_: &Path) -> Result<NoLock> {
    Ok(NoLock)
}

#[cfg(unix)]
fn mode(path: &Path) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(fs::metadata(path)?.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn mode(_: &Path) -> Result<u32> {
    Ok(0o600)
}

/// Others on the server can read the file.
pub fn is_shared(path: &Path) -> bool {
    cfg!(unix) && mode(path).is_ok_and(|mode| mode & 0o077 != 0)
}

/// A new private file next to `path`, removed again unless it is moved into place.
pub struct Temp {
    pub path: PathBuf,
}

impl Temp {
    pub fn new(target: &Path) -> Result<(Self, fs::File)> {
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let path = parent(target).join(format!(".{name}.{:016x}.tmp", rand::random::<u64>()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&path).map_err(|e| denied(e, parent(target)))?;
        Ok((Self { path }, file))
    }

    pub fn move_to(self, target: &Path) -> Result<()> {
        fs::rename(&self.path, target).map_err(|e| denied(e, target))?;
        // Without this, a power cut could bring the old file back.
        #[cfg(unix)]
        fs::File::open(parent(target))?.sync_all()?;
        Ok(())
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Writes the whole file or nothing. `owner` names a file whose owner the new one gets.
pub fn replace(path: &Path, content: &[u8], mode: u32, owner: Option<&Path>) -> Result<()> {
    let (temp, mut file) = Temp::new(path)?;
    file.write_all(content)
        .with_context(|| format!("write {}", temp.path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
        if let Some(owner) = owner {
            let (want, have) = (fs::metadata(owner)?, file.metadata()?);
            if (want.uid(), want.gid()) != (have.uid(), have.gid()) {
                fchown(&file, Some(want.uid()), Some(want.gid()))
                    .with_context(|| format!("keep the owner of {}", path.display()))?;
            }
        }
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (mode, owner);
    file.sync_all()?;
    drop(file);
    temp.move_to(path)
}

/// The config accepts keys in any letter case. When one is written twice, the last one counts.
fn real_key(map: &Map, name: &str) -> Option<String> {
    let same = |(key, _): &(&String, &Value)| key.to_lowercase() == name;
    let set = map.iter().filter(same).rfind(|(_, v)| !v.is_null());
    set.or_else(|| map.iter().find(same))
        .map(|(key, _)| key.clone())
}

pub fn get<'a>(map: &'a Map, name: &str) -> Option<&'a Value> {
    map.get(&real_key(map, name)?).filter(|v| !v.is_null())
}

pub fn get_mut<'a>(map: &'a mut Map, name: &str) -> Option<&'a mut Value> {
    let key = real_key(map, name)?;
    map.get_mut(&key).filter(|v| !v.is_null())
}

pub fn put(map: &mut Map, name: &str, value: Value) {
    let key = real_key(map, name).unwrap_or_else(|| name.to_owned());
    map.retain(|k, _| *k == key || k.to_lowercase() != name);
    map.insert(key, value);
}

/// Removes the key in every spelling. True if it was set.
pub fn take(map: &mut Map, name: &str) -> bool {
    let was = get(map, name).is_some();
    map.retain(|key, _| key.to_lowercase() != name);
    was
}

/// The object under `name`, created when missing.
pub fn section<'a>(map: &'a mut Map, name: &str) -> Result<&'a mut Map> {
    if get(map, name).is_none() {
        put(map, name, Value::Object(Map::new()));
    }
    get_mut(map, name)
        .and_then(Value::as_object_mut)
        .with_context(|| format!("{name} in the config file must be written as {{ ... }}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn problem(raw: &str) -> String {
        root(raw, Path::new("/etc/c.json")).unwrap_err().to_string()
    }

    #[test]
    fn explains_broken_files() {
        for (raw, expected) in [
            (
                "x{\"interval\": \"30s\"}",
                "a stray \"x\" before the first {",
            ),
            ("\u{feff}{}", "an invisible or special character"),
            (
                "sudo nano\n{}",
                "some stray text before the first { (line 2)",
            ),
            ("  \n", "The file is empty"),
            (
                "{\n \"a\": 1\n \"b\": 2}",
                "line 3, column 2: a comma is missing",
            ),
            ("{\"a\": 1,}", "a comma too many"),
            ("{\"a\": {", "ends too early"),
            ("{} x", "extra text after the end"),
            ("[]", "must start with {"),
        ] {
            let text = problem(raw);
            assert!(text.contains(expected), "{raw:?}: {text}");
        }
        assert!(problem("x{}").contains("sed -i '1s/^[^{]*//' /etc/c.json"));
        // Two mistakes: the stray character is not the only problem.
        assert!(!problem("x{\"a\" 1}").contains("only problem"));
        assert!(!problem("{\"bot_token\": \"SECRET\" \"x\": 1}").contains("SECRET"));
    }

    #[test]
    fn keys_match_in_any_case() {
        let Value::Object(mut map) =
            json!({"Disk_Checks": null, "a": 1, "DISK_CHECKS": [1], "b": 2})
        else {
            unreachable!()
        };
        assert_eq!(get(&map, "disk_checks"), Some(&json!([1])));
        put(&mut map, "disk_checks", json!([2]));
        assert_eq!(
            Value::Object(map.clone()).to_string(),
            r#"{"a":1,"DISK_CHECKS":[2],"b":2}"#
        );
        assert!(take(&mut map, "a") && !take(&mut map, "a"));
        section(&mut map, "web").unwrap();
        assert_eq!(get(&map, "web"), Some(&json!({})));
        assert!(section(&mut map, "b").is_err());
    }

    #[test]
    fn saves_with_a_backup_and_never_an_invalid_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let set = |key: &'static str, value: Value| {
            change(&path, true, move |root| {
                put(root, key, value);
                Ok(())
            })
        };
        assert!(change(&path, false, |_| Ok(())).is_err());
        assert!(set("interval", json!("20s")).unwrap().1.created);
        assert!(!backup_path(&path).exists());
        let saved = set("log_file", json!("")).unwrap().1;
        assert!(saved.changed && !saved.created);
        assert!(!set("log_file", json!("")).unwrap().1.changed);

        let good = fs::read_to_string(&path).unwrap();
        assert_eq!(
            good,
            "{\n  \"interval\": \"20s\",\n  \"log_file\": \"\"\n}\n"
        );
        assert!(set("interval", json!("1ms")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), good);
        assert!(
            !fs::read_to_string(backup_path(&path))
                .unwrap()
                .contains("log_file")
        );

        // A broken file is left alone, and the working backup is offered.
        fs::write(&path, "x{").unwrap();
        let error = set("interval", json!("5s")).unwrap_err().to_string();
        assert!(error.contains("sudo cp "), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "x{");

        // An invalid but readable file can be repaired, without losing the backup.
        fs::write(&path, r#"{"interval":"1ms"}"#).unwrap();
        let error = set("log_file", json!("x")).unwrap_err().to_string();
        assert!(error.contains("already has a problem"), "{error}");
        set("interval", json!("5s")).unwrap();
        assert!(
            fs::read_to_string(backup_path(&path))
                .unwrap()
                .contains("20s")
        );
        // No temporary files are left.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn keeps_mode_and_links() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real.json"), dir.path().join("link.json"));
        std::os::unix::fs::symlink(&real, &link).unwrap();
        fs::write(&real, "{}").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        change(&link, false, |root| {
            put(root, "interval", json!("5s"));
            Ok(())
        })
        .unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(mode(&real).unwrap(), 0o640);
        assert_eq!(mode(&backup_path(&real)).unwrap(), 0o600);
    }

    #[test]
    fn quotes_for_the_shell() {
        assert_eq!(quote("nginx-1"), "nginx-1");
        assert_eq!(quote("it's $x"), r"'it'\''s $x'");
    }
}
