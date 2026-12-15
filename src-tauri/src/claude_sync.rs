//! Make a Clyde account the one Claude Code uses, by writing its OAuth directly
//! into Claude Code's own credential store — no proxy, no `settings.json` edits.
//!
//! Claude Code (default config dir) reads its subscription token from the macOS
//! Keychain item `Claude Code-credentials`, and shows identity from its global
//! config file → `oauthAccount` (see [`claude_json_path`] for which file that
//! is). To switch accounts we rewrite both, in place, preserving everything
//! else. Plain `claude` then talks straight to api.anthropic.com as the chosen
//! account — whether or not Clyde is running.
//!
//! Clyde always targets the user's *default* `claude` (the `~/.claude` config
//! dir / unsuffixed keychain service), regardless of any `CLAUDE_CONFIG_DIR` the
//! Clyde process itself may have inherited.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Map, Value};

use crate::model::{Account, Credential};

/// Keychain service for the default config dir.
const SERVICE: &str = "Claude Code-credentials";

/// The throwaway `apiKeyHelper` value the old proxy integration injected.
const LEGACY_HELPER_MARKER: &str = "echo clyde-managed-token";

fn home() -> Result<PathBuf> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .map_err(|_| anyhow!("no home directory"))
}

pub fn claude_dir() -> Result<PathBuf> {
    Ok(home()?.join(".claude"))
}

/// The global config file Claude Code actually reads, mirroring its own
/// resolution order (verified against Claude Code 2.1.227): `~/.claude/.config.json`
/// when that file exists, otherwise `~/.claude.json`.
///
/// Claude Code also honours `CLAUDE_CONFIG_DIR` at this step; Clyde deliberately
/// does not, for the same reason it pins the unsuffixed keychain service — the
/// job is to drive the `claude` the *user* runs, not whatever config dir Clyde's
/// own process happened to inherit. See [`legacy_claude_json_path`] for the file
/// earlier versions wrote instead.
fn claude_json_path() -> Result<PathBuf> {
    let dot_config = claude_dir()?.join(".config.json");
    if dot_config.exists() {
        return Ok(dot_config);
    }
    Ok(home()?.join(".claude.json"))
}

/// `~/.claude/.claude.json` — the file Clyde wrote before it mirrored Claude
/// Code's real resolution order, and still the correct target for anyone whose
/// `CLAUDE_CONFIG_DIR` is `~/.claude`. Kept in sync whenever it already exists,
/// so the two files can never disagree about who is logged in.
fn legacy_claude_json_path() -> Result<PathBuf> {
    Ok(claude_dir()?.join(".claude.json"))
}

pub fn settings_path() -> Result<PathBuf> {
    Ok(claude_dir()?.join("settings.json"))
}

/// A folder's own `.claude/settings.local.json`: per-machine settings for that
/// project, which outrank the user's and apply live to sessions running there.
pub fn local_settings_path(folder: &Path) -> PathBuf {
    folder.join(".claude").join("settings.local.json")
}

// ---- Claude Code's login renewal lock ---------------------------------------

/// Claude Code's lock around renewing its login: a directory
/// (`<config>/.oauth_refresh.lock`, proper-lockfile style, stale after 60 s).
/// Under it a session re-reads the keychain, renews only if the token there is
/// still the one it holds, and saves only if the keychain still holds the token
/// it renewed (read from Claude Code 2.1.337).
///
/// Clyde holds it while it renews or replaces the login Claude Code uses, so
/// a running session never sends the same refresh token at the same moment.
/// Refresh tokens are single use: of two renewals racing, one is refused, and a
/// session that loses can clear the login from the keychain.
pub struct LoginLock(PathBuf);

impl Drop for LoginLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

const LOGIN_LOCK_STALE: std::time::Duration = std::time::Duration::from_secs(60);

/// Take [`LoginLock`], waiting up to ~10 s for a session that holds it.
/// `None` when it can't be had (no `~/.claude`, or held all along): the caller
/// goes ahead without it, as before.
pub async fn lock_login() -> Option<LoginLock> {
    let path = claude_dir().ok()?.join(".oauth_refresh.lock");
    lock_dir(&path, 20, std::time::Duration::from_millis(500)).await
}

async fn lock_dir(path: &Path, tries: u32, wait: std::time::Duration) -> Option<LoginLock> {
    let mut waits = 0;
    loop {
        match std::fs::create_dir(path) {
            Ok(()) => return Some(LoginLock(path.to_path_buf())),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = std::fs::metadata(path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > LOGIN_LOCK_STALE);
                // Its holder died; proper-lockfile takes these over too.
                if stale && std::fs::remove_dir(path).is_ok() {
                    continue;
                }
                if waits >= tries {
                    tracing::debug!("Claude Code's login lock stayed busy; going ahead without it");
                    return None;
                }
                waits += 1;
                tokio::time::sleep(wait).await;
            }
            Err(e) => {
                tracing::debug!("couldn't take Claude Code's login lock: {e}");
                return None;
            }
        }
    }
}

// ---- running sessions -------------------------------------------------------

/// Session id → process id for every Claude Code session on the default
/// config, from the records it keeps in `~/.claude/sessions/<pid>.json`. The
/// id is the one each request carries in `x-claude-code-session-id` (verified
/// on 2.1.346), and it follows `/clear` and `/resume` within the same process.
pub fn session_pids() -> std::collections::HashMap<String, u32> {
    match claude_dir() {
        Ok(d) => session_pids_in(&d.join("sessions")),
        Err(_) => std::collections::HashMap::new(),
    }
}

