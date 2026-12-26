//! Dashboard accounts: storage, the API routes and the `user` command.
use super::{
    Error, audit,
    auth::{Auth, Caller},
    valid_name,
};
use crate::{
    cli,
    config::Config,
    model::{Role, User, now},
    store::Store,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use argon2::{
    Argon2, PasswordHash, PasswordHasher, PasswordVerifier,
    password_hash::{SaltString, rand_core::OsRng},
};
use axum::{
    Extension, Json, Router,
    extract::{
        Path as UrlPath, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::StatusCode,
    routing::{delete, get, post},
};
use rusqlite::params;
use serde::Deserialize;
use std::{
    io::{IsTerminal, Read},
    path::Path,
    sync::{Arc, OnceLock},
};

const MIN_PASSWORD: usize = 10;
const MAX_PASSWORD: usize = 256;

fn check_name(name: &str) -> Result<()> {
    ensure!(
        valid_name(name, 32) && !name.contains(|c: char| c.is_ascii_uppercase()),
        "a name is 1 to 32 lowercase letters, digits, dots, dashes or underscores, and starts with a letter or digit"
    );
    Ok(())
}

fn check_password(password: &str) -> Result<()> {
    ensure!(
        (MIN_PASSWORD..=MAX_PASSWORD).contains(&password.chars().count()),
        "the password must be {MIN_PASSWORD} to {MAX_PASSWORD} characters"
    );
    ensure!(
        !password.contains(char::is_control),
        "the password must not contain control characters"
    );
    Ok(())
}

/// Slow and memory-hungry on purpose. Keep it off the async threads.
fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow!("hash password: {e}"))?;
    Ok(hash.to_string())
}

/// Without a stored hash it does the same work and fails, so timing does not tell which accounts exist.
pub(super) fn verify_password(stored: Option<&str>, password: &str) -> bool {
    static NOBODY: OnceLock<String> = OnceLock::new();
    let nobody = NOBODY.get_or_init(|| hash_password("nobody").unwrap_or_default());
    let correct = PasswordHash::new(stored.unwrap_or(nobody)).is_ok_and(|hash| {
        Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok()
    });
    correct && stored.is_some()
}

fn text(role: Role) -> &'static str {
    match role {
        Role::Viewer => "viewer",
        Role::Admin => "admin",
    }
}

/// Unknown text gets the role that can do less.
pub(super) fn role(raw: &str) -> Role {
    match raw {
        "admin" => Role::Admin,
        _ => Role::Viewer,
    }
}

fn list(store: &Store) -> Result<Vec<User>> {
    store.rows(
        "SELECT name, role, created_at FROM users ORDER BY name",
        [],
        |r| {
            Ok(User {
                name: r.get(0)?,
                role: role(&r.get::<_, String>(1)?),
                created_at: r.get(2)?,
            })
        },
    )
}

pub(super) fn stored_password(store: &Store, name: &str) -> Result<Option<String>> {
    let found = store.rows("SELECT password FROM users WHERE name = ?1", [name], |r| {
        r.get(0)
    })?;
    Ok(found.into_iter().next())
}

/// `None` when the name is taken.
fn add(store: &Store, name: &str, role: Role, hash: &str) -> Result<Option<User>> {
    // Left over only if an earlier removal was cut short.
    store.execute(
        "DELETE FROM sessions WHERE user = ?1 AND NOT EXISTS (SELECT 1 FROM users WHERE name = ?1)",
        [name],
    )?;
    let created_at = now();
    let added = store.execute(
        "INSERT OR IGNORE INTO users (name, role, password, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![name, text(role), hash, created_at],
    )?;
    Ok((added == 1).then(|| User {
        name: name.into(),
        role,
        created_at,
    }))
}

/// The account goes first: a session cannot start without it.
fn remove(store: &Store, name: &str) -> Result<bool> {
    let removed = store.execute("DELETE FROM users WHERE name = ?1", [name])? == 1;
    store.execute("DELETE FROM sessions WHERE user = ?1", [name])?;
    Ok(removed)
}

