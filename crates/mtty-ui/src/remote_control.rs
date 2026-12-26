//! Private-pipe administration of an existing miao Runtime.
//! Call on a background job. Never put requests or replies in logs: invitations
//! contain secrets and relay setup requests contain an account password.

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Serialize)]
#[serde(tag = "method", rename_all = "lowercase")]
pub enum Operation {
    Status,
    Session {
        #[serde(rename = "sessionID")]
        session_id: String,
    },
    Invite {
        policy: Policy,
    },
    Pending,
    Devices,
    Approve {
        #[serde(rename = "pairingID")]
        pairing_id: String,
        #[serde(rename = "publicKey")]
        public_key: String,
    },
    Reject {
        #[serde(rename = "pairingID")]
        pairing_id: String,
    },
    Revoke {
        #[serde(rename = "grantID")]
        grant_id: String,
        #[serde(rename = "grantVersion")]
        grant_version: u64,
    },
    Setup {
        #[serde(rename = "hubURL")]
        hub_url: String,
        email: String,
        password: String,
        name: String,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Policy {
    pub permissions: Vec<String>,
    #[serde(rename = "projectIDs")]
    pub project_ids: Vec<String>,
    #[serde(rename = "sessionIDs")]
    pub session_ids: Vec<String>,
    pub expires_at: i64,
    /// Owner opt-in: same-account devices are admitted without scanning.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_admit: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Serialize)]
pub struct Request {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage: Option<String>,
    #[serde(rename = "runtimeID", skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(flatten)]
    pub operation: Operation,
}

// Deliberately no Debug implementation on secret-bearing request/reply types.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireReply {
    version: u8,
    ok: bool,
    #[serde(rename = "runtimeID")]
    runtime_id: Option<String>,
    data: Option<Value>,
    error: Option<String>,
}

pub struct Reply {
    pub runtime_id: String,
    pub data: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidRequest,
    NoRuntime,
    RuntimeChanged,
    Unavailable,
    /// Includes timeout/cancellation: inspect authoritative state before retry.
    Unconfirmed,
}

/// Run only a trusted executable. This never uses a shell or pane input.
/// All failures during mutations are conservatively uncertain; never retry them
/// automatically. `cancel` also ends a read without leaving an owned child alive.
pub fn call(executable: &Path, request: &Request, cancel: &AtomicBool) -> Result<Reply, Error> {
    call_with_deadline(executable, request, cancel, Duration::from_secs(120))
}

fn call_with_deadline(
    executable: &Path,
    request: &Request,
    cancel: &AtomicBool,
    budget: Duration,
) -> Result<Reply, Error> {
    let read = matches!(
        request.operation,
        Operation::Status | Operation::Session { .. } | Operation::Pending | Operation::Devices
    );
    let failure = || {
        if read {
            Error::Unavailable
        } else {
            Error::Unconfirmed
        }
    };
    if !matches!(request.operation, Operation::Status) && request.runtime_id.is_none() {
        return Err(Error::InvalidRequest);
    }
    let mut value = serde_json::to_value(request).map_err(|_| Error::InvalidRequest)?;
    value["version"] = Value::from(1);
    let bytes = serde_json::to_vec(&value).map_err(|_| Error::InvalidRequest)?;
    if bytes.len() > 65_536 {
        return Err(Error::InvalidRequest);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(failure());
    }
    let mut command = Command::new(executable);
    command
        .args(["runtime", "access"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().map_err(|_| failure())?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let writer = std::thread::spawn(move || stdin.write_all(&bytes));
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .take(1_048_577)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let started = Instant::now();
    let outcome = loop {
        if cancel.load(Ordering::Relaxed) || started.elapsed() >= budget {
            break Err(failure());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                break if status.success() {
                    Ok(())
                } else {
                    Err(failure())
                }
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break Err(failure()),
        }
    };
    if outcome.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let wrote = writer
        .join()
        .map_err(|_| failure())
        .and_then(|result| result.map_err(|_| failure()));
    let output = reader
        .join()
        .map_err(|_| failure())
        .and_then(|result| result.map_err(|_| failure()));
    outcome?;
    wrote?;
    decode(&output?, request, failure())
}

fn decode(bytes: &[u8], request: &Request, failure: Error) -> Result<Reply, Error> {
    if bytes.len() > 1_048_576 {
        return Err(failure);
    }
    let wire: WireReply = serde_json::from_slice(bytes).map_err(|_| failure)?;
    if wire.version != 1 {
        return Err(failure);
    }
    if !wire.ok {
        return Err(match wire.error.as_deref() {
            Some("invalidRequest") => Error::InvalidRequest,
            Some("noRuntime") => Error::NoRuntime,
            Some("runtimeChanged") => Error::RuntimeChanged,
            Some("unavailable") => Error::Unavailable,
            _ => Error::Unconfirmed,
        });
    }
    let runtime_id = wire.runtime_id.ok_or(Error::Unconfirmed)?;
    if runtime_id.is_empty() || wire.error.is_some() {
        return Err(Error::Unconfirmed);
    }
    if request
        .runtime_id
        .as_ref()
        .is_some_and(|expected| expected != &runtime_id)
    {
        return Err(Error::RuntimeChanged);
    }
    if wire.data.is_none() && !matches!(request.operation, Operation::Reject { .. }) {
        return Err(failure);
    }
    // A successful rejection legitimately returns JSON null.
    Ok(Reply {
        runtime_id,
        data: wire.data.unwrap_or(Value::Null),
    })
}

/// The `(runtimeID, storage)` an observing client reported for its pane, when
/// that client owns the Runtime. Attached, missing or malformed context must
/// never reach the bridge: only an owned Runtime may receive credentials.
pub fn owned_runtime_context(state: &Value) -> Option<(String, String)> {
    let context = state.get("runtime_context")?;
    if context.get("kind")?.as_str()? != "owned" {
        return None;
    }
    let runtime_id = context.get("runtimeID")?.as_str()?.to_string();
    let storage = context.get("storage")?.as_str()?.to_string();
    Some((runtime_id, storage))
}

/// The Remote Control summary the title bar and connection window use; no
/// secrets. The host/runtime identity is what the private pipe already
/// attested, and `session_ids` is the local publication gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountStatus {
    pub enabled: bool,
    pub connected: bool,
    pub host_id: Option<String>,
    pub runtime_id: Option<String>,
    pub host_public_key: Option<String>,
    pub hub_url: Option<String>,
    pub account_id: Option<String>,
    pub session_ids: Vec<String>,
}

/// A short-lived pairing invitation. Its secret is delivered only in the URI
/// fragment; this type deliberately does not implement `Debug`.
#[derive(Clone)]
pub struct Invitation {
    pub pairing_id: String,
    pub secret: String,
    pub hub_url: String,
    pub host_id: String,
    pub runtime_id: String,
    pub host_public_key: String,
    pub expires_at: i64,
}

impl Invitation {
    /// `miao://pair#<base64url JSON>`, the form the phone scanner and link
    /// entry accept. The secret stays in the fragment.
    pub fn uri(&self) -> String {
        let value = serde_json::json!({
            "version": 1,
            "pairingID": self.pairing_id,
            "secret": self.secret,
            "hubURL": self.hub_url,
            "hostID": self.host_id,
            "runtimeID": self.runtime_id,
            "hostPublicKey": self.host_public_key,
            "expiresAt": self.expires_at,
        });
        format!(
            "miao://pair#{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(serde_json::to_vec(&value).unwrap_or_default())
        )
    }
}

/// A device that claimed an invitation and waits for the owner's exact-key
/// approval. The policy is what the grant will carry if approved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub pairing_id: String,
    pub public_key: String,
    pub label: String,
    pub permissions: Vec<String>,
    pub project_ids: Vec<String>,
    pub session_ids: Vec<String>,
    pub expires_at: i64,
}

/// An approved device grant. `version` is the observed version a revoke must
/// name, so a stale window cannot revoke a newer grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub id: String,
    pub version: u64,
    pub public_key: String,
    pub label: String,
    pub permissions: Vec<String>,
    pub project_ids: Vec<String>,
    pub session_ids: Vec<String>,
    pub created_at: i64,
    pub expires_at: i64,
    pub revoked_at: Option<i64>,
}

/// Non-secret summary of the machine's mhub account registration (`remote-host.json`).
/// Never holds or logs the host relay token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteAccount {
    pub signed_in: bool,
    pub hub_url: Option<String>,
    pub account_id: Option<String>,
    pub account_name: Option<String>,
    pub account_email: Option<String>,
    pub name: Option<String>,
    pub config_path: PathBuf,
}

