//! In-memory, bounded, revocable Redfish sessions. A session's token is
//! returned exactly once in X-Auth-Token; only its SHA-256 digest is retained.
use crate::{
    AppState, Failure, Resource,
    auth::{self, Principal, Rejection, Role},
    collection, link, now_secs, principal,
};
use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

pub const SERVICE: &str = "/redfish/v1/SessionService";
pub const COLLECTION: &str = "/redfish/v1/SessionService/Sessions";
/// Seconds a session lasts without use, by default.
const TIMEOUT: u64 = 600;
/// Seconds a local account's session lasts at most, by default.
const LIFETIME: u64 = 86400;
/// The sessions held at once.
pub const CAPACITY: usize = 64;
/// The sessions one account may hold at once, a quarter of [`CAPACITY`]: one
/// account's sessions leave the other accounts theirs.
pub const ACCOUNT_CAPACITY: usize = CAPACITY / 4;

pub(crate) struct Store {
    map: Mutex<HashMap<[u8; 32], Session>>,
    /// How long a session lasts without use.
    idle: Duration,
    /// How long a local account's session lasts at most.
    lifetime: Duration,
}
impl Default for Store {
    fn default() -> Self {
        Self::with_timeouts(Duration::from_secs(TIMEOUT), Duration::from_secs(LIFETIME))
    }
}
struct Session {
    id: String,
    principal: Principal,
    last_used: Instant,
    /// How long it lasts without use.
    idle: Duration,
    absolute: u64,
}
impl Session {
    fn valid(&self) -> bool {
        now_secs() < self.absolute && self.last_used.elapsed() < self.idle
    }
    fn view(&self) -> Value {
        json!({
            "@odata.id": format!("{COLLECTION}/{}", self.id),
            "@odata.type": "#Session.v1_8_0.Session",
            "Id": self.id,
            "Name": "User Session",
            "UserName": user_name(&self.principal),
            "Roles": [self.principal.role.redfish_role()],
            "SessionType": "Redfish",
            "ExpirationTime": crate::rfc3339(self.absolute.saturating_mul(1000)),
        })
    }
}
impl Store {
    pub(crate) fn with_timeouts(idle: Duration, lifetime: Duration) -> Self {
        Self {
            map: Mutex::default(),
            idle,
            lifetime,
        }
    }
    fn create(
        &self,
        mut principal: Principal,
        absolute: u64,
    ) -> Result<(String, String, Value), Failure> {
        let mut map = self
            .map
            .lock()
            .map_err(|_| Failure::unavailable("Session store unavailable."))?;
        map.retain(|_, s| s.valid());
        let held = map
            .values()
            .filter(|s| same_owner(&s.principal, &principal))
            .count();
        if held >= ACCOUNT_CAPACITY {
            return Err(Failure::unavailable(
                "Session capacity reached for this account.",
            ));
        }
        if map.len() >= CAPACITY {
            return Err(Failure::unavailable("Session capacity reached."));
        }
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret)
            .map_err(|_| Failure::unavailable("Session entropy unavailable."))?;
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secret);
        let mut id_bytes = [0u8; 16];
        getrandom::fill(&mut id_bytes)
            .map_err(|_| Failure::unavailable("Session entropy unavailable."))?;
        let id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(id_bytes);
        principal.session_id = Some(id.clone());
        let session = Session {
            id: id.clone(),
            principal,
            last_used: Instant::now(),
            idle: self.idle,
            absolute,
        };
        let view = session.view();
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        map.insert(digest, session);
        Ok((token, format!("{COLLECTION}/{id}"), view))
    }
    pub(crate) fn authenticate(&self, token: &str) -> Result<Principal, Rejection> {
        if token.len() != 43
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(Rejection::Unauthenticated);
        }
        let key: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let mut map = self.map.lock().map_err(|_| Rejection::Unauthenticated)?;
        map.retain(|_, s| s.valid());
        let session = map.get_mut(&key).ok_or(Rejection::Unauthenticated)?;
        session.last_used = Instant::now();
        let mut principal = session.principal.clone();
        principal.expires = session
            .absolute
            .min(now_secs().saturating_add(session.idle.as_secs()));
        Ok(principal)
    }
    /// Session `id`'s absolute expiry, while it is valid. This counts as
    /// using the session, as a request with its token does: an event stream
    /// opened with the session calls it on every check of its credential,
    /// so the session does not idle out while the stream is open.
    pub(crate) fn touch(&self, id: &str) -> Option<u64> {
        let mut map = self.map.lock().ok()?;
        let session = map.values_mut().find(|s| s.id == id && s.valid())?;
        session.last_used = Instant::now();
        Some(session.absolute)
    }
}