/// Ends the account's sessions, except the one with the id `keep`.
fn set_password(store: &Store, name: &str, hash: &str, keep: &str) -> Result<bool> {
    let changed = store.execute(
        "UPDATE users SET password = ?2 WHERE name = ?1",
        [name, hash],
    )? == 1;
    store.execute(
        "DELETE FROM sessions WHERE user = ?1 AND id <> ?2",
        [name, keep],
    )?;
    Ok(changed)
}

pub(super) fn routes(auth: Arc<Auth>) -> Router {
    Router::new()
        .route("/api/me", get(me))
        .route("/api/users", get(list_users).post(add_user))
        .route("/api/users/{name}", delete(remove_user))
        .route("/api/users/{name}/password", post(change_password))
        .with_state(auth)
}

type Answer<T> = std::result::Result<T, Error>;
type Name = std::result::Result<UrlPath<String>, PathRejection>;
type Body<T> = std::result::Result<Json<T>, JsonRejection>;

fn bad(e: anyhow::Error) -> Error {
    Error::bad(e.to_string())
}

fn no_such_user() -> Error {
    Error::new(StatusCode::NOT_FOUND, "no such user")
}

fn taken() -> Error {
    Error::new(StatusCode::CONFLICT, "that name is already taken")
}

async fn me(Extension(caller): Extension<Caller>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "name": caller.name, "role": caller.role }))
}

async fn list_users(
    State(auth): State<Arc<Auth>>,
    Extension(caller): Extension<Caller>,
) -> Answer<Json<Vec<User>>> {
    caller.require_admin()?;
    Ok(Json(list(&auth.store)?))
}

#[derive(Deserialize)]
struct NewUser {
    name: String,
    password: String,
    role: Role,
}

async fn add_user(
    State(auth): State<Arc<Auth>>,
    Extension(caller): Extension<Caller>,
    body: Body<NewUser>,
) -> Answer<(StatusCode, Json<User>)> {
    caller.require_admin()?;
    let Json(new) = body?;
    check_name(&new.name).map_err(bad)?;
    check_password(&new.password).map_err(bad)?;
    if stored_password(&auth.store, &new.name)?.is_some() {
        return Err(taken());
    }
    let hash = auth.hashing(move || hash_password(&new.password)).await??;
    let user = add(&auth.store, &new.name, new.role, &hash)?.ok_or_else(taken)?;
    let action = format!("add user {} ({})", user.name, text(user.role));
    audit(&auth.store, &caller.actor(), "", &action, String::new())?;
    Ok((StatusCode::CREATED, Json(user)))
}