impl RemoteAccount {
    /// Human-readable account identity for title-bar chips and the Account dialog.
    pub fn display_identity(&self) -> Option<String> {
        if let Some(name) = self.account_name.as_deref().filter(|s| !s.is_empty()) {
            return Some(name.to_string());
        }
        if let Some(email) = self.account_email.as_deref().filter(|s| !s.is_empty()) {
            return Some(email.to_string());
        }
        self.account_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|id| id.chars().take(12).collect())
    }
}

/// Canonical path of the unified mhub host registration file shared with `miao`.
pub fn remote_host_config_path() -> Option<PathBuf> {
    remote_host_config_path_with(|key| std::env::var_os(key))
}

fn remote_host_config_path_with(
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(explicit) = env("MIAO_REMOTE_CONTROL_CONFIG") {
        let value = PathBuf::from(explicit);
        if !value.as_os_str().is_empty() {
            return Some(value);
        }
    }
    if let Some(data) = env("MIAO_DATA_HOME") {
        return Some(PathBuf::from(data).join("remote-host.json"));
    }
    if let Some(xdg) = env("XDG_DATA_HOME") {
        return Some(PathBuf::from(xdg).join("miao").join("remote-host.json"));
    }
    let home = env("HOME").or_else(|| env("USERPROFILE"))?;
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("miao")
            .join("remote-host.json"),
    )
}

/// Read the non-secret mhub sign-in state directly from disk.
pub fn read_remote_account() -> Option<RemoteAccount> {
    let path = remote_host_config_path()?;
    Some(read_remote_account_at(&path))
}

fn read_remote_account_at(path: &Path) -> RemoteAccount {
    let empty = RemoteAccount {
        signed_in: false,
        hub_url: None,
        account_id: None,
        account_name: None,
        account_email: None,
        name: None,
        config_path: path.to_path_buf(),
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return empty;
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return empty;
    };
    let hub_url = text(&value, "hubURL");
    let account_id = text(&value, "accountID");
    let account_name = text(&value, "accountName");
    let account_email = text(&value, "accountEmail");
    let name = text(&value, "name");
    let has_token = value
        .get("hostToken")
        .and_then(Value::as_str)
        .is_some_and(|token| !token.is_empty());
    RemoteAccount {
        signed_in: hub_url.is_some() && has_token,
        hub_url,
        account_id,
        account_name,
        account_email,
        name,
        config_path: path.to_path_buf(),
    }
}

/// Official China-region mhub relay (paired with `miao.biz` CNY wallet).
pub const HUB_CN: &str = "https://hub.miao.biz";
/// Official Global mhub relay.
pub const HUB_GLOBAL: &str = "https://hub.mtty.dev";
/// Portal origin for `miao.biz` managed wallet & zero-API-key client-key API.
pub const MIAO_BIZ_WALLET_ORIGIN: &str = "https://miao.biz";
/// Direct top-up page on `miao.biz`.
pub const MIAO_BIZ_TOPUP_URL: &str = "https://miao.biz/zh/account/topup/";

/// Non-secret summary of a signed-in `miao.biz` wallet and auto-synced provider.
/// Deliberately never stores the managed API key.
#[derive(Clone, Debug, PartialEq)]
pub struct MiaoWalletSnapshot {
    pub user_name: Option<String>,
    pub hub_url: String,
    pub provider_id: String,
    pub currency: String,
    pub used: f64,
    pub limit: Option<f64>,
    pub models: Vec<String>,
    pub topup_url: String,
    pub provider_synced: bool,
}

impl MiaoWalletSnapshot {
    /// Remaining prepaid balance when a quota limit is set.
    pub fn remaining(&self) -> Option<f64> {
        self.limit.map(|l| (l - self.used).max(0.0))
    }

