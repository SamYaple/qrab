//! Local accounts, HTTP Basic and revocable Redfish session authentication.
//! A read-only account file names each account's role and an Argon2id hash
//! of its password; there are no static tokens or plaintext stored
//! passwords. Password checks are bounded in concurrency, and failed ones in
//! rate for each name.
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use axum::http::{HeaderMap, header};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Semaphore;

/// The current time in Unix seconds.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Admin,
}

impl Role {
    /// The predefined Redfish role (`AccountService/Roles`) with this role's
    /// privileges, as a session's `Roles` names it.
    ///
    /// ```
    /// use qrab_redfish::auth::Role;
    /// assert_eq!(Role::Admin.redfish_role(), "Administrator");
    /// assert_eq!(Role::Viewer.redfish_role(), "ReadOnly");
    /// ```
    pub fn redfish_role(self) -> &'static str {
        match self {
            Self::Viewer => "ReadOnly",
            Self::Admin => "Administrator",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Principal {
    pub subject: String,
    pub role: Role,
    /// Unix seconds; live streams end here, except that one opened with a
    /// session lasts as long as the session ([`Authenticator::stream_expiry`]).
    pub expires: u64,
    /// Resource identifier only; never a session token.
    pub session_id: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Rejection {
    /// Missing, malformed, unverifiable or expired credentials: 401.
    Unauthenticated,
    /// Valid credentials that grant no role: 403.
    Forbidden,
    /// A password not checked, because its name has spent its budget of
    /// failed checks, too many checks are waiting, or no check slot came
    /// free in time: 503 with `Retry-After` after this long, and no
    /// challenge.
    Throttled(Duration),
}

pub struct Authenticator {
    pub(crate) sessions: crate::sessions::Store,
    local_accounts: Vec<LocalAccount>,
    password_permits: Arc<Semaphore>,
    password_queue: Semaphore,
    attempts: Mutex<Attempts>,
    public_discovery: bool,
}

/// No credentials: every request is refused until accounts are added.
impl Default for Authenticator {
    fn default() -> Self {
        Self {
            sessions: Default::default(),
            local_accounts: Vec::new(),
            password_permits: Arc::new(Semaphore::new(PASSWORD_SLOTS)),
            password_queue: Semaphore::new(PASSWORD_QUEUE),
            attempts: Mutex::new(Attempts::default()),
            public_discovery: false,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountFile {
    accounts: Vec<LocalAccount>,
}

// Intentionally not Debug: PHC values never leave this module.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalAccount {
    username: String,
    password_hash: String,
    role: Role,
}

/// The Argon2 checks that run at once: the bound on their memory and CPU.
const PASSWORD_SLOTS: usize = 2;
/// How long a password check waits for one of the [`PASSWORD_SLOTS`].
const SLOT_WAIT: Duration = Duration::from_secs(2);
/// The password checks admitted at once, running or waiting for a slot.
/// Others are refused at once, so waiting checks never hold every request
/// that Redfish admits.
const PASSWORD_QUEUE: usize = 8;
/// The most names whose budgets are tracked at once. A budget that has
/// refilled needs no entry, and the check slots bound how fast budgets are
/// spent, so a flood of names cannot fill this.
const ATTEMPT_NAMES: usize = 256;

/// Each name's budget of failed password checks. Unknown names have budgets
/// like known ones, so wrong passwords for one name leave the others alone
/// and a budget tells nothing about whether its name exists.
#[derive(Default)]
struct Attempts {
    budgets: HashMap<String, Budget>,
    policy: Policy,
}

#[derive(Clone, Copy)]
struct Policy {
    /// The failed checks a name may spend at once.
    burst: f64,
    /// The checks a name regains each second.
    rate: f64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            burst: 16.0,
            rate: 4.0,
        }
    }
}

#[derive(Clone, Copy)]
struct Budget {
    available: f64,
    updated: Instant,
}

impl Policy {
    fn level(self, budget: &Budget, now: Instant) -> f64 {
        (budget.available + now.duration_since(budget.updated).as_secs_f64() * self.rate)
            .min(self.burst)
    }

    /// How long until a budget at `level` holds one check.
    fn wait(self, level: f64) -> Duration {
        Duration::try_from_secs_f64((1.0 - level) / self.rate).unwrap_or(Duration::MAX)
    }
}

impl Attempts {
    /// Take one check from `name`'s budget, or tell how long until it has
    /// one.
    fn reserve(&mut self, name: &str, now: Instant) -> Result<(), Duration> {
        let policy = self.policy;
        if !self.budgets.contains_key(name) && self.budgets.len() >= ATTEMPT_NAMES {
            self.budgets
                .retain(|_, budget| policy.level(budget, now) < policy.burst);
            if self.budgets.len() >= ATTEMPT_NAMES {
                return Err(policy.wait(0.0));
            }
        }
        let budget = self.budgets.entry(name.to_owned()).or_insert(Budget {
            available: policy.burst,
            updated: now,
        });
        let available = policy.level(budget, now);
        if available < 1.0 {
            return Err(policy.wait(available));
        }
        *budget = Budget {
            available: available - 1.0,
            updated: now,
        };
        Ok(())
    }

    /// Give back a check that [`Self::reserve`] took: its password was right,
    /// or it was never checked.
    fn refund(&mut self, name: &str, now: Instant) {
        let policy = self.policy;
        if let Some(budget) = self.budgets.get_mut(name) {
            *budget = Budget {
                available: (policy.level(budget, now) + 1.0).min(policy.burst),
                updated: now,
            };
        }
    }
}

/// The most local accounts an account file may hold.
pub const MAX_ACCOUNTS: usize = 16;

/// An account file with the one account `username`, whose password Argon2id
/// hashes under the parameters the file's reader requires.
///
/// ```
/// use qrab_redfish::auth::{Role, account_file};
/// let file = account_file("operator", Role::Admin, "correct horse battery staple").unwrap();
/// let value: serde_json::Value = serde_json::from_str(&file).unwrap();
/// assert_eq!(value["accounts"][0]["username"], "operator");
/// assert_eq!(value["accounts"][0]["role"], "admin");
/// assert!(value["accounts"][0]["password_hash"].as_str().unwrap().starts_with("$argon2id$v=19$"));
/// assert!(!file.contains("correct horse"));
/// // Names are short ASCII words, and passwords are not empty.
/// assert!(account_file("local:operator", Role::Admin, "secret").is_err());
/// assert!(account_file("operator", Role::Viewer, "").is_err());
/// ```
pub fn account_file(username: &str, role: Role, password: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        valid_username(username),
        "account names are 1 to 64 ASCII letters, digits, '_', '-' or '.'"
    );
    anyhow::ensure!(
        !password.is_empty() && password.len() <= MAX_PASSWORD_BYTES,
        "passwords are 1 to {MAX_PASSWORD_BYTES} bytes"
    );
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|_| anyhow::anyhow!("no randomness for the salt"))?;
    let salt = SaltString::encode_b64(&salt).map_err(|e| anyhow::anyhow!("{e}"))?;
    let password_hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .to_string();
    let file = AccountFile {
        accounts: vec![LocalAccount {
            username: username.to_owned(),
            password_hash,
            role,
        }],
    };
    Ok(serde_json::to_string_pretty(&file)? + "\n")
}

/// Passwords longer than this are refused before any hashing.
const MAX_PASSWORD_BYTES: usize = 1024;

impl Authenticator {
    /// The local accounts and the discovery setting of `config`.
    pub fn from_config(config: &crate::config::Config) -> anyhow::Result<Self> {
        let auth = Self::default().with_public_discovery(config.public_discovery);
        match &config.local_accounts_file {
            Some(path) => auth.with_local_accounts(path),
            None => Ok(auth),
        }
    }
    pub fn with_public_discovery(mut self, enabled: bool) -> Self {
        self.public_discovery = enabled;
        self
    }
    pub fn public_discovery(&self) -> bool {
        self.public_discovery
    }
    /// End sessions after `idle` without use, and local accounts' sessions
    /// `lifetime` after they begin, instead of after 10 minutes and a day.
    pub fn with_session_timeouts(mut self, idle: Duration, lifetime: Duration) -> Self {
        self.sessions = crate::sessions::Store::with_timeouts(idle, lifetime);
        self
    }
    pub fn basic_enabled(&self) -> bool {
        !self.local_accounts.is_empty()
    }