async fn remove_user(
    State(auth): State<Arc<Auth>>,
    Extension(caller): Extension<Caller>,
    name: Name,
) -> Answer<StatusCode> {
    caller.require_admin()?;
    let UrlPath(name) = name?;
    if !remove(&auth.store, &name)? {
        return Err(no_such_user());
    }
    let action = format!("remove user {name}");
    audit(&auth.store, &caller.actor(), "", &action, String::new())?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct NewPassword {
    password: String,
}

async fn change_password(
    State(auth): State<Arc<Auth>>,
    Extension(caller): Extension<Caller>,
    name: Name,
    body: Body<NewPassword>,
) -> Answer<StatusCode> {
    let UrlPath(name) = name?;
    if caller.name != name {
        caller.require_admin()?;
    }
    let Json(NewPassword { password }) = body?;
    check_password(&password).map_err(bad)?;
    if stored_password(&auth.store, &name)?.is_none() {
        return Err(no_such_user());
    }
    let hash = auth.hashing(move || hash_password(&password)).await??;
    if !set_password(&auth.store, &name, &hash, &caller.session)? {
        return Err(no_such_user());
    }
    let action = format!("change password of {name}");
    audit(&auth.store, &caller.actor(), "", &action, String::new())?;
    Ok(StatusCode::NO_CONTENT)
}

const HELP: &str = "\
Dashboard accounts. The login token (autoops-sentinel token) always works too.

  user add <name>           add an account that may do everything
  user add <name> viewer    add an account that may only look
  user password <name>      change a password; ends the account's sessions
  user remove <name>        remove an account; ends its sessions
  user list                 show every account

You are asked for the password. To set it from a script, send it on standard input.
";

/// `user add|remove|password|list`.
pub fn run(config: &Path, words: &[&str]) -> Result<()> {
    let open = || {
        let cfg =
            Config::load(config).with_context(|| format!("load config {}", config.display()))?;
        Store::open(&cfg.state_dir)
    };
    match words {
        [] | ["help"] => print!("{HELP}"),
        ["list"] => {
            let rows = list(&open()?)?
                .into_iter()
                .map(|user| {
                    [
                        user.name,
                        text(user.role).into(),
                        cli::when(user.created_at),
                    ]
                })
                .collect();
            print!("{}", cli::table(["NAME", "ROLE", "ADDED"], rows));
        }
        ["add", name] => add_from_cli(&open()?, name, Role::Admin)?,
        ["add", name, "admin"] => add_from_cli(&open()?, name, Role::Admin)?,
        ["add", name, "viewer"] => add_from_cli(&open()?, name, Role::Viewer)?,
        ["remove", name] => {
            let store = open()?;
            ensure!(remove(&store, name)?, "there is no user {name:?}");
            audit(
                &store,
                "cli",
                "",
                &format!("remove user {name}"),
                String::new(),
            )?;
            println!("removed {name}");
        }
        ["password", name] => {
            let store = open()?;
            ensure!(
                stored_password(&store, name)?.is_some(),
                "there is no user {name:?}"
            );
            let hash = hash_password(&ask_password()?)?;
            ensure!(
                set_password(&store, name, &hash, "")?,
                "there is no user {name:?}"
            );
            let action = format!("change password of {name}");
            audit(&store, "cli", "", &action, String::new())?;
            println!("changed the password of {name}");
        }
        _ => bail!("unknown user command or wrong arguments\n\n{HELP}"),
    }
    Ok(())
}

fn add_from_cli(store: &Store, name: &str, role: Role) -> Result<()> {
    check_name(name)?;
    let taken = || format!("there already is a user {name:?}");
    ensure!(stored_password(store, name)?.is_none(), taken());
    let hash = hash_password(&ask_password()?)?;
    add(store, name, role, &hash)?.with_context(taken)?;
    let action = format!("add user {name} ({})", text(role));
    audit(store, "cli", "", &action, String::new())?;
    println!("added {name} ({})", text(role));
    Ok(())
}

/// Asks twice on a terminal; otherwise reads one line.
fn ask_password() -> Result<String> {
    let mut stdin = std::io::stdin().lock();
    if !stdin.is_terminal() {
        let password = read_line(&mut stdin)?;
        check_password(&password)?;
        return Ok(password);
    }
    let mut ask = |prompt: &str| {
        eprint!("{prompt}: ");
        let hidden = Hidden::start()?;
        let line = read_line(&mut stdin);
        drop(hidden);
        eprintln!();
        line
    };
    let password = ask("Password")?;
    check_password(&password)?;
    ensure!(
        ask("The same password again")? == password,
        "the passwords differ"
    );
    Ok(password)
}

/// Reads up to Enter. The terminal's own line editing is off, so the usual keys are handled here.
fn read_line(input: &mut impl Read) -> Result<String> {
    let mut line = vec![];
    let mut byte = [0];
    while input.read(&mut byte).context("read password")? == 1 {
        match byte[0] {
            b'\n' => break,
            b'\r' => {}
            3 | 4 => bail!("cancelled"),
            8 | 127 => {
                // Whole characters: a UTF-8 one ends its removal at its first byte.
                while line.pop().is_some_and(|b: u8| b & 0xC0 == 0x80) {}
            }
            21 => line.clear(),
            byte => line.push(byte),
        }
        ensure!(line.len() <= 4 * MAX_PASSWORD, "the password is too long");
    }
    String::from_utf8(line).context("the password must be UTF-8 text")
}

/// Turns the terminal's echo off until dropped. Ctrl-C is read as a key meanwhile, because a
/// program killed in this state would leave the shell without echo.
#[cfg(unix)]
struct Hidden(nix::sys::termios::Termios);

#[cfg(unix)]
impl Hidden {
    fn start() -> Result<Self> {
        use nix::sys::termios::{
            LocalFlags, SetArg, SpecialCharacterIndices, tcgetattr, tcsetattr,
        };
        let stdin = std::io::stdin();
        let before = tcgetattr(&stdin).context("read terminal settings")?;
        let mut hidden = before.clone();
        hidden
            .local_flags
            .remove(LocalFlags::ECHO | LocalFlags::ICANON | LocalFlags::ISIG);
        hidden.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
        hidden.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
        tcsetattr(&stdin, SetArg::TCSAFLUSH, &hidden).context("hide typing")?;
        Ok(Self(before))
    }
}

#[cfg(unix)]
impl Drop for Hidden {
    fn drop(&mut self) {
        use nix::sys::termios::{SetArg, tcsetattr};
        let _ = tcsetattr(std::io::stdin(), SetArg::TCSANOW, &self.0);
    }
}

/// Only Linux is supported; elsewhere the typing shows.
#[cfg(not(unix))]
struct Hidden;

#[cfg(not(unix))]
impl Hidden {
    fn start() -> Result<Self> {
        Ok(Self)
    }
}

#[cfg(not(unix))]
impl Drop for Hidden {
    fn drop(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_passwords() {
        for good in ["a", "bob", "web-01.x_y", "7"] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "Bob",
            "-a",
            ".",
            "a b",
            "a/b",
            "a:b",
            "é",
            &"a".repeat(33),
        ] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        assert!(check_password("123456789").is_err());
        assert!(check_password("ééééééééé").is_err());
        assert!(check_password("1234567890").is_ok());
        assert!(check_password("12345\n67890").is_err());
        assert!(check_password(&"x".repeat(257)).is_err());
    }

    #[test]
    fn passwords_verify() {
        let hash = hash_password("correct horse").unwrap();
        assert!(hash.starts_with("$argon2id$"), "{hash}");
        assert!(verify_password(Some(&hash), "correct horse"));
        assert!(!verify_password(Some(&hash), "wrong horse"));
        assert!(!verify_password(None, "nobody"));
    }

    #[test]
    fn typed_lines() {
        let read = |raw: &str| read_line(&mut raw.as_bytes());
        assert_eq!(read("secret\r\nrest").unwrap(), "secret");
        assert_eq!(read("no newline").unwrap(), "no newline");
        assert_eq!(read("aé\u{7f}b\n").unwrap(), "ab");
        assert_eq!(read("\u{8}wrong\u{15}right\n").unwrap(), "right");
        assert!(read("abc\u{3}").is_err());
        assert!(read(&"x".repeat(5000)).is_err());
    }

    #[test]
    fn a_new_user_never_inherits_sessions() {
        let store = Store::in_memory().unwrap();
        let session = |user: &str| {
            let sql = "INSERT INTO sessions (id, user, expires_at) VALUES (?1, ?1, ?2)";
            store.execute(sql, params![user, i64::MAX]).unwrap();
        };
        let sessions = || {
            store
                .rows("SELECT user FROM sessions", [], |r| r.get::<_, String>(0))
                .unwrap()
        };
        session("bob");
        assert!(add(&store, "bob", Role::Admin, "h").unwrap().is_some());
        assert!(sessions().is_empty());
        session("bob");
        assert!(add(&store, "bob", Role::Admin, "h").unwrap().is_none());
        assert_eq!(sessions(), ["bob"]);
        assert!(remove(&store, "bob").unwrap() && !remove(&store, "bob").unwrap());
        assert!(sessions().is_empty());
    }
}