    /// Format a currency amount (CNY -> `¥X.XX`, USD -> `$X.XX`).
    pub fn format_money(currency: &str, amount: f64) -> String {
        let cur = currency.trim().to_ascii_uppercase();
        if cur == "CNY" || cur == "RMB" {
            format!("\u{00a5}{amount:.2}")
        } else if cur == "USD" {
            format!("${amount:.2}")
        } else if cur.is_empty() {
            format!("{amount:.2}")
        } else {
            format!("{amount:.2} {cur}")
        }
    }

    /// Compact top-bar balance label (e.g. `¥12.50`).
    pub fn compact_balance(&self) -> String {
        match self.remaining() {
            Some(rem) => Self::format_money(&self.currency, rem),
            None => Self::format_money(&self.currency, self.used),
        }
    }
}

/// Map a hub URL to its paired wallet portal origin (`hub.miao.biz` -> `https://miao.biz`).
pub fn wallet_origin_for_hub(hub_url: &str) -> Option<&'static str> {
    if hub_url.trim().to_ascii_lowercase().contains("miao.biz") {
        Some(MIAO_BIZ_WALLET_ORIGIN)
    } else {
        None
    }
}

/// Sign this machine in via GitHub OAuth through `miao remote login --json`.
/// Runs on a background thread and respects `cancel`.
pub fn login_with_github(executable: &Path, cancel: &AtomicBool) -> Result<RemoteAccount, Error> {
    login_with_github_on_hub(executable, None, cancel)
}

/// Sign this machine in via GitHub OAuth against an explicit hub URL (e.g.
/// `https://hub.miao.biz` or `https://hub.mtty.dev`).
pub fn login_with_github_on_hub(
    executable: &Path,
    hub_url: Option<&str>,
    cancel: &AtomicBool,
) -> Result<RemoteAccount, Error> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Unconfirmed);
    }
    let mut command = Command::new(executable);
    command.args(["remote", "login", "--json"]);
    if let Some(hub) = hub_url.map(str::trim).filter(|s| !s.is_empty()) {
        command.args(["--hub", hub]);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(home) = mtty_config::home_dir() {
        command.current_dir(home);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().map_err(|_| Error::Unavailable)?;
    let started = Instant::now();
    let budget = Duration::from_secs(310);
    loop {
        if cancel.load(Ordering::Relaxed) || started.elapsed() >= budget {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Unconfirmed);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Err(Error::Unconfirmed);
                }
                let account = read_remote_account().ok_or(Error::Unavailable)?;
                return if account.signed_in {
                    Ok(account)
                } else {
                    Err(Error::Unconfirmed)
                };
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::Unconfirmed);
            }
        }
    }
}

/// Sign out by removing the local mhub host registration document.
pub fn logout_remote(executable: Option<&Path>) -> Result<RemoteAccount, Error> {
    if let Some(exe) = executable {
        let mut command = Command::new(exe);
        command
            .args(["remote", "logout"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let _ = command.status();
    }
    if let Some(path) = remote_host_config_path() {
        let _ = std::fs::remove_file(&path);
        if let Some(account_path) = path.parent().map(|d| d.join("miao-account.json")) {
            let _ = std::fs::remove_file(account_path);
        }
        return Ok(read_remote_account_at(&path));
    }
    Err(Error::Unavailable)
}

/// Owned background `miao serve --remote-host` child process kept alive while
/// the top-right Remote Control switch is ON. Dropping it stops the host.
pub struct RemoteHostProcess {
    child: Child,
    log_path: Option<PathBuf>,
}

impl RemoteHostProcess {
    pub fn start(executable: &Path, config: &Path) -> Result<Self, String> {
        if !config.is_file() {
            return Err("Sign in with GitHub first.".into());
        }
        let mut command = Command::new(executable);
        command.args(["serve", "--remote-host"]).arg(config);
        // Finder/Dock launches on macOS start with `/` as CWD, while passing
        // `$HOME` fails `miao serve`'s guard against serving a directory that
        // encloses `~/.local/share/miao`. Pin the background host to a dedicated
        // writable subdirectory under mtty's own data directory instead.
        let workspace = remote_host_workspace_dir();
        if std::fs::create_dir_all(&workspace).is_ok() {
            command.arg("--workspace").arg(&workspace);
            command.current_dir(&workspace);
        }
        let log_path = config.parent().map(|dir| dir.join("remote-host.log"));
        let stderr = log_path
            .as_deref()
            .and_then(open_host_log)
            .map(Stdio::from)
            .unwrap_or_else(Stdio::null);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let child = command
            .spawn()
            .map_err(|error| format!("start remote control host: {error}"))?;
        Ok(Self { child, log_path })
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Return the last non-empty diagnostic line from `remote-host.log` if the
    /// background host exited unexpectedly.
    pub fn last_error(&self) -> Option<String> {
        let path = self.log_path.as_deref()?;
        let content = std::fs::read_to_string(path).ok()?;
        content
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.chars().take(240).collect())
    }
}

fn remote_host_workspace_dir() -> PathBuf {
    mtty_config::data_dir()
        .map(|dir| dir.join("remote-workspace"))
        .unwrap_or_else(|| std::env::temp_dir().join("mtty-remote-workspace"))
}

fn open_host_log(path: &Path) -> Option<std::fs::File> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).ok()
}

impl Drop for RemoteHostProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Project a Remote Access status payload; absent fields stay absent rather
/// than failing the whole summary.
pub fn parse_status(data: &Value) -> Option<AccountStatus> {
    Some(AccountStatus {
        enabled: data.get("enabled")?.as_bool()?,
        connected: data.get("connected")?.as_bool()?,
        host_id: text(data, "hostID"),
        runtime_id: text(data, "runtimeID"),
        host_public_key: text(data, "hostPublicKey"),
        hub_url: text(data, "hubURL"),
        account_id: text(data, "accountID"),
        session_ids: strings(data.get("sessionIDs")),
    })
}