pub fn routes() -> Router<AppState> {
    let router = Router::new();
    router
        .route(SERVICE, get(service))
        .route(COLLECTION, get(list).post(create))
        .route("/redfish/v1/SessionService/Sessions/Members", post(create))
        .route(
            "/redfish/v1/SessionService/Sessions/{id}",
            get(get_session).delete(delete),
        )
        .route("/redfish/v1/AccountService", get(accounts))
        .route("/redfish/v1/AccountService/Roles", get(roles))
        .route("/redfish/v1/AccountService/Roles/{id}", get(role))
}
async fn service(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    let service = json!({
        "@odata.id": SERVICE,
        "@odata.type": "#SessionService.v1_1_9.SessionService",
        "Id": "SessionService",
        "Name": "Session Service",
        "ServiceEnabled": true,
        "SessionTimeout": app.auth.sessions.idle.as_secs(),
        "Status": {
            "State": "Enabled",
            "Health": "OK",
        },
        "Sessions": link(COLLECTION),
    });
    Ok(Resource(service))
}
async fn accounts(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    Ok(Resource(json!({
        "@odata.id": "/redfish/v1/AccountService",
        "@odata.type": "#AccountService.v1_18_0.AccountService",
        "Id": "AccountService",
        "Name": "Account Service",
        "ServiceEnabled": true,
        "Roles": link("/redfish/v1/AccountService/Roles"),
        "HTTPBasicAuth": if app.auth.basic_enabled() {
            "Enabled"
        } else {
            "Disabled"
        },
        "Status": {
            "State": "Enabled",
            "Health": "OK",
        },
    })))
}
async fn roles(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    Ok(Resource(collection(
        "/redfish/v1/AccountService/Roles",
        "RoleCollection",
        "Roles",
        ["Administrator", "Operator", "ReadOnly"]
            .iter()
            .map(|id| link(&format!("/redfish/v1/AccountService/Roles/{id}")))
            .collect(),
    )))
}
async fn role(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    let privileges = match id.as_str() {
        "Administrator" => vec![
            "Login",
            "ConfigureManager",
            "ConfigureUsers",
            "ConfigureSelf",
            "ConfigureComponents",
        ],
        "Operator" => vec!["Login", "ConfigureSelf", "ConfigureComponents"],
        "ReadOnly" => vec!["Login", "ConfigureSelf"],
        _ => return Err(Failure::not_found()),
    };
    Ok(Resource(json!({
        "@odata.id": format!("/redfish/v1/AccountService/Roles/{id}"),
        "@odata.type": "#Role.v1_3_0.Role",
        "Id": id,
        "RoleId": id,
        "Name": format!("{id} Role"),
        "IsPredefined": true,
        "AssignedPrivileges": privileges,
        "OemPrivileges": [],
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    #[serde(rename = "UserName")]
    username: String,
    #[serde(rename = "Password")]
    password: String,
}
async fn create(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<Credentials>, JsonRejection>,
) -> Result<Response, Failure> {
    if headers.contains_key("x-auth-token") {
        return Err(Failure::unauthenticated());
    }
    let Json(credentials) = body.map_err(json_rejection)?;
    if let Some(value) =
        auth::unique_header(&headers, "authorization").map_err(|_| Failure::unauthenticated())?
    {
        let (username, password) =
            auth::basic_credentials(value).map_err(|_| Failure::unauthenticated())?;
        if username != credentials.username || password != credentials.password {
            return Err(Failure::unauthenticated());
        }
    }
    let who = app
        .auth
        .authenticate_password(&credentials.username, &credentials.password)
        .await
        .map_err(Failure::from)?;
    // Local sessions have a sliding idle timeout and a one-day hard ceiling.
    let absolute = now_secs().saturating_add(app.auth.sessions.lifetime.as_secs());
    created(&app.auth.sessions, who, absolute)
}
fn created(store: &Store, who: Principal, absolute: u64) -> Result<Response, Failure> {
    let (token, location, body) = store.create(who, absolute)?;
    let mut response = (StatusCode::CREATED, Resource(body)).into_response();
    let mut value = HeaderValue::from_str(&token)
        .map_err(|_| Failure::unavailable("Session header unavailable."))?;
    value.set_sensitive(true);
    response.headers_mut().insert("x-auth-token", value);
    response.headers_mut().insert(
        "location",
        HeaderValue::from_str(&location)
            .map_err(|_| Failure::unavailable("Session location unavailable."))?,
    );
    Ok(response)
}
async fn list(State(app): State<AppState>, headers: HeaderMap) -> Result<Resource<Value>, Failure> {
    let who = principal(&app, &headers).await?;
    let mut map = app
        .auth
        .sessions
        .map
        .lock()
        .map_err(|_| Failure::unavailable("Session store unavailable."))?;
    map.retain(|_, s| s.valid());
    let mut members: Vec<_> = map
        .values()
        .filter(|s| who.role == Role::Admin || same_owner(&s.principal, &who))
        .map(|s| link(&format!("{COLLECTION}/{}", s.id)))
        .collect();
    members.sort_by_key(|v| v["@odata.id"].as_str().unwrap_or_default().to_owned());
    Ok(Resource(collection(
        COLLECTION,
        "SessionCollection",
        "Sessions",
        members,
    )))
}
async fn get_session(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Resource<Value>, Failure> {
    let who = principal(&app, &headers).await?;
    let map = app
        .auth
        .sessions
        .map
        .lock()
        .map_err(|_| Failure::unavailable("Session store unavailable."))?;
    let session = map
        .values()
        .find(|s| s.id == id && s.valid())
        .ok_or_else(Failure::not_found)?;
    if who.role != Role::Admin && !same_owner(&who, &session.principal) {
        return Err(Failure::forbidden());
    }
    Ok(Resource(session.view()))
}
async fn delete(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, Failure> {
    let who = principal(&app, &headers).await?;
    let mut map = app
        .auth
        .sessions
        .map
        .lock()
        .map_err(|_| Failure::unavailable("Session store unavailable."))?;
    let (key, session) = map
        .iter()
        .find(|(_, s)| s.id == id && s.valid())
        .ok_or_else(Failure::not_found)?;
    if who.role != Role::Admin && !same_owner(&who, &session.principal) {
        return Err(Failure::forbidden());
    }
    let key = *key;
    map.remove(&key);
    Ok(StatusCode::NO_CONTENT)
}

/// A local account's name.
fn user_name(principal: &Principal) -> &str {
    principal
        .subject
        .strip_prefix("local:")
        .unwrap_or(&principal.subject)
}

/// Whether `a` and `b` act for one account: the same local account, or the
/// same subject of another credential kind, whichever credential each
/// presented (a password or a session). Sessions and event streams count
/// against their account.
pub(crate) fn same_owner(a: &Principal, b: &Principal) -> bool {
    a.subject == b.subject
}
fn json_rejection(error: JsonRejection) -> Failure {
    let status = match error.status() {
        StatusCode::UNPROCESSABLE_ENTITY => StatusCode::BAD_REQUEST,
        status => status,
    };
    Failure::new(
        status,
        "MalformedJSON",
        "A valid JSON request body with the required properties is required.",
        "Use application/json and the documented request properties.",
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    /// A viewer of the local account `test`.
    pub(crate) fn user() -> Principal {
        Principal {
            subject: "local:test".into(),
            role: Role::Viewer,
            expires: now_secs() + 300,
            session_id: None,
        }
    }
    #[test]
    fn secrets_are_distinct_and_expiration_and_revocation_are_enforced() {
        let store = Store::default();
        let absolute = now_secs() + 300;
        let (token, location, view) = store.create(user(), absolute).unwrap();
        assert!(!location.contains(&token));
        assert!(!view.to_string().contains(&token));
        assert_eq!(view["UserName"], "test");
        assert_eq!(view["Roles"], json!(["ReadOnly"]));
        let who = store.authenticate(&token).unwrap();
        let id = who.session_id.as_ref().unwrap();
        assert_eq!(store.touch(id), Some(absolute));
        assert_eq!(
            store.authenticate("guess").unwrap_err(),
            Rejection::Unauthenticated
        );
        store.map.lock().unwrap().clear();
        assert_eq!(store.touch(id), None);
        assert_eq!(
            store.authenticate(&token).unwrap_err(),
            Rejection::Unauthenticated
        );
        let (token, _, _) = store.create(user(), now_secs()).unwrap();
        assert_eq!(
            store.authenticate(&token).unwrap_err(),
            Rejection::Unauthenticated
        );
    }
    #[test]
    fn idle_capacity_and_each_accounts_share_are_bounded() {
        let store = Store::default();
        let (token, _, _) = store.create(user(), now_secs() + 3600).unwrap();
        for s in store.map.lock().unwrap().values_mut() {
            s.last_used = Instant::now() - s.idle;
        }
        assert!(store.authenticate(&token).is_err());
        let account = |n: usize| Principal {
            subject: format!("local:test{n}"),
            ..user()
        };
        let refusal = |who| store.create(who, now_secs() + 3600).unwrap_err();
        // Each account fills its share and no more; the others keep theirs.
        let mut shares_full = Vec::new();
        for n in 0..CAPACITY / ACCOUNT_CAPACITY {
            for _ in 0..ACCOUNT_CAPACITY {
                store.create(account(n), now_secs() + 3600).unwrap();
            }
            shares_full.push(refusal(account(n)));
        }
        let full = refusal(user());
        assert_eq!(full.message, "Session capacity reached.");
        for share_full in shares_full {
            assert_eq!(
                share_full.message,
                "Session capacity reached for this account."
            );
            assert_eq!(
                (share_full.status, share_full.message_id),
                (full.status, full.message_id)
            );
        }
    }
}