    /// Load a read-only account file. New credentials require a restart,
    /// which also invalidates every existing in-memory session.
    pub fn with_local_accounts(mut self, path: &Path) -> anyhow::Result<Self> {
        use anyhow::{Context, ensure};
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .context("open Redfish local accounts")?
            .take(65537)
            .read_to_end(&mut bytes)
            .context("read Redfish local accounts")?;
        ensure!(bytes.len() <= 65536, "Redfish account file exceeds 64 KiB");
        let parsed: AccountFile = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid Redfish local account file"))?;
        ensure!(
            !parsed.accounts.is_empty() && parsed.accounts.len() <= MAX_ACCOUNTS,
            "Redfish account file requires 1..{MAX_ACCOUNTS} accounts"
        );
        let mut names = HashSet::new();
        for account in &parsed.accounts {
            ensure!(
                valid_username(&account.username) && names.insert(account.username.clone()),
                "invalid or duplicate Redfish local username"
            );
            ensure!(
                valid_hash(&account.password_hash),
                "invalid or unsupported Redfish Argon2id hash policy"
            );
        }
        self.local_accounts = parsed.accounts;
        Ok(self)
    }

    /// All credential paths share unambiguous header parsing. Never fall back
    /// to another credential when a supplied credential fails verification.
    pub async fn authenticate_headers(&self, headers: &HeaderMap) -> Result<Principal, Rejection> {
        let authorization = unique_header(headers, header::AUTHORIZATION.as_str())?;
        let session = unique_header(headers, "x-auth-token")?;
        match (authorization, session) {
            (Some(_), Some(_)) | (None, None) => Err(Rejection::Unauthenticated),
            (None, Some(token)) => self.sessions.authenticate(token),
            (Some(value), None) => {
                let (scheme, _) = value.split_once(' ').ok_or(Rejection::Unauthenticated)?;
                if !scheme.eq_ignore_ascii_case("basic") {
                    return Err(Rejection::Unauthenticated);
                }
                let (username, password) = basic_credentials(value)?;
                self.authenticate_password(&username, &password).await
            }
        }
    }