/// Parse the invitation `invite` returns. A malformed reply has no usable
/// secret, so it is a whole-reply failure rather than a partial row.
pub fn parse_invitation(data: &Value) -> Option<Invitation> {
    if data.get("version")?.as_u64()? != 1 {
        return None;
    }
    Some(Invitation {
        pairing_id: data.get("pairingID")?.as_str()?.to_string(),
        secret: data.get("secret")?.as_str()?.to_string(),
        hub_url: data.get("hubURL")?.as_str()?.to_string(),
        host_id: data.get("hostID")?.as_str()?.to_string(),
        runtime_id: data.get("runtimeID")?.as_str()?.to_string(),
        host_public_key: data.get("hostPublicKey")?.as_str()?.to_string(),
        expires_at: data.get("expiresAt")?.as_i64()?,
    })
}

/// Parse `pending`. A row missing its pairing identity or candidate key is
/// skipped: one malformed entry must not hide the devices still waiting.
pub fn parse_pending(data: &Value) -> Vec<Candidate> {
    data.as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let candidate = row.get("candidate")?;
            Some(Candidate {
                pairing_id: row.get("pairingID")?.as_str()?.to_string(),
                public_key: candidate.get("publicKey")?.as_str()?.to_string(),
                label: candidate
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                permissions: strings(row.pointer("/policy/permissions")),
                project_ids: strings(row.pointer("/policy/projectIDs")),
                session_ids: strings(row.pointer("/policy/sessionIDs")),
                expires_at: row.get("expiresAt")?.as_i64()?,
            })
        })
        .collect()
}

/// Parse `devices`. Revoked grants stay in the reply, so callers can decide
/// whether to show history; the connection window filters them out.
pub fn parse_devices(data: &Value) -> Vec<Grant> {
    data.as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some(Grant {
                id: row.get("id")?.as_str()?.to_string(),
                version: row.get("version")?.as_u64()?,
                public_key: row.get("publicKey")?.as_str()?.to_string(),
                label: row
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                permissions: strings(row.get("permissions")),
                project_ids: strings(row.get("projectIDs")),
                session_ids: strings(row.get("sessionIDs")),
                created_at: row.get("createdAt")?.as_i64()?,
                expires_at: row.get("expiresAt")?.as_i64()?,
                revoked_at: row.get("revokedAt").and_then(Value::as_i64),
            })
        })
        .collect()
}

fn miao_config_dir() -> Option<PathBuf> {
    miao_config_dir_with(|key| std::env::var_os(key))
}

fn miao_config_dir_with(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    if let Some(dir) = env("MIAO_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let home = env("HOME").or_else(|| env("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".config").join("miao"))
}

fn miao_account_token_path() -> Option<PathBuf> {
    remote_host_config_path().and_then(|p| p.parent().map(|dir| dir.join("miao-account.json")))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WalletAuth {
    auth_header: String,
    hub_url: String,
    wallet_origin: &'static str,
    device_name: Option<String>,
    from_remote_host: bool,
}

fn read_wallet_auth() -> Option<WalletAuth> {
    let remote_path = remote_host_config_path();
    let account_path = miao_account_token_path();
    read_wallet_auth_at(remote_path.as_deref(), account_path.as_deref())
}

fn read_wallet_auth_at(
    remote_host_path: Option<&Path>,
    miao_account_path: Option<&Path>,
) -> Option<WalletAuth> {
    // 1. Prefer unified `remote-host.json` (`miao remote login --hub ...`).
    // When signed into a non-wallet hub (e.g. `https://hub.mtty.dev`), return
    // `None` instead of falling back to a stale `miao-account.json`.
    if let Some(path) = remote_host_path {
        if let Ok(raw) = std::fs::read_to_string(path) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                let hub_url = text(&parsed, "hubURL").unwrap_or_default();
                let token = text(&parsed, "hostToken").unwrap_or_default();
                let host_name = text(&parsed, "name");
                if !token.is_empty() && !hub_url.is_empty() {
                    let origin = wallet_origin_for_hub(&hub_url)?;
                    return Some(WalletAuth {
                        auth_header: format!("Host {token}"),
                        hub_url,
                        wallet_origin: origin,
                        device_name: host_name,
                        from_remote_host: true,
                    });
                }
            }
        }
    }
    // 2. Fallback to MiaoDesktop's `miao-account.json` Bearer session token
    // only when `remote-host.json` is absent or signed out.
    if let Some(path) = miao_account_path {
        if let Ok(raw) = std::fs::read_to_string(path) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                let hub_url = text(&parsed, "hubURL").unwrap_or_else(|| HUB_CN.to_string());
                let token = text(&parsed, "accessToken")
                    .or_else(|| text(&parsed, "token"))
                    .unwrap_or_default();
                if !token.is_empty() {
                    if let Some(origin) = wallet_origin_for_hub(&hub_url) {
                        return Some(WalletAuth {
                            auth_header: format!("Bearer {token}"),
                            hub_url,
                            wallet_origin: origin,
                            device_name: None,
                            from_remote_host: false,
                        });
                    }
                }
            }
        }
    }
    None
}

fn curl_config_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], "")
}

struct ParsedWalletPayload {
    snapshot: MiaoWalletSnapshot,
    base_url: Option<String>,
    api_type: Option<String>,
    api_key: Option<String>,
}

fn parse_wallet_response(payload: &Value, hub_url: &str) -> Result<ParsedWalletPayload, String> {
    if payload.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = text(payload, "error")
            .or_else(|| text(payload, "message"))
            .unwrap_or_else(|| "wallet sync failed".into());
        return Err(msg);
    }
    let Some(wallet) = payload.get("wallet").filter(|v| v.is_object()) else {
        return Err("invalid wallet payload from miao.biz".into());
    };
    let provider_id = text(payload, "providerId")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "miao-cn".into());
    let base_url = text(payload, "baseUrl").filter(|s| !s.is_empty());
    let api_type = text(payload, "apiType").filter(|s| !s.is_empty());
    let api_key = text(payload, "apiKey").filter(|s| !s.is_empty());
    let models = strings(payload.get("models"));
    let topup_url = text(payload, "topupUrl")
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .unwrap_or_else(|| MIAO_BIZ_TOPUP_URL.into());

    let user_name = text(wallet, "userName").filter(|s| !s.is_empty());
    let currency = text(wallet, "currency")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "CNY".into());
    let used = wallet
        .get("used")
        .and_then(json_number_to_f64)
        .unwrap_or(0.0);
    let limit = wallet.get("limit").and_then(json_number_to_f64);

    Ok(ParsedWalletPayload {
        snapshot: MiaoWalletSnapshot {
            user_name,
            hub_url: hub_url.to_string(),
            provider_id,
            currency,
            used,
            limit,
            models,
            topup_url,
            provider_synced: false,
        },
        base_url,
        api_type,
        api_key,
    })
}