fn session_pids_in(dir: &Path) -> std::collections::HashMap<String, u32> {
    let mut out = std::collections::HashMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(v) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            continue;
        };
        let pid = v.get("pid").and_then(Value::as_u64);
        let id = v.get("sessionId").and_then(Value::as_str);
        if let (Some(pid), Some(id)) = (pid, id) {
            out.insert(id.to_string(), pid as u32);
        }
    }
    out
}

// ---- keychain -------------------------------------------------------------

/// Read the raw `Claude Code-credentials` secret, if present.
fn read_secret() -> Option<String> {
    read_secret_strict().ok().flatten()
}

/// `security`'s exit status for errSecItemNotFound.
const SECURITY_ITEM_NOT_FOUND: i32 = 44;

/// Like [`read_secret`], but tells "no item yet" (`Ok(None)`) apart from "the
/// item exists and couldn't be read" (`Err`) — a locked keychain, a denied
/// prompt. Read-modify-write callers must not treat the second as empty.
fn read_secret_strict() -> Result<Option<String>> {
    read_secret_from(SERVICE)
}

fn read_secret_from(service: &str) -> Result<Option<String>> {
    let out = Command::new("security")
        .args(["find-generic-password", "-s", service, "-w"])
        .output()
        .context("running `security find-generic-password`")?;
    if out.status.code() == Some(SECURITY_ITEM_NOT_FOUND) {
        return Ok(None);
    }
    if !out.status.success() {
        return Err(anyhow!(
            "couldn't read the Claude Code keychain item: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let s = String::from_utf8(out.stdout)
        .context("keychain item isn't UTF-8")?
        .trim()
        .to_string();
    Ok((!s.is_empty()).then(|| decode_if_hex(s)))
}

/// `security -w` prints a password that isn't plain ASCII (e.g. an org name
/// with an accent) as bare hex. A JSON blob never starts with a hex digit, so
/// all-hex output is that encoding — decode it back.
fn decode_if_hex(s: String) -> String {
    let is_hex = s.len().is_multiple_of(2) && s.bytes().all(|b| b.is_ascii_hexdigit());
    if !is_hex {
        return s;
    }
    let bytes: Option<Vec<u8>> = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect();
    bytes.and_then(|b| String::from_utf8(b).ok()).unwrap_or(s)
}

/// Read the `acct` attribute of the existing item so an in-place update matches
/// it exactly (and doesn't create a duplicate item). Empty string if unknown.
fn read_account_attr() -> String {
    let Ok(out) = Command::new("security")
        .args(["find-generic-password", "-s", SERVICE, "-g"])
        .output()
    else {
        return String::new();
    };
    // `-g` prints the human-readable attribute dump to stderr.
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("\"acct\"<blob>=") {
            if let Some(inner) = rest
                .trim()
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
            {
                return inner.to_string();
            }
        }
    }
    String::new()
}

/// Write the secret back into the existing item in place. `-U` updates rather
/// than duplicates, preserving the item's existing access-control list so plain
/// `claude` keeps reading it without a prompt.
///
/// Mirrors Claude Code's own writer (2.1.278): the secret goes hex-encoded
/// (`-X`) through `security -i` so it stays out of the process argument list —
/// unless the command line is too long for `security -i`, in which case it falls
/// back to argv exactly as Claude Code does. The limit is real and silent:
/// `security -i` stores the truncated head of an over-long line as the password
/// and only then fails, and `mcpOAuth` alone pushes this item past it.
fn write_secret(secret: &str, acct: &str) -> Result<()> {
    write_secret_to(SERVICE, secret, acct)
}

/// Longest `security -i` line that is stored intact, with margin. Measured on
/// macOS 15: a 4,200-byte line kept 4,038 bytes of password, then exited 1.
const SECURITY_STDIN_LINE_MAX: usize = 4000;

/// How [`write_secret_to`] hands the secret to `security`.
#[derive(Debug, PartialEq)]
enum SecretWrite {
    /// One `security -i` line (keeps the secret out of `ps`).
    Stdin(String),
    /// Plain argv — only when the stdin line would be truncated.
    Argv(Vec<String>),
}

fn secret_write_command(service: &str, secret: &str, acct: &str) -> SecretWrite {
    let hex: String = secret.bytes().map(|b| format!("{b:02x}")).collect();

    // security(1)'s stdin parser supports double-quoted words with backslash
    // escapes; the hex payload itself needs none.
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut line = format!("add-generic-password -U -s \"{}\"", esc(service));
    if !acct.is_empty() {
        line.push_str(&format!(" -a \"{}\"", esc(acct)));
    }
    line.push_str(&format!(" -X \"{hex}\"\n"));
    if line.len() <= SECURITY_STDIN_LINE_MAX {
        return SecretWrite::Stdin(line);
    }

    let mut args: Vec<String> = vec!["add-generic-password".into(), "-U".into()];
    args.extend(["-s".into(), service.into()]);
    if !acct.is_empty() {
        args.extend(["-a".into(), acct.into()]);
    }
    args.extend(["-X".into(), hex]);
    SecretWrite::Argv(args)
}

fn write_secret_to(service: &str, secret: &str, acct: &str) -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;

    let out = match secret_write_command(service, secret, acct) {
        SecretWrite::Stdin(line) => {
            let mut child = Command::new("security")
                .arg("-i")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("running `security -i`")?;
            child
                .stdin
                .take()
                .ok_or_else(|| anyhow!("no stdin handle for `security -i`"))?
                .write_all(line.as_bytes())
                .context("writing to `security -i`")?;
            child
                .wait_with_output()
                .context("waiting for `security -i`")?
        }
        SecretWrite::Argv(args) => Command::new("security")
            .args(&args)
            .output()
            .context("running `security add-generic-password`")?,
    };
    if !out.status.success() {
        return Err(anyhow!(
            "security add-generic-password failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

// ---- public API -----------------------------------------------------------

/// Rewrite the identity block if it doesn't already describe `account`.
///
/// The keychain slot is the truth about who is logged in; the config file is
/// only a label. They drift apart in two ways worth healing: a Clyde old enough
/// to have written the wrong file left a stale identity behind, and `claude`
/// itself may have recorded a different account before Clyde took over the slot.
/// Either way Claude Code goes on comparing that stale `accountUuid` against the
/// account its live token resolves to — which is what surfaces as "belongs to a
/// different claude.ai account" on the Chrome bridge.
///
/// Returns whether anything was written.
pub fn repair_identity(account: &Account) -> Result<bool> {
    let want_uuid = account
        .oauth_account
        .as_ref()
        .and_then(|v| v.get("accountUuid"))
        .and_then(|v| v.as_str());

    let email_matches = account.email.is_none() || read_active_identity_email() == account.email;
    let uuid_matches = match want_uuid {
        Some(want) => read_active_identity_uuid().as_deref() == Some(want),
        None => true,
    };
    if email_matches && uuid_matches {
        return Ok(false);
    }
    update_claude_json(account)?;
    Ok(true)
}

/// Make `account` the active Claude Code account: write its OAuth into the
/// keychain and update `.claude.json`'s identity to match.
pub fn activate(account: &Account) -> Result<()> {
    // Preserve any other top-level keys already in the blob (e.g. `mcpOAuth`).
    // A read failure (locked keychain, denied prompt) aborts: starting empty
    // would erase every MCP server's login. Keychain reads are never torn, so an
    // unparsable item is already corrupt — e.g. truncated by an old Clyde — and
    // `claude` can't use it either; overwriting it is the repair.
    let mut root: Map<String, Value> = match read_secret_strict()? {
        None => Map::new(),
        Some(s) => match serde_json::from_str(&s) {
            Ok(Value::Object(m)) => m,
            _ => {
                tracing::warn!("Claude Code's keychain item was corrupt; rewriting it");
                Map::new()
            }
        },
    };

    // Plan metadata from the *outgoing* blob, used only as a fallback when the
    // incoming account didn't capture its own (e.g. added via token paste).
    let prev = root
        .get("claudeAiOauth")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    let mut oauth = Map::new();
    oauth.insert("accessToken".into(), json!(account.credential.access_token));
    oauth.insert(
        "refreshToken".into(),
        json!(account.credential.refresh_token),
    );
    oauth.insert("expiresAt".into(), json!(account.credential.expires_at));
    // Never write an empty scope list — Claude Code would see a scopeless
    // session. Fall back to whatever the blob already carried.
    let scopes = if account.credential.scopes.is_empty() {
        prev.get("scopes").cloned().unwrap_or_else(|| json!([]))
    } else {
        json!(account.credential.scopes)
    };
    oauth.insert("scopes".into(), scopes);

    // Write *this* account's plan, not whatever the previous account left behind.
    let subscription = account.subscription_raw.clone().or_else(|| {
        prev.get("subscriptionType")
            .and_then(|v| v.as_str())
            .map(String::from)
    });
    if let Some(sub) = &subscription {
        oauth.insert("subscriptionType".into(), json!(sub));
    }
    if let Some(tier) = account.rate_limit_tier.clone().or_else(|| {
        prev.get("rateLimitTier")
            .and_then(|v| v.as_str())
            .map(String::from)
    }) {
        oauth.insert("rateLimitTier".into(), json!(tier));
    }
    if let Some(is_max) = subscription
        .as_deref()
        .map(|s| s == "max")
        .or_else(|| prev.get("isMax").and_then(|v| v.as_bool()))
    {
        oauth.insert("isMax".into(), json!(is_max));
    }
    // Claude Code 2.1.34x keeps the login's identity beside its tokens and
    // trusts it over `.claude.json` when the two differ, so write this
    // account's — never the outgoing one's.
    if let Some((uuid, org)) = login_identity(account) {
        oauth.insert("accountUuid".into(), json!(uuid));
        if !org.is_empty() {
            oauth.insert("organizationUuid".into(), json!(org));
        }
    }
    root.insert("claudeAiOauth".into(), Value::Object(oauth));

    let secret = serde_json::to_string(&Value::Object(root))?;
    write_secret(&secret, &read_account_attr())?;

    update_claude_json(account)?;
    Ok(())
}

/// Read the credential Claude Code currently holds for the default account, so
/// Clyde can keep its own copy of the active account in sync with the rotations
/// Claude Code performs independently.
pub fn read_active_credential() -> Option<Credential> {
    let secret = read_secret()?;
    let v: Value = serde_json::from_str(&secret).ok()?;
    let o = v.get("claudeAiOauth")?;
    Some(Credential {
        access_token: o.get("accessToken")?.as_str()?.to_string(),
        refresh_token: o
            .get("refreshToken")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        expires_at: o.get("expiresAt").and_then(|x| x.as_i64()).unwrap_or(0),
        scopes: o
            .get("scopes")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// Push a rotated credential for the currently active account back into Claude
/// Code's keychain slot. Without this, a refresh Clyde performs (e.g. for usage
/// polling) consumes the refresh token while the keychain keeps the dead old
/// one — and the next `claude` run gets force-logged-out.
///
/// Guarded: only writes when the slot still holds the generation we rotated
/// from (`expected_old`), so a login the user did via `claude /login` in the
/// meantime is never clobbered. Returns whether the slot was updated.
pub fn write_active_credential(new: &Credential, expected_old: &Credential) -> Result<bool> {
    let Some(secret) = read_secret() else {
        return Ok(false);
    };
    let Ok(Value::Object(mut root)) = serde_json::from_str(&secret) else {
        return Ok(false);
    };
    let held_matches = root.get("claudeAiOauth").is_some_and(|o| {
        let tok = |k: &str| o.get(k).and_then(|v| v.as_str()).unwrap_or_default();
        let same_old = (!expected_old.refresh_token.is_empty()
            && tok("refreshToken") == expected_old.refresh_token)
            || tok("accessToken") == expected_old.access_token;
        let already_new = tok("accessToken") == new.access_token;
        same_old || already_new
    });
    if !held_matches {
        return Ok(false);
    }
    merge_credential(&mut root, new);
    let secret = serde_json::to_string(&Value::Object(root))?;
    write_secret(&secret, &read_account_attr())?;
    Ok(true)
}

/// Update just the token fields of a credential blob, leaving identity/plan
/// keys and sibling top-level keys (e.g. `mcpOAuth`) intact. An empty `scopes`
/// keeps the blob's existing list — some refresh responses omit scopes, and
/// writing `[]` would make Claude Code see a scopeless session.
fn merge_credential(root: &mut Map<String, Value>, cred: &Credential) {
    let oauth = root
        .entry("claudeAiOauth")
        .or_insert_with(|| Value::Object(Map::new()));
    if !oauth.is_object() {
        *oauth = Value::Object(Map::new());
    }
    let o = oauth.as_object_mut().expect("ensured object above");
    o.insert("accessToken".into(), json!(cred.access_token));
    o.insert("refreshToken".into(), json!(cred.refresh_token));
    o.insert("expiresAt".into(), json!(cred.expires_at));
    if !cred.scopes.is_empty() {
        o.insert("scopes".into(), json!(cred.scopes));
    } else if !o.contains_key("scopes") {
        o.insert("scopes".into(), json!([]));
    }
}

/// Count running `claude` processes (exact process name). Used to warn right
/// after a switch: live sessions adopt the new credential within ~30 s (Claude
/// Code's keychain reads are cached for 30 s, not "until restart"), and a
/// session's Claude-in-Chrome browser bridge is account-bound — it drops on the
/// account change and only recovers via `/chrome` → "Reconnect extension" or a
/// session restart.
pub fn running_claude_sessions() -> u32 {
    let Ok(out) = Command::new("pgrep").args(["-x", "claude"]).output() else {
        return 0;
    };
    if !out.status.success() {
        return 0; // no matches (exit 1) or pgrep unavailable
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count() as u32
}

/// The email of the identity Claude Code currently displays, from its global
/// config → `oauthAccount.emailAddress`. Tokens are opaque, so this is the only
/// offline way to tell *whose* credential the shared keychain slot holds.
///
/// Falls back to the legacy path so an upgrade doesn't briefly lose track of the
/// active identity before the next switch rewrites the real file.
pub fn read_active_identity_email() -> Option<String> {
    identity_field("emailAddress")
}

/// The `accountUuid` Claude Code has on file for the active identity — the same
/// value the Chrome extension keys its bridge connection on.
pub fn read_active_identity_uuid() -> Option<String> {
    identity_field("accountUuid")
}

/// The account the keychain login itself names (`claudeAiOauth.accountUuid`,
/// written by Claude Code 2.1.341+ and Clyde 1.4.1+). Unlike the config's
/// `oauthAccount`, it travels with the tokens, so it can't disagree with them.
pub fn read_active_login_uuid() -> Option<String> {
    let v: Value = serde_json::from_str(&read_secret()?).ok()?;
    v.pointer("/claudeAiOauth/accountUuid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn identity_field(key: &str) -> Option<String> {
    let paths = [claude_json_path().ok(), legacy_claude_json_path().ok()];
    for path in paths.into_iter().flatten() {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(found) = v
            .get("oauthAccount")
            .and_then(|o| o.get(key))
            .and_then(|x| x.as_str())
        {
            return Some(found.to_string());
        }
    }
    None
}

/// One-time self-heal: strip a stale proxy integration left in `settings.json`
/// by an older Clyde (so upgrading users aren't stuck pointing `claude` at a
/// dead proxy). Returns whether anything was removed.
pub fn cleanup_legacy_integration() -> Result<bool> {
    cleanup_legacy_at(
        &settings_path()?,
        &claude_dir()?.join(".clyde-integration-backup.json"),
    )
}

/// Strip Clyde's own proxy keys from a settings file, leaving everything else
/// (including a user's *own* `apiKeyHelper` / base URL) untouched.
fn cleanup_legacy_at(path: &Path, backup: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let text = std::fs::read_to_string(path)?;
    if text.trim().is_empty() {
        return Ok(false);
    }
    let mut root: Map<String, Value> = match serde_json::from_str(&text) {
        Ok(Value::Object(m)) => m,
        _ => return Ok(false),
    };
    let mut changed = false;

    if root.get("apiKeyHelper").and_then(|v| v.as_str()) == Some(LEGACY_HELPER_MARKER) {
        root.remove("apiKeyHelper");
        changed = true;
    }
    if let Some(env) = root.get_mut("env").and_then(|e| e.as_object_mut()) {
        let is_clyde_proxy = env
            .get("ANTHROPIC_BASE_URL")
            .and_then(|v| v.as_str())
            .is_some_and(|u| {
                (u.contains("127.0.0.1") || u.contains("localhost"))
                    // Clyde's own provider relay is current, not a leftover.
                    && crate::relay::provider_of(u).is_none()
            });
        if is_clyde_proxy {
            env.remove("ANTHROPIC_BASE_URL");
            changed = true;
        }
        if env.is_empty() {
            root.remove("env");
        }
    }

    if changed {
        write_json_atomic(path, &root)?;
        let _ = std::fs::remove_file(backup);
    }
    Ok(changed)
}

// ---- .claude.json ---------------------------------------------------------

/// Claude Code's global config, parsed — for reading keys Clyde doesn't own
/// (e.g. `mcpServers`). `None` when missing or unreadable.
/// The `env` object of `~/.claude/settings.json` (empty when there is none).
pub fn read_settings_env() -> Map<String, Value> {
    settings_path()
        .ok()
        .and_then(|p| read_json_object(&p).ok())
        .and_then(|mut root| match root.remove("env") {
            Some(Value::Object(env)) => Some(env),
            _ => None,
        })
        .unwrap_or_default()
}

/// Apply `edit` to `settings.json`'s `env`; write only when it reports a change.
/// An unparsable file is left alone rather than replaced.
pub fn edit_settings_env(edit: impl FnOnce(&mut Map<String, Value>) -> bool) -> Result<bool> {
    edit_settings_file(&settings_path()?, |root| edit_env(root, edit))
}

/// Read-modify-write a Claude Code settings file (user or a folder's local
/// one). `edit` reports whether it changed anything; only then is the file
/// written. A missing file starts empty; an unparsable one is left alone.
pub fn edit_settings_file(
    path: &Path,
    edit: impl FnOnce(&mut Map<String, Value>) -> Result<bool>,
) -> Result<bool> {
    let mut root = read_json_object(path)?;
    let changed = edit(&mut root)?;
    if changed {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_json_atomic(path, &root)?;
    }
    Ok(changed)
}

/// A settings file's top level (empty when missing or unreadable).
pub fn read_settings_file(path: &Path) -> Map<String, Value> {
    read_json_object(path).unwrap_or_default()
}

/// Apply `edit` to a settings root's `env` object, creating it if needed and
/// dropping it when it ends up empty.
pub fn edit_env(
    root: &mut Map<String, Value>,
    edit: impl FnOnce(&mut Map<String, Value>) -> bool,
) -> Result<bool> {
    let mut env = match root.remove("env") {
        Some(Value::Object(env)) => env,
        Some(other) => {
            root.insert("env".into(), other);
            return Err(anyhow!(
                "the settings file has a non-object \"env\"; leaving it alone"
            ));
        }
        None => Map::new(),
    };
    let changed = edit(&mut env);
    if !env.is_empty() {
        root.insert("env".into(), Value::Object(env));
    }
    Ok(changed)
}

/// Set `pairs` in an env object; reports whether any value changed.
pub fn set_pairs(env: &mut Map<String, Value>, pairs: &[(&str, String)]) -> bool {
    let mut changed = false;
    for (k, v) in pairs {
        if env.get(*k).and_then(Value::as_str) != Some(v.as_str()) {
            env.insert((*k).to_string(), Value::String(v.clone()));
            changed = true;
        }
    }
    changed
}

pub fn read_global_config() -> Option<Value> {
    let text = std::fs::read_to_string(claude_json_path().ok()?).ok()?;
    serde_json::from_str(&text).ok()
}

/// Set one boolean top-level key in the global config, preserving everything
/// else — same file resolution and legacy mirroring as the identity write.
pub fn set_global_flag(key: &str, value: bool) -> Result<()> {
    let set = |path: &Path| -> Result<()> {
        let mut root = read_json_object(path)?;
        root.insert(key.into(), json!(value));
        write_json_atomic(path, &root)
    };
    let main = claude_json_path()?;
    set(&main)?;
    let legacy = legacy_claude_json_path()?;
    if legacy.exists() && legacy != main {
        set(&legacy)?;
    }
    Ok(())
}

// ---- sessions following a switch -------------------------------------------
//
// Claude Code records which login a session started on (a `session-owner`
// transcript row). Since 2.1.341, behind the server-side flag
// `tengu_serene_hammock`, a session whose login has changed sends nothing and
// asks which account to use ("This session belongs to another account, so
// nothing was sent"). After a Clyde switch every running session stopped there
// until someone answered it. Two levers, both Claude Code's own:
// - `CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG` turns the dialog off. A session reads
//   it when it first checks its owner and then keeps that answer, so it reaches
//   sessions started after it is set (and provider switches, which can't be
//   remembered).
// - `approvedAccountMoves` in the global config is what the dialog's "switch
//   without asking from now on" writes, one key per direction
//   (`login:<account>:<org>>login:<account>:<org>`). It is checked on every
//   request, so it also reaches sessions that were already running.

/// Settings env var that switches Claude Code's session-owner dialog off.
pub const ACCOUNT_DIALOG_ENV: &str = "CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG";

/// Set (`on`) or remove the dialog switch in `settings.json`'s env. Reports
/// whether the file changed.
pub fn set_account_dialog_off(on: bool) -> Result<bool> {
    edit_settings_env(|env| {
        if on {
            set_pairs(env, &[(ACCOUNT_DIALOG_ENV, "1".to_string())])
        } else {
            env.remove(ACCOUNT_DIALOG_ENV).is_some()
        }
    })
}

/// An account's login as Claude Code's session-owner records name it:
/// `(accountUuid, organizationUuid)`. `None` until Clyde knows the account's uuid.
pub fn login_identity(account: &Account) -> Option<(String, String)> {
    let meta = account.oauth_account.as_ref()?;
    let uuid = meta
        .get("accountUuid")?
        .as_str()
        .filter(|s| !s.is_empty())?;
    let org = meta
        .get("organizationUuid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some((uuid.to_string(), org.to_string()))
}

/// The `approvedAccountMoves` key for a session started on `from` continuing
/// on `to` (Claude Code's own format).
fn move_key(from: &(String, String), to: &(String, String)) -> String {
    format!("login:{}:{}>login:{}:{}", from.0, from.1, to.0, to.1)
}

/// Approve every move between these logins, both directions, in Claude Code's
/// global config. Only adds missing keys, never removes one, and writes only
/// when something was missing. Reports whether it wrote.
pub fn approve_account_moves(logins: &[(String, String)]) -> Result<bool> {
    let approve = |path: &Path| -> Result<bool> {
        let mut root = read_json_object(path)?;
        if !approve_moves_in(&mut root, logins) {
            return Ok(false);
        }
        write_json_atomic(path, &root)?;
        Ok(true)
    };
    let main = claude_json_path()?;
    let wrote = approve(&main)?;
    let legacy = legacy_claude_json_path()?;
    if legacy.exists() && legacy != main {
        approve(&legacy)?;
    }
    Ok(wrote)
}

fn approve_moves_in(root: &mut Map<String, Value>, logins: &[(String, String)]) -> bool {
    let mut unique: Vec<&(String, String)> = Vec::new();
    for l in logins {
        if !unique.contains(&l) {
            unique.push(l);
        }
    }
    let wanted: Vec<String> = unique
        .iter()
        .flat_map(|from| {
            unique
                .iter()
                .filter(move |to| to != &from)
                .map(move |to| move_key(from, to))
        })
        .collect();
    let moves = root
        .entry("approvedAccountMoves")
        .or_insert_with(|| Value::Object(Map::new()));
    if !moves.is_object() {
        *moves = Value::Object(Map::new());
    }
    let moves = moves.as_object_mut().expect("ensured object above");
    let mut changed = false;
    for key in wanted {
        if moves.get(&key) != Some(&Value::Bool(true)) {
            moves.insert(key, Value::Bool(true));
            changed = true;
        }
    }
    if moves.is_empty() {
        root.remove("approvedAccountMoves");
    }
    changed
}

fn update_claude_json(account: &Account) -> Result<()> {
    write_identity(&claude_json_path()?, account)?;
    // Only ever *update* the legacy file — never create one, or we'd resurrect
    // the very split-brain this fix removes.
    let legacy = legacy_claude_json_path()?;
    if legacy.exists() && Some(&legacy) != claude_json_path().ok().as_ref() {
        write_identity(&legacy, account)?;
    }
    Ok(())
}

fn write_identity(path: &Path, account: &Account) -> Result<()> {
    let mut root = read_json_object(path)?;

    let oauth_account = if let Some(meta) = &account.oauth_account {
        // Replace wholesale rather than merge: the fields we'd leave behind
        // (organizationName, seatTier, …) describe the *outgoing* account, and
        // showing another account's org is worse than showing none.
        meta.clone()
    } else {
        // No captured identity: patch the email onto whatever's there.
        let mut existing = root
            .get("oauthAccount")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if let (Some(obj), Some(email)) = (existing.as_object_mut(), account.email.as_ref()) {
            obj.insert("emailAddress".into(), json!(email));
        }
        existing
    };
    root.insert("oauthAccount".into(), oauth_account);
    write_json_atomic(path, &root)
}

/// Read a JSON-object config file for a read-modify-write. A missing file is an
/// empty object; anything else that fails to parse is an error, never a blank
/// slate — writing a blank slate back is how a 400 KB `.claude.json` becomes
/// `{"oauthAccount": …}`. `claude` rewrites these files constantly, so a parse
/// failure is retried briefly in case we caught one mid-write.
fn read_json_object(path: &Path) -> Result<Map<String, Value>> {
    let name = path.display();
    let mut last_err = None;
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {name}")),
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(m)) => return Ok(m),
            Ok(_) => return Err(anyhow!("{name} isn't a JSON object; leaving it alone")),
            Err(e) => last_err = Some(e),
        }
    }
    Err(anyhow!(
        "{name} isn't valid JSON ({}); leaving it alone",
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// Replace a config file atomically: write a sibling temp file, then rename it
/// over the target, so neither a crash nor a concurrent reader ever sees a
/// half-written file. Symlinks are followed (the link survives) and an existing
/// file's permissions are kept; new files are owner-only.
fn write_json_atomic(path: &Path, root: &Map<String, Value>) -> Result<()> {
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = target
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", target.display()))?;
    let file_name = target
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", target.display()))?
        .to_string_lossy();
    let tmp = dir.join(format!(".{file_name}.clyde-{}.tmp", std::process::id()));

    let body = serde_json::to_string_pretty(&Value::Object(root.clone()))?;
    let result = (|| -> Result<()> {
        std::fs::write(&tmp, body).with_context(|| format!("writing {}", tmp.display()))?;
        match std::fs::metadata(&target) {
            Ok(meta) => std::fs::set_permissions(&tmp, meta.permissions())?,
            Err(_) => set_private(&tmp),
        }
        std::fs::rename(&tmp, &target).with_context(|| format!("replacing {}", target.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(unix)]
fn set_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_private(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("clyde_test_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn account_with_email(email: &str) -> Account {
        serde_json::from_value(json!({
            "id": "t", "label": "t", "email": email,
            "credential": { "access_token": "a", "refresh_token": "r", "expires_at": 0, "scopes": [] }
        }))
        .unwrap()
    }

    #[test]
    fn identity_write_refuses_an_unparsable_config_and_leaves_it_untouched() {
        let path = tmp("torn").join(".claude.json");
        let torn = r#"{"projects": {"/a": {}}, "mcpServers": {"x"#; // caught mid-write
        std::fs::write(&path, torn).unwrap();

        assert!(write_identity(&path, &account_with_email("b@x.com")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), torn);
    }

    #[test]
    fn identity_write_keeps_every_other_key_and_follows_symlinks() {
        let dir = tmp("keep");
        let real = dir.join("real.json");
        let link = dir.join(".claude.json");
        let _ = std::fs::remove_file(&link);
        std::fs::write(
            &real,
            r#"{"projects": {"/a": {}}, "mcpServers": {"x": {}}, "oauthAccount": {"emailAddress": "a@x.com"}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        write_identity(&link, &account_with_email("b@x.com")).unwrap();

        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(v["oauthAccount"]["emailAddress"], "b@x.com");
        assert!(v["projects"]["/a"].is_object() && v["mcpServers"]["x"].is_object());
        // No temp files left behind.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn secret_goes_over_stdin_as_hex_while_it_fits() {
        let SecretWrite::Stdin(line) = secret_write_command(SERVICE, r#"{"a":"\"q\""}"#, "me")
        else {
            panic!("a small secret must not go through argv");
        };
        assert_eq!(
            line,
            "add-generic-password -U -s \"Claude Code-credentials\" -a \"me\" \
             -X \"7b2261223a225c22715c22227d\"\n"
        );
    }

    #[test]
    fn oversized_secret_falls_back_to_argv_instead_of_being_truncated() {
        // The real item: ~3.7 KB of JSON, most of it `mcpOAuth`.
        let secret = format!(r#"{{"mcpOAuth":"{}"}}"#, "x".repeat(3700));
        match secret_write_command(SERVICE, &secret, "me") {
            SecretWrite::Argv(args) => {
                let hex = args.last().unwrap();
                assert_eq!(hex.len(), secret.len() * 2);
                assert_eq!(&args[..2], ["add-generic-password", "-U"]);
            }
            SecretWrite::Stdin(line) => panic!("{}-byte line would be truncated", line.len()),
        }
    }

    /// Round-trips through the real keychain under a throwaway service name.
    /// `cargo test -- --ignored keychain_roundtrip`
    #[test]
    #[ignore]
    fn keychain_roundtrip_small_and_oversized() {
        let service = "clyde-test-roundtrip";
        for n in [10, 3700, 6000] {
            let secret = format!(r#"{{"mcpOAuth":"{}","q":"\"é\""}}"#, "x".repeat(n));
            write_secret_to(service, &secret, "clyde-test").unwrap();
            let read = read_secret_from(service);
            let _ = Command::new("security")
                .args(["delete-generic-password", "-s", service, "-a", "clyde-test"])
                .output();
            assert_eq!(read.unwrap().as_deref(), Some(secret.as_str()), "n={n}");
        }
    }

    #[test]
    fn merge_credential_updates_tokens_but_preserves_everything_else() {
        let mut root: Map<String, Value> = serde_json::from_str(
            r#"{
                "claudeAiOauth": {
                    "accessToken": "old-a", "refreshToken": "old-r", "expiresAt": 1,
                    "scopes": ["user:inference"],
                    "subscriptionType": "max", "rateLimitTier": "default_claude_max_20x"
                },
                "mcpOAuth": { "keep": "me" }
            }"#,
        )
        .unwrap();
        let cred = Credential {
            access_token: "new-a".into(),
            refresh_token: "new-r".into(),
            expires_at: 99,
            scopes: vec![], // a refresh response that omitted scopes
        };
        merge_credential(&mut root, &cred);

        let o = root.get("claudeAiOauth").unwrap();
        assert_eq!(o.get("accessToken").unwrap(), "new-a");
        assert_eq!(o.get("refreshToken").unwrap(), "new-r");
        assert_eq!(o.get("expiresAt").unwrap(), 99);
        // Empty scopes must not wipe the blob's existing list.
        assert_eq!(o.get("scopes").unwrap(), &json!(["user:inference"]));
        // Plan metadata and sibling top-level keys survive a token rotation.
        assert_eq!(o.get("subscriptionType").unwrap(), "max");
        assert_eq!(root.get("mcpOAuth").unwrap().get("keep").unwrap(), "me");
    }

    #[test]
    fn strips_clyde_proxy_keys_but_keeps_everything_else() {
        let dir = tmp("strip");
        let settings = dir.join("settings.json");
        let backup = dir.join(".clyde-integration-backup.json");
        std::fs::write(&backup, "{}").unwrap();
        std::fs::write(
            &settings,
            r#"{
                "apiKeyHelper": "echo clyde-managed-token",
                "effortLevel": "high",
                "env": {
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:8787",
                    "CLAUDE_CODE_MAX_OUTPUT_TOKENS": "64000"
                }
            }"#,
        )
        .unwrap();

        assert!(cleanup_legacy_at(&settings, &backup).unwrap());

        let v: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert!(v.get("apiKeyHelper").is_none());
        let env = v.get("env").unwrap().as_object().unwrap();
        assert!(env.get("ANTHROPIC_BASE_URL").is_none());
        assert_eq!(env.get("CLAUDE_CODE_MAX_OUTPUT_TOKENS").unwrap(), "64000");
        assert_eq!(v.get("effortLevel").unwrap(), "high");
        assert!(!backup.exists(), "stale backup should be removed");

        // Idempotent: a now-clean file is left alone.
        assert!(!cleanup_legacy_at(&settings, &backup).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leaves_a_users_own_apikeyhelper_and_base_url_untouched() {
        let dir = tmp("preserve");
        let settings = dir.join("settings.json");
        let backup = dir.join("b.json");
        // A genuine user/corporate config must survive — only Clyde's own
        // localhost proxy marker is removed.
        std::fs::write(
            &settings,
            r#"{"apiKeyHelper":"echo my-own-helper","env":{"ANTHROPIC_BASE_URL":"https://corp.proxy.example"}}"#,
        )
        .unwrap();

        assert!(!cleanup_legacy_at(&settings, &backup).unwrap());

        let v: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(v.get("apiKeyHelper").unwrap(), "echo my-own-helper");
        assert_eq!(
            v.get("env").unwrap().get("ANTHROPIC_BASE_URL").unwrap(),
            "https://corp.proxy.example"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn account_with_identity(uuid: &str, org: Option<&str>) -> Account {
        let mut a = account_with_email("x@example.com");
        let mut meta = json!({"accountUuid": uuid, "emailAddress": "x@example.com"});
        if let Some(org) = org {
            meta["organizationUuid"] = json!(org);
        }
        a.oauth_account = Some(meta);
        a
    }

    #[test]
    fn login_identity_needs_an_account_uuid() {
        assert_eq!(login_identity(&account_with_email("x@example.com")), None);
        assert_eq!(
            login_identity(&account_with_identity("u1", Some("o1"))),
            Some(("u1".into(), "o1".into()))
        );
        // Claude Code writes a missing organization as "".
        assert_eq!(
            login_identity(&account_with_identity("u1", None)),
            Some(("u1".into(), String::new()))
        );
    }

    #[test]
    fn approves_every_move_both_ways_in_claude_codes_format() {
        let a = ("ua".to_string(), "oa".to_string());
        let b = ("ub".to_string(), "ob".to_string());
        let c = ("uc".to_string(), String::new());
        let mut root = Map::new();
        root.insert(
            "approvedAccountMoves".into(),
            json!({"login:x:y>login:z:w": true}),
        );
        root.insert("projects".into(), json!({"/p": {}}));
        assert!(approve_moves_in(
            &mut root,
            &[a.clone(), b.clone(), c.clone(), a.clone()]
        ));
        let moves = root["approvedAccountMoves"].as_object().unwrap();
        // 3 logins → 6 directed moves, plus the user's own key, kept.
        assert_eq!(moves.len(), 7);
        assert_eq!(moves["login:ua:oa>login:ub:ob"], json!(true));
        assert_eq!(moves["login:ub:ob>login:ua:oa"], json!(true));
        assert_eq!(moves["login:uc:>login:ua:oa"], json!(true));
        assert_eq!(moves["login:x:y>login:z:w"], json!(true));
        assert!(!moves.contains_key("login:ua:oa>login:ua:oa"));
        assert!(root.contains_key("projects"));
        // Idempotent: nothing missing → no write.
        assert!(!approve_moves_in(&mut root, &[a, b, c]));
    }

    #[test]
    fn a_single_login_approves_nothing_and_adds_no_key() {
        let mut root = Map::new();
        assert!(!approve_moves_in(&mut root, &[("ua".into(), "oa".into())]));
        assert!(!root.contains_key("approvedAccountMoves"));
    }

    #[tokio::test]
    async fn the_login_lock_is_claude_codes_directory_lock() {
        let path = tmp("lock").join(".oauth_refresh.lock");
        let _ = std::fs::remove_dir(&path);
        let wait = std::time::Duration::from_millis(1);
        let held = lock_dir(&path, 1, wait).await.expect("a free lock");
        assert!(path.is_dir());
        assert!(
            lock_dir(&path, 3, wait).await.is_none(),
            "held by someone else"
        );
        drop(held);
        assert!(!path.exists(), "released");

        // A holder that died long ago: taken over, as proper-lockfile does.
        std::fs::create_dir(&path).unwrap();
        let ok = Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(ok.success());
        assert!(lock_dir(&path, 1, wait).await.is_some());
        assert!(!path.exists());
    }

    #[test]
    fn reads_which_process_each_session_id_belongs_to() {
        let d = tmp("sessions");
        std::fs::write(
            d.join("123.json"),
            r#"{"pid":123,"sessionId":"s-1","cwd":"/x"}"#,
        )
        .unwrap();
        std::fs::write(d.join("456.json"), r#"{"pid":456,"sessionId":"s-2"}"#).unwrap();
        std::fs::write(d.join("456.abc.key"), "x").unwrap();
        std::fs::write(d.join("789.json"), "not json").unwrap();
        let m = session_pids_in(&d);
        assert_eq!(m.get("s-1"), Some(&123));
        assert_eq!(m.get("s-2"), Some(&456));
        assert_eq!(m.len(), 2);
    }
}