    pub(crate) async fn authenticate_password(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Principal, Rejection> {
        if !valid_username(username)
            || password.is_empty()
            || password.len() > MAX_PASSWORD_BYTES
            || self.local_accounts.is_empty()
        {
            return Err(Rejection::Unauthenticated);
        }
        self.budgets()
            .reserve(username, Instant::now())
            .map_err(Rejection::Throttled)?;
        let Ok(_queued) = self.password_queue.try_acquire() else {
            self.budgets().refund(username, Instant::now());
            return Err(Rejection::Throttled(SLOT_WAIT));
        };
        let slot = tokio::time::timeout(SLOT_WAIT, self.password_permits.clone().acquire_owned());
        let Ok(Ok(permit)) = slot.await else {
            self.budgets().refund(username, Instant::now());
            return Err(Rejection::Throttled(SLOT_WAIT));
        };
        let selected = self.local_accounts.iter().find(|a| a.username == username);
        // Unknown users perform the same bounded password work.
        let account = selected.unwrap_or(&self.local_accounts[0]).clone();
        let known = selected.is_some();
        let password = password.as_bytes().to_vec();
        let checked = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let hash = PasswordHash::new(&account.password_hash).ok()?;
            let valid = Argon2::default().verify_password(&password, &hash).is_ok();
            (valid && known).then_some((account.username, account.role))
        })
        .await;
        // Only a wrong password spends the name's budget, so a client that
        // sends the right one with every request is never throttled.
        let (name, role) = match checked {
            Ok(Some(verified)) => verified,
            Ok(None) => return Err(Rejection::Unauthenticated),
            Err(_) => {
                self.budgets().refund(username, Instant::now());
                return Err(Rejection::Unauthenticated);
            }
        };
        self.budgets().refund(username, Instant::now());
        Ok(Principal {
            subject: format!("local:{name}"),
            role,
            expires: now().saturating_add(600),
            session_id: None,
        })
    }

    fn budgets(&self) -> MutexGuard<'_, Attempts> {
        // Its updates cannot panic halfway, so a poisoned lock is still sound.
        self.attempts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// When a stream admitted for `who` must end, in Unix seconds, or `None`
    /// if it must end now. A stream opened with a session counts as using
    /// the session, so each check keeps the session from idling out, and the
    /// stream lasts until the session is deleted or reaches its absolute
    /// limit. A stream opened with any other credential ends at its expiry.
    pub fn stream_expiry(&self, who: &Principal) -> Option<u64> {
        let expires = match who.session_id.as_deref() {
            Some(id) => self.sessions.touch(id)?,
            None => who.expires,
        };
        (now() < expires).then_some(expires)
    }
}