fn json_number_to_f64(value: &Value) -> Option<f64> {
    if let Some(n) = value.as_f64() {
        return Some(n);
    }
    value.as_str().and_then(|s| s.trim().parse::<f64>().ok())
}

/// Merge a managed provider entry into `<config_dir>/miao.json` while preserving
/// every other user setting intact.
pub fn merge_miao_provider_config(
    config_dir: &Path,
    provider_id: &str,
    base_url: Option<&str>,
    api_type: Option<&str>,
    models: &[String],
) -> Result<(), String> {
    std::fs::create_dir_all(config_dir)
        .map_err(|e| format!("create {}: {e}", config_dir.display()))?;
    let json_path = config_dir.join("miao.json");
    let mut root = if json_path.is_file() {
        let raw = std::fs::read_to_string(&json_path)
            .map_err(|e| format!("read {}: {e}", json_path.display()))?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str::<Value>(trimmed)
                .map_err(|e| format!("parse {}: {e}", json_path.display()))?
        }
    } else {
        serde_json::json!({})
    };
    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| "miao.json root must be an object".to_string())?;
    let providers = root_obj
        .entry("providers")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !providers.is_object() {
        *providers = Value::Object(serde_json::Map::new());
    }
    let providers_obj = providers
        .as_object_mut()
        .ok_or_else(|| "invalid providers object".to_string())?;
    let entry = providers_obj
        .entry(provider_id.to_string())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(serde_json::Map::new());
    }
    let entry_obj = entry
        .as_object_mut()
        .ok_or_else(|| "invalid provider entry".to_string())?;

    if let Some(url) = base_url.map(str::trim).filter(|s| !s.is_empty()) {
        let kind = match api_type.map(str::trim) {
            Some("anthropic") => "anthropic",
            _ => "openai",
        };
        let api = entry_obj
            .entry("api")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !api.is_object() {
            *api = Value::Object(serde_json::Map::new());
        }
        if let Some(api_obj) = api.as_object_mut() {
            api_obj.insert("type".into(), Value::String(kind.into()));
            api_obj.insert("url".into(), Value::String(url.into()));
        }
    }
    if !models.is_empty() {
        let mut model_map = match entry_obj.get("models") {
            Some(Value::Object(existing)) => existing.clone(),
            _ => serde_json::Map::new(),
        };
        for model in models {
            let trimmed = model.trim();
            if !trimmed.is_empty() {
                model_map
                    .entry(trimmed.to_string())
                    .or_insert_with(|| Value::Object(serde_json::Map::new()));
            }
        }
        entry_obj.insert("models".into(), Value::Object(model_map));
    }
    let formatted =
        serde_json::to_string_pretty(&root).map_err(|e| format!("serialize miao.json: {e}"))?;
    std::fs::write(&json_path, format!("{formatted}\n"))
        .map_err(|e| format!("write {}: {e}", json_path.display()))
}

/// Non-secret summary of a provider configured in `<config_dir>/miao.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfiguredProvider {
    pub id: String,
    pub api_type: String,
    pub url: String,
    pub models: Vec<String>,
}

/// Read configured providers from `<config_dir>/miao.json` (non-secret).
pub fn list_configured_providers() -> Vec<ConfiguredProvider> {
    let Some(dir) = miao_config_dir() else {
        return Vec::new();
    };
    list_configured_providers_in(&dir)
}

pub fn list_configured_providers_in(config_dir: &Path) -> Vec<ConfiguredProvider> {
    let path = config_dir.join("miao.json");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<Value>(raw.trim()) else {
        return Vec::new();
    };
    let Some(providers) = root.get("providers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (id, entry) in providers {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let api = obj.get("api");
        let api_type = api
            .and_then(|v| text(v, "type"))
            .unwrap_or_else(|| "openai".into());
        let url = api.and_then(|v| text(v, "url")).unwrap_or_default();
        let models = match obj.get("models") {
            Some(Value::Object(map)) => map.keys().cloned().collect(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        };
        out.push(ConfiguredProvider {
            id: id.clone(),
            api_type,
            url,
            models,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Save a custom OpenAI/Anthropic-compatible API provider into `<config_dir>/miao.json`
/// and store its API key into `miao` CLI's credential database without logging secrets.
pub fn save_custom_provider(
    miao_executable: Option<&Path>,
    provider_id: &str,
    api_type: &str,
    base_url: &str,
    models: &[String],
    api_key: &str,
) -> Result<String, String> {
    let id = provider_id.trim();
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("Provider ID must use letters, digits, '-' or '_' (max 64 chars)".into());
    }
    let url = base_url.trim();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("Base URL must start with https:// or http://".into());
    }
    let clean_models: Vec<String> = models
        .iter()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .collect();
    if clean_models.is_empty() {
        return Err("Please enter at least one model ID".into());
    }
    let key = api_key.trim();
    if key.is_empty() {
        return Err("Please enter an API key".into());
    }
    let config_dir =
        miao_config_dir().ok_or_else(|| "unable to resolve miao config directory".to_string())?;
    merge_miao_provider_config(&config_dir, id, Some(url), Some(api_type), &clean_models)?;
    let Some(exe) = miao_executable else {
        return Err(
            "Saved provider to miao.json, but `miao` CLI was not found to store the API key".into(),
        );
    };
    if !store_managed_api_key(exe, id, key) {
        return Err(
            "Saved provider to miao.json, but `miao auth login` failed to store the API key".into(),
        );
    }
    Ok(format!("{id} ({} models)", clean_models.len()))
}

/// Backfill `accountName` into `remote-host.json` when missing so title-bar chips
/// show the real username instead of falling back to a 12-char account ID.
pub fn backfill_remote_account_name(name: &str) {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return;
    }
    let Some(path) = remote_host_config_path() else {
        return;
    };
    backfill_remote_account_name_at(&path, trimmed);
}

fn backfill_remote_account_name_at(path: &Path, name: &str) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(mut value) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    let has_name = obj
        .get("accountName")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if has_name {
        return;
    }
    obj.insert("accountName".into(), Value::String(name.to_string()));
    if let Ok(formatted) = serde_json::to_string_pretty(&value) {
        let _ = std::fs::write(path, format!("{formatted}\n"));
    }
}

fn store_managed_api_key(executable: &Path, provider_id: &str, api_key: &str) -> bool {
    // Prefer `--stdin` so the secret never appears in process arguments (`ps` / `/proc/<pid>/cmdline`).
    let mut cmd = Command::new(executable);
    cmd.args(["auth", "login", provider_id, "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    if let Ok(mut child) = cmd.spawn() {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(api_key.as_bytes());
            let _ = stdin.write_all(b"\n");
        }
        if let Ok(output) = child.wait_with_output() {
            if output.status.success() {
                return true;
            }
        }
    }
    false
}

/// Fetch live `miao.biz` wallet balance and auto-sync the managed `miao-cn`
/// provider into `miao` CLI so signed-in users need zero API key setup.
/// Returns `Ok(None)` when the active account is not on `miao.biz`.
pub fn sync_miao_biz_wallet(
    miao_executable: Option<&Path>,
) -> Result<Option<MiaoWalletSnapshot>, String> {
    sync_miao_biz_wallet_inner(miao_executable, true)
}

/// Lightweight live balance fetch for periodic / window-focus refreshes.
/// Reads the latest balance from `miao.biz` without rewriting `miao.json` or
/// spawning `miao` CLI subprocesses on every poll.
pub fn fetch_miao_biz_wallet_balance() -> Result<Option<MiaoWalletSnapshot>, String> {
    sync_miao_biz_wallet_inner(None, false)
}

fn sync_miao_biz_wallet_inner(
    miao_executable: Option<&Path>,
    sync_provider: bool,
) -> Result<Option<MiaoWalletSnapshot>, String> {
    let Some(auth) = read_wallet_auth() else {
        return Ok(None);
    };
    let endpoint = format!("{}/portal/api/client-key", auth.wallet_origin);
    let body = serde_json::json!({
        "deviceName": auth.device_name.unwrap_or_else(|| "mtty".into()),
    })
    .to_string();

    // Pass Authorization header via curl `--config -` on stdin so credentials
    // never appear in process arguments.
    let curl_cfg = format!(
        "header = \"Authorization: {}\"\nheader = \"Content-Type: application/json\"\nheader = \"Accept: application/json\"\n",
        curl_config_escape(&auth.auth_header)
    );
    let mut cmd = mtty_platform::background_command("curl");
    cmd.args([
        "--silent",
        "--show-error",
        "--max-time",
        "15",
        "--request",
        "POST",
        "--config",
        "-",
        "--data-raw",
        &body,
        &endpoint,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(curl_cfg.as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("wait curl: {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let msg = err
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("failed to reach miao.biz")
            .trim();
        return Err(msg.to_string());
    }
    let payload: Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| "invalid wallet response from miao.biz".to_string())?;
    let mut parsed = parse_wallet_response(&payload, &auth.hub_url)?;

    if sync_provider {
        let mut config_ok = false;
        if let Some(cfg_dir) = miao_config_dir() {
            config_ok = merge_miao_provider_config(
                &cfg_dir,
                &parsed.snapshot.provider_id,
                parsed.base_url.as_deref(),
                parsed.api_type.as_deref(),
                &parsed.snapshot.models,
            )
            .is_ok();
        }
        let key_ok = match (miao_executable, parsed.api_key.as_deref()) {
            (Some(exe), Some(key)) => store_managed_api_key(exe, &parsed.snapshot.provider_id, key),
            _ => false,
        };
        if auth.from_remote_host {
            if let Some(name) = parsed.snapshot.user_name.as_deref() {
                backfill_remote_account_name(name);
            }
        }
        parsed.snapshot.provider_synced = config_ok && key_ok;
    }
    Ok(Some(parsed.snapshot))
}

fn text(data: &Value, key: &str) -> Option<String> {
    data.get(key).and_then(Value::as_str).map(str::to_string)
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_cannot_retarget_a_bound_request_or_forward_unknown_errors() {
        let request = Request {
            storage: None,
            runtime_id: Some("observed-runtime".into()),
            operation: Operation::Pending,
        };
        assert!(matches!(
            decode(
                br#"{"version":1,"ok":true,"runtimeID":"other-runtime","data":[]}"#,
                &request,
                Error::Unavailable
            ),
            Err(Error::RuntimeChanged)
        ));
        assert!(matches!(
            decode(
                br#"{"version":1,"ok":false,"error":"private-provider-body"}"#,
                &request,
                Error::Unavailable
            ),
            Err(Error::Unconfirmed)
        ));
        assert!(matches!(
            decode(
                br#"{"version":1,"ok":true,"runtimeID":"observed-runtime","credential":"secret"}"#,
                &request,
                Error::Unavailable
            ),
            Err(Error::Unavailable)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn private_pipe_closes_stdin_and_reaps_a_timed_out_writer() {
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!("mtty-control-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let executable = directory.join("fixture");
        std::fs::write(&executable, "#!/bin/sh\n[ \"$1 $2\" = 'runtime access' ] || exit 1\ncat >/dev/null\nprintf '%s' '{\"version\":1,\"ok\":true,\"runtimeID\":\"observed-runtime\",\"data\":[]}'\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let request = Request {
            storage: None,
            runtime_id: Some("observed-runtime".into()),
            operation: Operation::Pending,
        };
        assert!(call_with_deadline(
            &executable,
            &request,
            &AtomicBool::new(false),
            Duration::from_secs(2)
        )
        .is_ok());
        // This child does not read stdin; an oversized request below the wire
        // limit blocks its pipe writer on platforms with small pipe buffers.
        std::fs::write(&executable, "#!/bin/sh\nexec sleep 30\n").unwrap();
        let request = Request {
            storage: None,
            runtime_id: Some("observed-runtime".into()),
            operation: Operation::Setup {
                hub_url: "https://relay.example.invalid".into(),
                email: "owner@example.invalid".into(),
                password: "x".repeat(60_000),
                name: "host".into(),
            },
        };
        let started = Instant::now();
        assert!(matches!(
            call_with_deadline(
                &executable,
                &request,
                &AtomicBool::new(false),
                Duration::from_millis(50)
            ),
            Err(Error::Unconfirmed)
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn only_owned_pane_context_reaches_the_bridge() {
        let owned = serde_json::json!({
            "runtime_context": { "kind": "owned", "runtimeID": "runtime-1", "storage": "storage.db" }
        });
        assert_eq!(
            owned_runtime_context(&owned),
            Some(("runtime-1".into(), "storage.db".into()))
        );
        let attached = serde_json::json!({ "runtime_context": { "kind": "attached" } });
        assert_eq!(owned_runtime_context(&attached), None);
        assert_eq!(owned_runtime_context(&serde_json::json!({})), None);
        let malformed =
            serde_json::json!({ "runtime_context": { "kind": "owned", "runtimeID": "runtime-1" } });
        assert_eq!(owned_runtime_context(&malformed), None);
    }

    #[test]
    fn an_invitation_round_trips_through_the_scan_uri() {
        let invitation = parse_invitation(&serde_json::json!({
            "version": 1,
            "pairingID": "pair-one",
            "secret": "a".repeat(64),
            "hubURL": "https://hub.example.invalid",
            "hostID": "host-one",
            "runtimeID": "runtime-one",
            "hostPublicKey": "k".repeat(87),
            "expiresAt": 1_800_000_000_000_i64
        }))
        .expect("a complete invitation");
        let uri = invitation.uri();
        let encoded = uri
            .strip_prefix("miao://pair#")
            .expect("native pairing URI");
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded)
            .expect("base64url payload");
        let decoded: Value = serde_json::from_slice(&bytes).expect("JSON payload");
        assert_eq!(decoded["version"], 1);
        assert_eq!(decoded["pairingID"], "pair-one");
        assert_eq!(decoded["hostID"], "host-one");
        assert_eq!(decoded["runtimeID"], "runtime-one");
        assert_eq!(decoded["expiresAt"], 1_800_000_000_000_i64);
        assert_eq!(decoded["secret"].as_str().unwrap().len(), 64);
    }

    #[test]
    fn pending_skips_rows_without_the_identity_or_candidate_key() {
        let pending = parse_pending(&serde_json::json!([
            {
                "pairingID": "pair-one",
                "candidate": { "publicKey": "key-one", "label": "iPhone", "clientChallenge": "c" },
                "policy": {
                    "permissions": ["read", "prompt"],
                    "projectIDs": [],
                    "sessionIDs": ["ses_1"],
                    "expiresAt": 2_000_000_000_000_i64
                },
                "expiresAt": 1_800_000_000_000_i64
            },
            { "pairingID": "missing-candidate" },
            { "candidate": { "publicKey": "key-two" }, "expiresAt": 1 }
        ]));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].pairing_id, "pair-one");
        assert_eq!(pending[0].public_key, "key-one");
        assert_eq!(pending[0].label, "iPhone");
        assert_eq!(pending[0].permissions, ["read", "prompt"]);
        assert_eq!(pending[0].session_ids, ["ses_1"]);
    }

    #[test]
    fn devices_keep_the_observed_version_and_revocation_state() {
        let devices = parse_devices(&serde_json::json!([
            {
                "id": "grant-one",
                "version": 2,
                "publicKey": "key-one",
                "label": "iPhone",
                "permissions": ["read"],
                "projectIDs": ["prj_1"],
                "sessionIDs": [],
                "createdAt": 1,
                "expiresAt": 2,
                "revokedAt": null
            },
            {
                "id": "grant-two",
                "version": 3,
                "publicKey": "key-two",
                "label": "iPad",
                "permissions": ["prompt"],
                "projectIDs": [],
                "sessionIDs": ["ses_1"],
                "createdAt": 1,
                "expiresAt": 2,
                "revokedAt": 9
            }
        ]));
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].version, 2);
        assert_eq!(devices[0].revoked_at, None);
        assert_eq!(devices[1].revoked_at, Some(9));
        assert_eq!(devices[1].session_ids, ["ses_1"]);
    }

    #[test]
    fn status_summary_keeps_absent_fields_absent() {
        let status = parse_status(&serde_json::json!({
            "enabled": true, "connected": true, "hubURL": "https://hub.example.invalid", "accountID": "acct-1"
        }))
        .unwrap();
        assert!(status.enabled && status.connected);
        assert_eq!(
            status.hub_url.as_deref(),
            Some("https://hub.example.invalid")
        );
        assert_eq!(status.account_id.as_deref(), Some("acct-1"));
        let partial =
            parse_status(&serde_json::json!({ "enabled": false, "connected": false })).unwrap();
        assert_eq!(partial.hub_url, None);
        assert_eq!(partial.account_id, None);
        assert_eq!(parse_status(&serde_json::json!({ "enabled": true })), None);
    }

    #[test]
    fn remote_account_reads_non_secret_fields_and_requires_host_token() {
        let dir = std::env::temp_dir().join(format!("mtty-rc-acct-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("remote-host.json");
        assert!(!read_remote_account_at(&path).signed_in);
        std::fs::write(
            &path,
            r#"{"hubURL":"https://hub.mtty.dev","hostToken":"tok_123","accountID":"acct_1","name":"Workstation"}"#,
        )
        .unwrap();
        let account = read_remote_account_at(&path);
        assert!(account.signed_in);
        assert_eq!(account.hub_url.as_deref(), Some("https://hub.mtty.dev"));
        assert_eq!(account.account_id.as_deref(), Some("acct_1"));
        assert_eq!(account.name.as_deref(), Some("Workstation"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wallet_origin_detects_miao_biz_and_skips_global() {
        assert_eq!(
            wallet_origin_for_hub("https://hub.miao.biz"),
            Some(MIAO_BIZ_WALLET_ORIGIN)
        );
        assert_eq!(
            wallet_origin_for_hub("https://MIAO.BIZ/hub"),
            Some(MIAO_BIZ_WALLET_ORIGIN)
        );
        assert_eq!(wallet_origin_for_hub("https://hub.mtty.dev"), None);
    }

    #[test]
    fn parse_wallet_response_handles_zero_prepaid_limit_and_remaining() {
        let payload = serde_json::json!({
            "ok": true,
            "providerId": "miao-cn",
            "baseUrl": "https://miao.biz/v1",
            "apiType": "openai",
            "apiKey": "sk-test-123",
            "models": ["deepseek-v3.2", "glm-5"],
            "topupUrl": "https://miao.biz/zh/account/topup/",
            "wallet": {
                "userName": "alice",
                "currency": "CNY",
                "used": 0.0,
                "limit": 0.0
            }
        });
        let parsed = parse_wallet_response(&payload, HUB_CN).unwrap();
        assert_eq!(parsed.snapshot.provider_id, "miao-cn");
        assert_eq!(parsed.snapshot.limit, Some(0.0));
        assert_eq!(parsed.snapshot.remaining(), Some(0.0));
        assert_eq!(parsed.snapshot.compact_balance(), "\u{00a5}0.00");
        assert_eq!(parsed.snapshot.models.len(), 2);

        let funded = serde_json::json!({
            "ok": true,
            "wallet": { "currency": "CNY", "used": 2.35, "limit": 20.0 }
        });
        let parsed_funded = parse_wallet_response(&funded, HUB_CN).unwrap();
        assert_eq!(parsed_funded.snapshot.compact_balance(), "\u{00a5}17.65");
    }

    #[test]
    fn parse_wallet_response_rejects_errors_and_missing_wallet_object() {
        assert!(
            parse_wallet_response(&serde_json::json!({"error": "unauthorized"}), HUB_CN).is_err()
        );
        assert!(parse_wallet_response(
            &serde_json::json!({"ok": false, "error": "expired"}),
            HUB_CN
        )
        .is_err());
        assert!(parse_wallet_response(&serde_json::json!({"ok": true}), HUB_CN).is_err());
        assert!(
            parse_wallet_response(&serde_json::json!({"ok": true, "wallet": null}), HUB_CN)
                .is_err()
        );
        assert!(
            parse_wallet_response(&serde_json::json!({"wallet": {"used": 0}}), HUB_CN).is_err()
        );
    }

    #[test]
    fn read_wallet_auth_does_not_fallback_when_signed_into_mtty_dev() {
        let dir = std::env::temp_dir().join(format!("mtty-wallet-iso-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let remote = dir.join("remote-host.json");
        let account = dir.join("miao-account.json");

        std::fs::write(
            &account,
            r#"{"hubURL":"https://hub.miao.biz","accessToken":"bearer_cn"}"#,
        )
        .unwrap();

        // When signed into hub.mtty.dev, wallet auth must return None even if
        // a stale miao-account.json exists.
        std::fs::write(
            &remote,
            r#"{"hubURL":"https://hub.mtty.dev","hostToken":"tok_global","name":"GlobalHost"}"#,
        )
        .unwrap();
        assert_eq!(read_wallet_auth_at(Some(&remote), Some(&account)), None);

        // When signed into hub.miao.biz, wallet auth uses remote-host.json.
        std::fs::write(
            &remote,
            r#"{"hubURL":"https://hub.miao.biz","hostToken":"tok_cn","name":"CNHost"}"#,
        )
        .unwrap();
        let cn = read_wallet_auth_at(Some(&remote), Some(&account)).unwrap();
        assert_eq!(cn.auth_header, "Host tok_cn");
        assert!(cn.from_remote_host);

        // When remote-host.json is absent, fallback to miao-account.json is allowed
        // with from_remote_host = false.
        std::fs::remove_file(&remote).unwrap();
        let fallback = read_wallet_auth_at(Some(&remote), Some(&account)).unwrap();
        assert_eq!(fallback.auth_header, "Bearer bearer_cn");
        assert!(!fallback.from_remote_host);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_miao_provider_config_preserves_existing_keys() {
        let dir = std::env::temp_dir().join(format!("mtty-miao-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("miao.json"), r#"{"model":"deepseek-v3.2"}"#).unwrap();

        merge_miao_provider_config(
            &dir,
            "miao-cn",
            Some("https://miao.biz/v1"),
            Some("openai"),
            &["deepseek-v3.2".into(), "glm-5".into()],
        )
        .unwrap();

        let raw = std::fs::read_to_string(dir.join("miao.json")).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["model"], "deepseek-v3.2");
        assert_eq!(parsed["providers"]["miao-cn"]["api"]["type"], "openai");
        assert_eq!(
            parsed["providers"]["miao-cn"]["api"]["url"],
            "https://miao.biz/v1"
        );
        assert_eq!(
            parsed["providers"]["miao-cn"]["models"],
            serde_json::json!({"deepseek-v3.2": {}, "glm-5": {}})
        );
        std::fs::write(
            dir.join("miao.json"),
            r#"{"providers":{"miao-cn":{"models":["legacy-a"]}}}"#,
        )
        .unwrap();
        merge_miao_provider_config(
            &dir,
            "miao-cn",
            Some("https://miao.biz/v1"),
            Some("openai"),
            &["deepseek-v4-pro".into()],
        )
        .unwrap();
        let migrated: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("miao.json")).unwrap()).unwrap();
        assert_eq!(
            migrated["providers"]["miao-cn"]["models"],
            serde_json::json!({"deepseek-v4-pro": {}})
        );
        let listed = list_configured_providers_in(&dir);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "miao-cn");
        assert_eq!(listed[0].models, vec!["deepseek-v4-pro"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_host_workspace_dir_does_not_enclose_miao_state() {
        let workspace = remote_host_workspace_dir();
        assert_eq!(
            workspace.file_name().and_then(|n| n.to_str()),
            Some("remote-workspace")
        );
        if let Some(home) = mtty_config::home_dir() {
            assert_ne!(workspace, home);
            let miao_state = home.join(".local").join("share").join("miao");
            assert!(
                !miao_state.starts_with(&workspace),
                "remote workspace {} must not enclose {}",
                workspace.display(),
                miao_state.display()
            );
        }
    }
}