// Browser HTTP authentication is ambient. Native clients without browser
// request headers retain Basic compatibility.
pub(crate) fn has_basic(headers: &HeaderMap) -> bool {
    headers.get_all(header::AUTHORIZATION).iter().any(|value| {
        value
            .to_str()
            .ok()
            .and_then(|value| value.split_once(' '))
            .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
    })
}

pub(crate) fn browser_basic(headers: &HeaderMap) -> bool {
    (headers.contains_key(header::ORIGIN) || headers.contains_key("sec-fetch-site"))
        && has_basic(headers)
}

pub(crate) fn unique_header<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> Result<Option<&'a str>, Rejection> {
    let mut values = headers.get_all(name).iter();
    let value = values.next();
    if values.next().is_some() {
        return Err(Rejection::Unauthenticated);
    }
    value
        .map(|v| v.to_str().map_err(|_| Rejection::Unauthenticated))
        .transpose()
}
fn valid_username(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}
fn valid_hash(raw: &str) -> bool {
    let Ok(hash) = PasswordHash::new(raw) else {
        return false;
    };
    let decimal = |name| hash.params.get_decimal(name).unwrap_or(0);
    hash.params.iter().count() == 3
        && raw.len() <= 256
        && hash.algorithm.as_str() == "argon2id"
        && hash.version == Some(19)
        && (19456..=32768).contains(&decimal("m"))
        && (2..=4).contains(&decimal("t"))
        && (1..=2).contains(&decimal("p"))
        && hash.hash.is_some_and(|h| h.len() == 32)
        && hash.salt.is_some_and(|s| s.as_str().len() >= 22)
}

pub(crate) fn basic_credentials(value: &str) -> Result<(String, String), Rejection> {
    let (scheme, encoded) = value.split_once(' ').ok_or(Rejection::Unauthenticated)?;
    if !scheme.eq_ignore_ascii_case("basic") || encoded.len() > 2048 {
        return Err(Rejection::Unauthenticated);
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| Rejection::Unauthenticated)?;
    let text = std::str::from_utf8(&decoded).map_err(|_| Rejection::Unauthenticated)?;
    let (username, password) = text.split_once(':').ok_or(Rejection::Unauthenticated)?;
    Ok((username.to_owned(), password.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hashed() -> String {
        let salt = SaltString::encode_b64(b"test-only-16byte!").unwrap();
        Argon2::default()
            .hash_password(b"test-password", &salt)
            .unwrap()
            .to_string()
    }
    #[tokio::test]
    async fn local_basic_is_optional_bounded_and_unambiguous() {
        let mut auth = Authenticator::default();
        assert!(!auth.basic_enabled());
        assert!(
            auth.authenticate_password("validator", "test-password")
                .await
                .is_err()
        );
        let hash = hashed();
        assert!(valid_hash(&hash));
        auth.local_accounts.push(LocalAccount {
            username: "validator".into(),
            password_hash: hash,
            role: Role::Viewer,
        });
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(b"validator:test-password")
            )
            .parse()
            .unwrap(),
        );
        let who = auth.authenticate_headers(&headers).await.unwrap();
        assert_eq!(who.subject, "local:validator");
        assert_eq!(who.role, Role::Viewer);
        assert!(who.session_id.is_none());
        assert!(
            auth.authenticate_password("validator", "wrong")
                .await
                .is_err()
        );
        assert!(
            auth.authenticate_password("unknown", "test-password")
                .await
                .is_err()
        );
        headers.insert("x-auth-token", "some-session".parse().unwrap());
        assert!(auth.authenticate_headers(&headers).await.is_err());
        headers.remove("x-auth-token");
        headers.append("authorization", "Token unrelated".parse().unwrap());
        assert!(auth.authenticate_headers(&headers).await.is_err());
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Token unrelated".parse().unwrap());
        assert_eq!(
            auth.authenticate_headers(&headers).await.unwrap_err(),
            Rejection::Unauthenticated
        );
        let mut headers = HeaderMap::new();
        headers.insert("x-auth-token", "x".repeat(43).parse().unwrap());
        headers.append("x-auth-token", "y".repeat(43).parse().unwrap());
        assert!(auth.authenticate_headers(&headers).await.is_err());
    }
    #[test]
    fn unsafe_account_hashes_and_names_are_rejected_without_secret_errors() {
        assert!(!valid_username("local:admin"));
        assert!(!valid_username(""));
        assert!(!valid_hash("plaintext"));
        let hash = hashed();
        assert!(!valid_hash(&hash.replace("m=19456", "m=999999999")));
        let path = std::env::temp_dir().join(format!("qrab-auth-accounts-{}", std::process::id()));
        std::fs::write(&path,serde_json::to_vec(&serde_json::json!({"accounts":[{"username":"validator","password_hash":hash,"role":"viewer"}]})).unwrap()).unwrap();
        let loaded = Authenticator::default().with_local_accounts(&path).unwrap();
        assert!(loaded.basic_enabled());
        std::fs::write(&path,b"{\"accounts\":[{\"username\":\"oops\",\"password_hash\":\"secret-plaintext\",\"role\":\"viewer\"}]}").unwrap();
        let error = Authenticator::default()
            .with_local_accounts(&path)
            .err()
            .unwrap()
            .to_string();
        assert!(!error.contains("secret-plaintext"));
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn generated_account_files_load_and_verify() {
        let file = account_file("validator", Role::Admin, "test-password").unwrap();
        let path = std::env::temp_dir().join(format!("qrab-auth-generated-{}", std::process::id()));
        std::fs::write(&path, &file).unwrap();
        let loaded = Authenticator::default().with_local_accounts(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let account = &loaded.local_accounts[0];
        assert_eq!(
            (account.username.as_str(), account.role),
            ("validator", Role::Admin)
        );
        let hash = PasswordHash::new(&account.password_hash).unwrap();
        assert!(
            Argon2::default()
                .verify_password(b"test-password", &hash)
                .is_ok()
        );
        // Every file gets its own salt.
        assert_ne!(
            file,
            account_file("validator", Role::Admin, "test-password").unwrap()
        );
    }
    #[test]
    fn failed_password_checks_are_budgeted_per_name() {
        let mut attempts = Attempts::default();
        let start = Instant::now();
        for _ in 0..16 {
            assert!(attempts.reserve("admin", start).is_ok());
        }
        assert_eq!(
            attempts.reserve("admin", start),
            Err(Duration::from_millis(250))
        );
        // Another name, known or not, keeps its own budget.
        assert!(attempts.reserve("watcher", start).is_ok());
        // A refund gives one check back, and time four a second.
        attempts.refund("admin", start);
        assert!(attempts.reserve("admin", start).is_ok());
        assert!(attempts.reserve("admin", start).is_err());
        assert!(
            attempts
                .reserve("admin", start + Duration::from_millis(250))
                .is_ok()
        );
    }
    #[test]
    fn refilled_budgets_make_room_for_new_names() {
        let mut attempts = Attempts::default();
        let start = Instant::now();
        for i in 0..ATTEMPT_NAMES {
            attempts.reserve(&format!("name{i}"), start).unwrap();
        }
        // While every tracked budget is spent, a new name waits too.
        assert!(attempts.reserve("another", start).is_err());
        // Refilled budgets are dropped to make room.
        let later = start + Duration::from_secs(1);
        assert!(attempts.reserve("another", later).is_ok());
        assert_eq!(attempts.budgets.len(), 1);
    }
    #[tokio::test]
    async fn right_passwords_never_spend_a_names_budget() {
        let mut auth = Authenticator::default();
        auth.local_accounts.push(LocalAccount {
            username: "validator".into(),
            password_hash: hashed(),
            role: Role::Viewer,
        });
        // Two failed checks a name, never regained.
        auth.attempts = Mutex::new(Attempts {
            policy: Policy {
                burst: 2.0,
                rate: 0.0,
            },
            ..Attempts::default()
        });
        for _ in 0..3 {
            assert!(
                auth.authenticate_password("validator", "test-password")
                    .await
                    .is_ok()
            );
        }
        for _ in 0..2 {
            assert_eq!(
                auth.authenticate_password("validator", "wrong")
                    .await
                    .unwrap_err(),
                Rejection::Unauthenticated
            );
        }
        // A spent name is not checked at all, even with its right password.
        assert!(matches!(
            auth.authenticate_password("validator", "test-password")
                .await,
            Err(Rejection::Throttled(_))
        ));
        // Another name keeps its own budget.
        assert_eq!(
            auth.authenticate_password("other", "wrong")
                .await
                .unwrap_err(),
            Rejection::Unauthenticated
        );
    }
}
