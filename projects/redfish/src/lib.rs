//! A minimal DMTF Redfish service for one qrab VM, reached only through the
//! manager control API.
pub mod auth;
mod boot;
pub mod config;
mod discovery;
mod events;
mod inventory;
pub mod local;
pub mod prometheus;
pub mod sessions;
mod telemetry;

use auth::Role;
use auth::{Authenticator, Principal, Rejection};
use axum::extract::Path;
use axum::routing::post;
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
pub use events::{
    ACCOUNT_STREAMS, DROPPED_MESSAGE, EventCursor, MISSED_MESSAGE, STREAMS, Streams, event_json,
    missed_event_json, qmp_dropped_event_json, resume_cursor, sequence_restarted_event_json,
};
pub(crate) use events::{event_service, sse};
use manager::pod;
use manager::pod::{Action, Phase, VmEvent};
pub use prometheus::MetricsExport;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// A resource response attaches its schema link before serialization. This
/// avoids buffering or reparsing response bodies (including streaming bodies).
pub struct Resource<T>(pub T);
impl IntoResponse for Resource<Value> {
    fn into_response(self) -> Response {
        let schema = self
            .0
            .get("@odata.type")
            .and_then(Value::as_str)
            .and_then(|kind| kind.strip_prefix('#'))
            .and_then(|kind| kind.rsplit_once('.').map(|(namespace, _)| namespace))
            .filter(|namespace| {
                !namespace.starts_with("Qrab")
                    && namespace
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_'))
            })
            .and_then(|namespace| {
                HeaderValue::from_str(&format!(
                    "<https://redfish.dmtf.org/schemas/v1/{namespace}.json>; rel=describedby"
                ))
                .ok()
            });
        let mut response = axum::Json(self.0).into_response();
        if let Some(schema) = schema {
            response.headers_mut().insert(header::LINK, schema);
        }
        response
    }
}

pub const SYSTEM: &str = "/redfish/v1/Systems/1";
pub const MANAGER: &str = "/redfish/v1/Managers/1";
const RESET_TARGET: &str = "/redfish/v1/Systems/1/Actions/ComputerSystem.Reset";
pub const FREEZE_TARGET: &str = "/redfish/v1/Systems/1/Actions/Oem/QrabComputerSystem.Freeze";
pub const THAW_TARGET: &str = "/redfish/v1/Systems/1/Actions/Oem/QrabComputerSystem.Thaw";
pub const UPDATE_TARGET: &str = "/redfish/v1/Systems/1/Actions/Oem/QrabComputerSystem.Update";
const LOG: &str = "/redfish/v1/Managers/1/LogServices/Events";
const REGISTRY: &str = "Base.1.18";
/// Reset types this service performs; see [`reset_action`].
pub const RESET_TYPES: &[&str] = &[
    "On",
    "ForceOn",
    "GracefulShutdown",
    "ForceOff",
    "ForceRestart",
    "PowerCycle",
    "Pause",
    "Resume",
    "Nmi",
    "GracefulRestart",
];
/// DMTF ResetType values that are valid but cannot be performed honestly.
const UNSUPPORTED_RESET_TYPES: &[&str] = &["PushPowerButton", "Suspend", "FullPowerCycle"];

/// The manager calls Redfish has in flight at once, each on a control
/// connection of its own: as many as the client keeps pooled, well below the
/// manager's connection limit, which leaves room for its other clients.
pub const MANAGER_CALLS: usize = pod::REMOTE_POOL_SIZE;
const _: () = assert!(MANAGER_CALLS * 2 <= pod::socket::MAX_CONNECTIONS);

#[derive(Clone)]
pub struct AppState {
    pub auth: Arc<Authenticator>,
    pub control: pod::Backend,
    /// [`MANAGER_CALLS`] slots, one held by each call to `control`.
    pub manager_calls: Arc<Semaphore>,
    /// The open event streams, in all and for each account.
    pub streams: Arc<Streams>,
    /// Shared admission held until the response body ends or is dropped.
    pub requests: Arc<Semaphore>,
    /// Coalesced Prometheus collection for [`metrics_router`].
    pub exporter: MetricsExport,
}

/// A Redfish error response with a Base registry message.
#[derive(Debug)]
pub struct Failure {
    status: StatusCode,
    message_id: &'static str,
    message: String,
    resolution: &'static str,
    /// Seconds for `Retry-After`.
    retry_after: Option<u64>,
}

impl Failure {
    fn new(
        status: StatusCode,
        message_id: &'static str,
        message: impl Into<String>,
        resolution: &'static str,
    ) -> Self {
        Self {
            status,
            message_id,
            message: message.into(),
            resolution,
            retry_after: None,
        }
    }
    /// Password checks paused or busy: nothing was checked, so no challenge.
    fn throttled(wait: Duration) -> Self {
        Self {
            retry_after: Some(wait.as_secs_f64().ceil().max(1.0) as u64),
            ..Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "ServiceTemporarilyUnavailable",
                "Too many password checks.",
                "Retry after the time in Retry-After, or sign in once and use a Redfish session.",
            )
        }
    }
    const UNAUTHENTICATED: &str = "Present a Redfish session token or HTTP Basic credentials.";
    fn unauthenticated() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "NoValidSession",
            "Valid authentication credentials are required.",
            Self::UNAUTHENTICATED,
        )
    }
    fn forbidden() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "InsufficientPrivilege",
            "The authenticated subject does not have the privilege required for this request.",
            "Ask an administrator for the admin role on this VM.",
        )
    }
    fn not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            "The requested resource does not exist.",
            "Use a URI from the service root.",
        )
    }
    fn unavailable(message: &'static str) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceTemporarilyUnavailable",
            message,
            "Retry later.",
        )
    }
    fn powered_off() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "OperationNotAllowed",
            "The VM is powered off.",
            "Power the VM on with ComputerSystem.Reset and ResetType On.",
        )
    }
    fn vm(error: &manager::Error, message: &'static str) -> Self {
        match error {
            manager::Error::ShuttingDown => Self::unavailable("The VM is shutting down."),
            manager::Error::PoweredOff => Self::powered_off(),
            _ => Self::unavailable(message),
        }
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let id = format!("{REGISTRY}.{}", self.message_id);
        let body = json!({
            "error": {
                "code": if self.status.is_server_error() {
                    format!("{REGISTRY}.GeneralError")
                } else {
                    id.clone()
                },
                "message": self.message,
                "@Message.ExtendedInfo": [{
                    "@odata.type": "#Message.v1_2_0.Message",
                    "MessageId": id,
                    "Message": self.message,
                    "Severity": "Critical",
                    "Resolution": self.resolution,
                }],
            },
        });
        let mut response = (self.status, Resource(body)).into_response();
        if let Some(seconds) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

impl From<Rejection> for Failure {
    fn from(rejection: Rejection) -> Self {
        match rejection {
            Rejection::Unauthenticated => Self::unauthenticated(),
            Rejection::Forbidden => Self::forbidden(),
            Rejection::Throttled(wait) => Self::throttled(wait),
        }
    }
}

/// The separate unauthenticated Prometheus listener; see [`prometheus`].
pub fn metrics_router(app: AppState) -> Router {
    prometheus::router(app)
}

/// The largest request body Redfish accepts.
const BODY_LIMIT: usize = 4096;
/// How long a request's body may take to arrive after its headers.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

pub fn router(app: AppState) -> Router {
    let router = Router::new()
        .merge(sessions::routes())
        .merge(discovery::routes())
        .merge(boot::routes())
        .route("/redfish", get(versions))
        .route("/redfish/v1", get(service_root))
        .route("/redfish/v1/", get(service_root))
        .route("/redfish/v1/Systems", get(systems))
        .route(SYSTEM, get(system).patch(boot::patch))
        .route(
            "/redfish/v1/Systems/1/{kind}",
            get(inventory::inventory_collection),
        )
        .route(
            "/redfish/v1/Systems/1/{kind}/{id}",
            get(inventory::inventory_item),
        )
        .route("/redfish/v1/Chassis", get(inventory::chassis_collection))
        .route(inventory::CHASSIS, get(inventory::chassis))
        .route(inventory::RESET_INFO, get(inventory::reset_info))
        .route(RESET_TARGET, post(reset))
        .route(FREEZE_TARGET, post(agent_freeze))
        .route(THAW_TARGET, post(agent_thaw))
        .route(UPDATE_TARGET, post(agent_update))
        .route("/redfish/v1/Managers", get(managers))
        .route(MANAGER, get(manager_resource))
        .route("/redfish/v1/Managers/1/LogServices", get(log_services))
        .route(LOG, get(log_service))
        .route(
            "/redfish/v1/Managers/1/LogServices/Events/Entries",
            get(log_entries),
        )
        .route(
            "/redfish/v1/Managers/1/LogServices/Events/Entries/{id}",
            get(log_entry_by_id),
        )
        .route(telemetry::DEFINITIONS, get(telemetry::definitions))
        .route(
            "/redfish/v1/TelemetryService/MetricDefinitions/{id}",
            get(telemetry::definition),
        )
        .route(
            telemetry::REPORT_DEFINITIONS,
            get(telemetry::report_definitions),
        )
        .route(
            "/redfish/v1/TelemetryService/MetricReportDefinitions/VM",
            get(telemetry::report_definition),
        )
        .route(
            "/redfish/v1/Managers/1/Oem/Qrab/Resources",
            get(telemetry::resources),
        )
        .route(telemetry::SERVICE, get(telemetry::service))
        .route(
            "/redfish/v1/TelemetryService/MetricReports",
            get(telemetry::reports),
        )
        .route(telemetry::REPORT, get(telemetry::vm_report))
        .route(telemetry::METRICS, get(telemetry::metrics))
        .route("/redfish/v1/EventService", get(event_service))
        .route("/redfish/v1/EventService/SSE", get(sse))
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(ready));
    router
        .fallback(|| async { Failure::not_found() })
        .method_not_allowed_fallback(|| async {
            Failure::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "OperationNotAllowed",
                "The HTTP method is not allowed on this resource.",
                "Use a method the resource supports.",
            )
        })
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(axum::middleware::from_fn_with_state(app.clone(), admission))
        .layer(axum::middleware::from_fn_with_state(app.clone(), headers))
        .layer(axum::middleware::from_fn(read_body))
        .with_state(app)
}

/// Read each request's body, at most [`BODY_LIMIT`] bytes, before anything
/// answers it. Hyper closes a connection whose request body was left unread,
/// without telling the client, so an answer that needs no body (a 405, a
/// refused credential, a full service) would break a kept-alive connection
/// whenever the body arrives after the headers, as it does through a TLS
/// reverse proxy, and the client's next request on it would fail.
async fn read_body(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let (parts, body) = request.into_parts();
    match tokio::time::timeout(BODY_READ_TIMEOUT, axum::body::to_bytes(body, BODY_LIMIT)).await {
        Ok(Ok(bytes)) => {
            next.run(axum::extract::Request::from_parts(parts, bytes.into()))
                .await
        }
        Ok(Err(_)) => Failure::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "GeneralError",
            format!("The request body is larger than {BODY_LIMIT} bytes or could not be read."),
            "Send a smaller request body.",
        )
        .into_response(),
        Err(_) => Failure::new(
            StatusCode::REQUEST_TIMEOUT,
            "GeneralError",
            "The request body did not arrive in time.",
            "Send the request body with the request.",
        )
        .into_response(),
    }
}

/// Reject overload instead of retaining unbounded request/response state.
async fn admission(
    State(app): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if matches!(request.uri().path(), "/healthz" | "/readyz") {
        return next.run(request).await;
    }
    let Ok(permit) = app.requests.clone().try_acquire_owned() else {
        return Failure::unavailable("The Redfish request limit has been reached.").into_response();
    };
    let response = next.run(request).await;
    response.map(|body| {
        axum::body::Body::from_stream(futures_util::stream::unfold(
            (body.into_data_stream(), permit),
            |(mut stream, permit)| async move {
                use futures_util::StreamExt;
                stream.next().await.map(|chunk| (chunk, (stream, permit)))
            },
        ))
    })
}

async fn headers(
    State(app): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let read = matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    );
    if !read && app.auth.basic_enabled() && auth::browser_basic(request.headers()) {
        return Failure::forbidden().into_response();
    }
    if app.auth.basic_enabled()
        && matches!(
            *request.method(),
            axum::http::Method::POST | axum::http::Method::PATCH
        )
        && auth::has_basic(request.headers())
        && !request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
    {
        return Failure::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "HeaderInvalid",
            "Password-authenticated mutations require JSON.",
            "Send application/json.",
        )
        .into_response();
    }
    let matched = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .cloned();
    let version_ok = request.headers().get_all("odata-version").iter().count() <= 1
        && request
            .headers()
            .get("odata-version")
            .is_none_or(|value| value == "4.0");
    let mut response = if version_ok {
        next.run(request).await
    } else {
        Failure::new(
            StatusCode::PRECONDITION_FAILED,
            "HeaderInvalid",
            "Only OData-Version 4.0 is supported.",
            "Use OData-Version 4.0.",
        )
        .into_response()
    };
    if read
        && response.status().is_success()
        && let Some(matched) = matched
    {
        let allow = match matched.as_str() {
            SYSTEM => "GET, HEAD, PATCH",
            sessions::COLLECTION => "GET, HEAD, POST",
            "/redfish/v1/SessionService/Sessions/{id}" => "GET, HEAD, DELETE",
            _ => "GET, HEAD",
        };
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static(allow));
    }
    if response.status() == StatusCode::UNAUTHORIZED && app.auth.basic_enabled() {
        response.headers_mut().append(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"qrab-redfish\", charset=\"UTF-8\""),
        );
    }
    for (key, value) in [
        ("odata-version", "4.0"),
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
    ] {
        response.headers_mut().insert(
            axum::http::HeaderName::from_static(key),
            HeaderValue::from_static(value),
        );
    }
    response
}

async fn principal(app: &AppState, headers: &HeaderMap) -> Result<Principal, Failure> {
    app.auth
        .authenticate_headers(headers)
        .await
        .map_err(Failure::from)
}

fn has_credentials(headers: &HeaderMap) -> bool {
    headers.contains_key(header::AUTHORIZATION) || headers.contains_key("x-auth-token")
}

fn link(path: &str) -> Value {
    json!({"@odata.id": path})
}

fn collection(path: &str, kind: &str, name: &str, members: Vec<Value>) -> Value {
    json!({
        "@odata.id": path,
        "@odata.type": format!("#{kind}.{kind}"),
        "Name": name,
        "Members@odata.count": members.len(),
        "Members": members,
    })
}

async fn versions(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    if !app.auth.public_discovery() || has_credentials(&headers) {
        principal(&app, &headers).await?;
    }
    Ok(Resource(json!({"v1": "/redfish/v1/"})))
}

async fn service_root(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    let who = if app.auth.public_discovery() && !has_credentials(&headers) {
        None
    } else {
        Some(principal(&app, &headers).await?)
    };
    let mut root = json!({
        "@odata.id": "/redfish/v1/",
        "@odata.type": "#ServiceRoot.v1_17_0.ServiceRoot",
        "Id": "RootService",
        "Name": "qrab Redfish Service",
        "RedfishVersion": "1.20.0",
        "Vendor": "qrab",
        "Product": "qrab VM",
        "Systems": link("/redfish/v1/Systems"),
        "Managers": link("/redfish/v1/Managers"),
        "Chassis": link("/redfish/v1/Chassis"),
        "EventService": link("/redfish/v1/EventService"),
        "TelemetryService": link(telemetry::SERVICE),
        "SessionService": link("/redfish/v1/SessionService"),
        "AccountService": link("/redfish/v1/AccountService"),
        "Links": {"Sessions": link("/redfish/v1/SessionService/Sessions")},
    });
    if let Some(who) = who
        && let Some(uuid) = vm_uuid(&app, &who).await
    {
        root["UUID"] = json!(uuid);
    }
    Ok(Resource(root))
}

/// The VM's immutable identity (its state ID) is admin-only.
async fn vm_uuid(app: &AppState, who: &Principal) -> Option<String> {
    if who.role != Role::Admin {
        return None;
    }
    let view = bounded(app, MANAGER_READ_TIMEOUT, app.control.config_view()).await?;
    admin_uuid(&view, who)
}

/// [`vm_uuid`] from an already-read configuration view.
fn admin_uuid(view: &pod::ConfigView, who: &Principal) -> Option<String> {
    if who.role != Role::Admin {
        return None;
    }
    let id = view.state_id.as_deref()?.to_ascii_lowercase();
    let groups = id.split('-').map(|group| group.len());
    (groups.eq([8, 4, 4, 4, 12]) && id.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit()))
        .then_some(id)
}

async fn systems(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    Ok(Resource(collection(
        "/redfish/v1/Systems",
        "ComputerSystemCollection",
        "Computer System Collection",
        vec![link(SYSTEM)],
    )))
}

/// Redfish power and status for a manager status record.
pub fn power(status: Option<&pod::Status>) -> (Value, &'static str, &'static str) {
    let Some(status) = status else {
        return (Value::Null, "UnavailableOffline", "Warning");
    };
    match status.phase {
        Phase::Starting => (json!("PoweringOn"), "Starting", "OK"),
        Phase::Stopping => (json!("PoweringOff"), "Disabled", "OK"),
        // The manager stays up to power the VM on again.
        Phase::Off => (json!("Off"), "StandbyOffline", "OK"),
        Phase::Exited => (json!("Off"), "Disabled", "OK"),
        Phase::Failed => (json!("Off"), "Disabled", "Critical"),
        Phase::Running => match status.run_state.as_deref() {
            Some("running") | None => (json!("On"), "Enabled", "OK"),
            Some("guest-panicked" | "internal-error" | "io-error") => {
                (json!("On"), "Enabled", "Critical")
            }
            Some(_) => (json!("Paused"), "Quiesced", "OK"),
        },
    }
}

async fn system(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    let who = principal(&app, &headers).await?;
    // Every manager and guest read is bounded and run concurrently, so a
    // stalled manager or guest agent costs at most one bound per phase.
    let (view, status, hardware, agent) = tokio::join!(
        bounded(&app, MANAGER_READ_TIMEOUT, app.control.config_view()),
        bounded(&app, MANAGER_READ_TIMEOUT, app.control.status()),
        bounded(&app, INVENTORY_READ_TIMEOUT, app.control.inventory()),
        // Cached connection state from the manager; no guest round trip.
        bounded(&app, MANAGER_READ_TIMEOUT, app.control.agent_status()),
    );
    let view = view.ok_or_else(|| Failure::unavailable("The VM configuration is unavailable."))?;
    // Without its status the VM's power state is unknown: a read that cannot
    // tell it fails, rather than answering a null PowerState.
    let status = status.ok_or_else(|| Failure::unavailable("The VM's status is unavailable."))?;
    let (power_state, state, health) = power(Some(&status));
    let status_object = json!({
        "State": state,
        "Health": health,
    });
    let (cpus, memory_mib) = inventory::size(&view);
    let mut system = json!({
        "@odata.id": SYSTEM,
        "@odata.type": "#ComputerSystem.v1_22_0.ComputerSystem",
        "Id": "1",
        "Name": view.name,
        "SystemType": "Virtual",
        "Manufacturer": "QEMU",
        "Model": "q35",
        "PowerState": power_state,
        "Status": status_object,
        "ProcessorSummary": {"LogicalProcessorCount": cpus},
        "MemorySummary": {"TotalSystemMemoryGiB": memory_mib as f64 / 1024.0},
        "Boot": {"BootOptions": link(boot::OPTIONS)},
        "Processors": link(&format!("{SYSTEM}/Processors")),
        "Memory": link(&format!("{SYSTEM}/Memory")),
        "EthernetInterfaces": link(&format!("{SYSTEM}/EthernetInterfaces")),
        "SimpleStorage": link(&format!("{SYSTEM}/SimpleStorage")),
        "Actions": {
            "#ComputerSystem.Reset": {
                "target": RESET_TARGET,
                "@Redfish.ActionInfo": inventory::RESET_INFO,
                "ResetType@Redfish.AllowableValues": RESET_TYPES,
            },
            // Guest-agent operations; admin only, like Reset.
            "Oem": {
                "#QrabComputerSystem.Freeze": {"target": FREEZE_TARGET},
                "#QrabComputerSystem.Thaw": {"target": THAW_TARGET},
                "#QrabComputerSystem.Update": {"target": UPDATE_TARGET},
            },
        },
        "Links": {
            "ManagedBy": [link(MANAGER)],
            "Chassis": [link(inventory::CHASSIS)],
        },
    });
    if let Some(hardware) = hardware {
        system["ProcessorSummary"]["Count"] = json!(hardware.processors.len());
        system["ProcessorSummary"]["LogicalProcessorCount"] = json!(
            hardware
                .processors
                .iter()
                .map(|p| p.total_threads)
                .sum::<u64>()
        );
    }
    if let Some(uuid) = admin_uuid(&view, &who) {
        system["UUID"] = json!(uuid);
    }
    let connected = agent.as_ref().is_some_and(|status| status.connected);
    let (boot, agent) = tokio::join!(
        async {
            if connected {
                bounded(&app, AGENT_READ_TIMEOUT, app.control.agent_boot()).await
            } else {
                None
            }
        },
        async {
            match agent {
                Some(status) => guest_agent(&app, status, who.role).await,
                None => Value::Null,
            }
        },
    );
    let boot_oem = boot.as_ref().map(boot::oem);
    if let Some(snapshot) = boot {
        system["Boot"] = boot::system_boot(&snapshot);
    }
    // Viewers get the redacted configuration.
    let view = match who.role {
        Role::Admin => view,
        Role::Viewer => view.redacted(),
    };
    system["Oem"] = json!({
        "Qrab": {
            "@odata.type": "#QrabComputerSystem.v1_0_0.QrabComputerSystem",
            "Configuration": view,
            "GuestAgent": agent,
            "Metrics": link(telemetry::METRICS),
        },
    });
    if let Some(boot) = boot_oem {
        system["Oem"]["Qrab"]["Boot"] = boot;
    }
    Ok(Resource(system))
}

/// Bound on each manager-local read behind a Systems/1 read (configuration,
/// status and cached agent state), so a wedged manager cannot stall it.
const MANAGER_READ_TIMEOUT: Duration = Duration::from_secs(1);

/// Bound on the live QMP hardware inventory behind a Systems/1 read.
const INVENTORY_READ_TIMEOUT: Duration = Duration::from_millis(200);

/// Bound on each guest round trip behind a Systems/1 read, so a busy or
/// freezing agent cannot stall it.
const AGENT_READ_TIMEOUT: Duration = Duration::from_secs(1);

/// Bound on a manager or guest read that a response cannot do without, so a
/// wedged manager or agent answers 503 rather than holding the request.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// `call`'s value, made once one of the [`MANAGER_CALLS`] slots is free, or
/// `None` when it fails or the wait and the call together outlast `limit`.
async fn bounded<T, E>(
    app: &AppState,
    limit: Duration,
    call: impl std::future::Future<Output = Result<T, E>>,
) -> Option<T> {
    tokio::time::timeout(limit, act(app, call))
        .await
        .ok()
        .and_then(Result::ok)
}

/// `call` once one of the [`MANAGER_CALLS`] slots is free: for an action,
/// which only the control connection's own timeout bounds, since cutting it
/// short would leave its outcome unknown.
async fn act<T>(app: &AppState, call: impl std::future::Future<Output = T>) -> T {
    let _slot = app.manager_calls.acquire().await;
    call.await
}

/// `Oem.Qrab.GuestAgent`: the cached connection state plus, while the agent
/// is connected and answers in time, the filesystem freeze state and the last
/// update-hook run. Both are `null` otherwise.
async fn guest_agent(app: &AppState, status: pod::AgentStatus, role: Role) -> Value {
    let (freeze, update) = if status.connected {
        tokio::join!(
            bounded(app, AGENT_READ_TIMEOUT, app.control.agent_freeze_status()),
            bounded(app, AGENT_READ_TIMEOUT, app.control.agent_update_status()),
        )
    } else {
        (None, None)
    };
    let mut agent = serde_json::to_value(status).unwrap_or_else(|_| json!({}));
    agent["FreezeState"] = json!(freeze.map(|state| match state {
        pod::FreezeState::Frozen => "Frozen",
        pod::FreezeState::Thawed => "Thawed",
    }));
    agent["LastUpdate"] = update.map_or(Value::Null, |update| last_update(&update, role));
    agent
}

/// The last update-hook run. Hook arguments, output and errors can carry
/// deployment detail, so viewers see only the outcome.
fn last_update(update: &pod::UpdateStatus, role: Role) -> Value {
    let state = match update.state {
        pod::UpdateState::Idle => "Idle",
        pod::UpdateState::Running => "Running",
        pod::UpdateState::Succeeded => "Succeeded",
        pod::UpdateState::Failed => "Failed",
    };
    let mut run = json!({
        "State": state,
        "RunId": update.run_id,
        "HookInstalled": update.hook_installed,
        "ExitCode": update.exit_code,
        "Signal": update.signal,
        "StartTime": update.started_unix_ms.map(rfc3339),
        "EndTime": update.finished_unix_ms.map(rfc3339),
    });
    if role == Role::Admin {
        run["Args"] = json!(update.args);
        run["Output"] = json!(update.output);
        run["OutputTruncated"] = json!(update.output_truncated);
        run["Error"] = json!(update.error);
    }
    run
}

/// Map a Redfish ResetType to a manager action. `Ok(None)` is a no-op.
///
/// A powered-off VM's manager keeps running, so On starts QEMU again under
/// it; an instance that has ended (or not started) needs its manager
/// restarted, which Redfish cannot do. Without the VM's status, On cannot
/// tell which and is refused as unavailable.
///
/// ```
/// use manager::pod::{Action, Phase, Status};
/// let mut status: Status = serde_json::from_value(serde_json::json!({
///     "phase": "off", "ready": false, "manager_pid": 1, "manager_start_ticks": 1,
///     "qemu_pid": null, "qemu_start_ticks": null, "qemu_version": null,
///     "run_state": null, "observed_unix_ms": 0, "exit_code": 0, "detail": null,
/// })).unwrap();
/// let action = |reset| qrab_redfish::reset_action(reset, Some(&status)).ok().flatten();
/// assert_eq!(action("On"), Some(Action::On));
/// assert_eq!(action("ForceOn"), Some(Action::On));
/// assert_eq!(action("ForceOff"), Some(Action::ForceOff));
/// assert_eq!(action("PowerCycle"), Some(Action::ColdRestart));
/// assert_eq!(action("ForceRestart"), Some(Action::On));
/// status.phase = Phase::Running;
/// status.run_state = Some("running".into());
/// assert_eq!(qrab_redfish::reset_action("On", Some(&status)).unwrap(), None);
/// assert_eq!(
///     qrab_redfish::reset_action("ForceRestart", Some(&status)).unwrap(),
///     Some(Action::Reset)
/// );
/// status.phase = Phase::Exited;
/// assert!(qrab_redfish::reset_action("On", Some(&status)).is_err());
/// assert!(qrab_redfish::reset_action("On", None).is_err());
/// assert_eq!(
///     qrab_redfish::reset_action("ForceOff", None).unwrap(),
///     Some(Action::ForceOff)
/// );
/// ```
pub fn reset_action(
    reset_type: &str,
    status: Option<&pod::Status>,
) -> Result<Option<Action>, Failure> {
    let power_state = power(status).0;
    let phase = status.map(|status| status.phase);
    match reset_type {
        "GracefulShutdown" => Ok(Some(Action::Powerdown)),
        "ForceOff" => Ok(Some(Action::ForceOff)),
        // A restart of a powered-off VM starts it, as PowerCycle does.
        "ForceRestart" if phase == Some(Phase::Off) => Ok(Some(Action::On)),
        "ForceRestart" => Ok(Some(Action::Reset)),
        "Nmi" => Ok(Some(Action::Nmi)),
        "GracefulRestart" => Ok(Some(Action::Reboot)),
        "PowerCycle" => Ok(Some(Action::ColdRestart)),
        "Pause" => Ok(Some(Action::Pause)),
        "Resume" => Ok(Some(Action::Resume)),
        "On" | "ForceOn" if phase == Some(Phase::Off) => Ok(Some(Action::On)),
        "On" | "ForceOn" if power_state == "Paused" => Ok(Some(Action::Resume)),
        "On" | "ForceOn" if matches!(phase, Some(Phase::Running | Phase::Starting)) => Ok(None),
        // Whether On may start the VM depends on its state.
        "On" | "ForceOn" if phase.is_none() => Err(Failure::unavailable(
            "The VM's status is unavailable, so it cannot be powered on now.",
        )),
        "On" | "ForceOn" => Err(Failure::new(
            StatusCode::CONFLICT,
            "OperationNotAllowed",
            "The VM is not running and cannot be powered on here; restart its manager.",
            "Restart the VM's manager, or retry once the VM has powered off.",
        )),
        other if UNSUPPORTED_RESET_TYPES.contains(&other) => Err(Failure::new(
            StatusCode::BAD_REQUEST,
            "ActionParameterNotSupported",
            format!("ResetType {other} is not supported by this VM."),
            "Use one of the ResetType@Redfish.AllowableValues.",
        )),
        other => Err(Failure::new(
            StatusCode::BAD_REQUEST,
            "ActionParameterValueNotInList",
            format!("The value {other:?} for ResetType is not in the list of acceptable values."),
            "Use one of the ResetType@Redfish.AllowableValues.",
        )),
    }
}

async fn admin(app: &AppState, headers: &HeaderMap) -> Result<Principal, Failure> {
    let who = principal(app, headers).await?;
    if who.role != Role::Admin {
        return Err(Failure::forbidden());
    }
    Ok(who)
}

fn agent_failure(error: manager::Error) -> Failure {
    match error {
        manager::Error::Config(message) => Failure::new(
            StatusCode::BAD_REQUEST,
            "ActionParameterValueFormatError",
            message,
            "Use at most 16 tokens of [A-Za-z0-9._:/=+@,-] that do not start with '-'.",
        ),
        error => Failure::vm(&error, "The guest agent did not complete the request."),
    }
}

/// An optional JSON object body; empty bodies are allowed for parameterless actions.
fn action_body(body: &Bytes) -> Result<Value, Failure> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| {
            Failure::new(
                StatusCode::BAD_REQUEST,
                "MalformedJSON",
                "The request body is not a valid JSON object.",
                "Send a JSON object.",
            )
        })
}

fn string_list(body: &Value, name: &'static str) -> Result<Option<Vec<String>>, Failure> {
    match body.get(name) {
        None => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|_| {
                Failure::new(
                    StatusCode::BAD_REQUEST,
                    "ActionParameterValueTypeError",
                    format!("{name} must be an array of strings."),
                    "Send an array of strings.",
                )
            }),
    }
}

async fn agent_freeze(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Resource<Value>, Failure> {
    let who = admin(&app, &headers).await?;
    let mountpoints = string_list(&action_body(&body)?, "Mountpoints")?;
    let result = act(&app, app.control.agent_freeze(mountpoints)).await;
    eprintln!(
        "Redfish guest freeze requested: subject={:?} success={}",
        who.subject,
        result.is_ok()
    );
    Ok(Resource(
        json!({"FrozenFilesystems": result.map_err(agent_failure)?}),
    ))
}

async fn agent_thaw(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Resource<Value>, Failure> {
    let who = admin(&app, &headers).await?;
    action_body(&body)?;
    let result = act(&app, app.control.agent_thaw()).await;
    eprintln!(
        "Redfish guest thaw requested: subject={:?} success={}",
        who.subject,
        result.is_ok()
    );
    Ok(Resource(
        json!({"ThawedFilesystems": result.map_err(agent_failure)?}),
    ))
}

async fn agent_update(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Resource<Value>, Failure> {
    let who = admin(&app, &headers).await?;
    let args = string_list(&action_body(&body)?, "Args")?.unwrap_or_default();
    let result = act(&app, app.control.agent_update_trigger(args)).await;
    eprintln!(
        "Redfish guest update requested: subject={:?} success={}",
        who.subject,
        result.is_ok()
    );
    let status = result.map_err(agent_failure)?;
    Ok(Resource(json!({"Update": status})))
}

async fn reset(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, Failure> {
    let who = principal(&app, &headers).await?;
    if who.role != Role::Admin {
        return Err(Failure::forbidden());
    }
    let body: Value = serde_json::from_slice(&body).map_err(|_| {
        Failure::new(
            StatusCode::BAD_REQUEST,
            "MalformedJSON",
            "The request body is not valid JSON.",
            "Send a JSON object with a ResetType property.",
        )
    })?;
    let reset_type = body
        .get("ResetType")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Failure::new(
                StatusCode::BAD_REQUEST,
                "ActionParameterMissing",
                "The action ComputerSystem.Reset requires the parameter ResetType.",
                "Supply ResetType.",
            )
        })?;
    let status = bounded(&app, MANAGER_READ_TIMEOUT, app.control.status()).await;
    let action = reset_action(reset_type, status.as_ref())?;
    let result = match action {
        Some(action) => act(&app, app.control.action(action)).await,
        None => Ok(()),
    };
    eprintln!(
        "Redfish reset requested: subject={:?} reset_type={reset_type:?} action={action:?} success={}",
        who.subject,
        result.is_ok()
    );
    result
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(|error| Failure::vm(&error, "The VM did not complete the reset."))
}

async fn managers(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    Ok(Resource(collection(
        "/redfish/v1/Managers",
        "ManagerCollection",
        "Manager Collection",
        vec![link(MANAGER)],
    )))
}

async fn manager_resource(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    let probe = bounded(&app, MANAGER_READ_TIMEOUT, app.control.probe(false));
    let health = if probe.await.is_some() {
        "OK"
    } else {
        "Warning"
    };
    Ok(Resource(json!({
        "@odata.id": MANAGER,
        "@odata.type": "#Manager.v1_19_0.Manager",
        "Id": "1",
        "Name": "qrab VM manager",
        "ManagerType": "BMC",
        "FirmwareVersion": env!("CARGO_PKG_VERSION"),
        "Status": {
            "State": "Enabled",
            "Health": health,
        },
        "LogServices": link("/redfish/v1/Managers/1/LogServices"),
        "Oem": {
            "Qrab": {
                "@odata.type": "#QrabManager.v1_0_0.QrabManager",
                "Resources": link("/redfish/v1/Managers/1/Oem/Qrab/Resources"),
            },
        },
        "Links": {
            "ManagerForServers": [link(SYSTEM)],
            "ManagerForChassis": [link(inventory::CHASSIS)],
        },
    })))
}

async fn log_services(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    let services = vec![link(LOG)];
    Ok(Resource(collection(
        "/redfish/v1/Managers/1/LogServices",
        "LogServiceCollection",
        "Log Service Collection",
        services,
    )))
}

async fn log_service(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    let dropped = app.control.events(None, 1).qmp_dropped;
    Ok(Resource(json!({
        "@odata.id": LOG,
        "@odata.type": "#LogService.v1_7_0.LogService",
        "Id": "Events",
        "Name": "QMP event log",
        "Description": "Bounded history of QEMU QMP events kept by the VM manager",
        "ServiceEnabled": true,
        "MaxNumberOfRecords": pod::EVENT_CAPACITY,
        "OverWritePolicy": "WrapsWhenFull",
        "LogEntryType": "OEM",
        "Entries": link(&format!("{LOG}/Entries")),
        // Events QEMU emitted that the manager's QMP client had to discard.
        "Status": {
            "State": "Enabled",
            "Health": if dropped > 0 { "Warning" } else { "OK" },
        },
        "Oem": {
            "Qrab": {
                "@odata.type": "#QrabLogService.v1_0_0.QrabLogService",
                "QmpDropped": dropped,
            },
        },
    })))
}

/// QMP events that indicate a fault rather than an operator action.
fn severity(event: &str) -> &'static str {
    match event {
        "BLOCK_IO_ERROR" | "GUEST_PANICKED" | "BLOCK_IMAGE_CORRUPTED" | "MEMORY_FAILURE" => {
            "Critical"
        }
        "GUEST_CRASHLOADED" | "WATCHDOG" | "BLOCK_JOB_ERROR" => "Warning",
        _ => "OK",
    }
}

/// RFC 3339 UTC time for Unix milliseconds.
pub fn rfc3339(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (Howard Hinnant), valid for the proleptic Gregorian calendar.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        unix_ms % 1000
    )
}

fn event_time(event: &VmEvent) -> String {
    let millis = event
        .qemu_time
        .and_then(|t| {
            u64::try_from(t.seconds)
                .ok()?
                .checked_mul(1000)?
                .checked_add(u64::try_from(t.microseconds).ok()? / 1000)
        })
        .unwrap_or(event.received_unix_ms);
    rfc3339(millis)
}

/// What a QMP record carries of the raw QMP `Data`. Admins reading the event
/// log and the SSE stream get all of it; viewers get it without the members
/// that name a network client or listener ([`viewer_data`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Payload {
    Included,
    Redacted,
}

impl Payload {
    /// What a reader of `role` gets.
    fn for_role(role: Role) -> Self {
        match role {
            Role::Admin => Self::Included,
            Role::Viewer => Self::Redacted,
        }
    }
}

/// The QMP events whose `Data` names a network client or listener, and the
/// members that do: a VNC or SPICE connection's client and server (host,
/// port and, for VNC, the client's x509 or SASL name), and the peer address
/// of a stream netdev's connection.
const CLIENT_MEMBERS: [(&str, &[&str]); 7] = [
    ("VNC_CONNECTED", &["client", "server"]),
    ("VNC_INITIALIZED", &["client", "server"]),
    ("VNC_DISCONNECTED", &["client", "server"]),
    ("SPICE_CONNECTED", &["client", "server"]),
    ("SPICE_INITIALIZED", &["client", "server"]),
    ("SPICE_DISCONNECTED", &["client", "server"]),
    ("NETDEV_STREAM_CONNECTED", &["addr"]),
];

/// The `Data` of QMP event `name` as a viewer reads it: without the members
/// that name a network client or listener.
///
/// ```
/// # use serde_json::json;
/// let data = json!({
///     "client": {
///         "host": "198.51.100.7",
///         "service": "50112",
///         "family": "ipv4",
///         "websocket": true,
///     },
///     "server": {
///         "host": "127.0.0.1",
///         "service": "5900",
///         "family": "ipv4",
///         "websocket": false,
///         "auth": "none",
///     },
/// });
/// assert_eq!(qrab_redfish::viewer_data("VNC_CONNECTED", &data), json!({}));
/// let reset = json!({
///     "guest": false,
///     "reason": "host-qmp-system-reset",
/// });
/// assert_eq!(qrab_redfish::viewer_data("RESET", &reset), reset);
/// ```
pub fn viewer_data(name: &str, data: &Value) -> Value {
    let mut data = data.clone();
    let members = CLIENT_MEMBERS
        .iter()
        .find_map(|(event, members)| (*event == name).then_some(*members));
    if let (Some(members), Some(object)) = (members, data.as_object_mut()) {
        for member in members {
            object.remove(*member);
        }
    }
    data
}

fn oem(event: &VmEvent, epoch: Option<&str>, payload: Payload) -> Value {
    let data = match payload {
        Payload::Included => event.data.clone(),
        Payload::Redacted => viewer_data(&event.event, &event.data),
    };
    json!({
        "Qrab": {
            "@odata.type": "#QrabEvent.v1_0_0.QrabEvent",
            "Sequence": event.seq,
            "Epoch": epoch,
            "Event": event.event,
            "Data": data,
            "Truncated": event.truncated,
        },
    })
}

/// One `LogEntry` as an admin reads it; `epoch` is the page's
/// [`pod::EventPage::epoch`].
pub fn log_entry_json(event: &VmEvent, epoch: Option<&str>) -> Value {
    log_entry(event, epoch, Payload::Included)
}

fn log_entry(event: &VmEvent, epoch: Option<&str>, payload: Payload) -> Value {
    json!({
        "@odata.id": format!("{LOG}/Entries/{}", event.seq),
        "@odata.type": "#LogEntry.v1_17_0.LogEntry",
        "Id": event.seq.to_string(),
        "Name": "QMP event",
        "EntryType": "Oem",
        "OemRecordFormat": "QAPI",
        "Created": event_time(event),
        "Severity": severity(&event.event),
        "Message": event.event,
        "Oem": oem(event, epoch, payload),
    })
}

async fn log_entries(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    let who = principal(&app, &headers).await?;
    let payload = Payload::for_role(who.role);
    let page = app.control.events(None, pod::EVENT_PAGE_LIMIT);
    Ok(Resource(collection(
        &format!("{LOG}/Entries"),
        "LogEntryCollection",
        "QMP event log entries",
        page.events
            .iter()
            .map(|event| log_entry(event, page.epoch.as_deref(), payload))
            .collect(),
    )))
}

async fn log_entry_by_id(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Resource<Value>, Failure> {
    let who = principal(&app, &headers).await?;
    let seq: u64 = id.parse().map_err(|_| Failure::not_found())?;
    let page = app.control.events(Some(seq.saturating_sub(1)), 1);
    page.events
        .first()
        .filter(|event| event.seq == seq)
        .map(|event| {
            Resource(log_entry(
                event,
                page.epoch.as_deref(),
                Payload::for_role(who.role),
            ))
        })
        .ok_or_else(Failure::not_found)
}

/// The current time in Unix milliseconds: the crate's one reading of the
/// system clock.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The current time in whole Unix seconds, from `now_ms`.
pub fn now_secs() -> u64 {
    now_ms() / 1000
}

async fn ready(State(app): State<AppState>) -> StatusCode {
    let probe = bounded(&app, MANAGER_READ_TIMEOUT, app.control.probe(false));
    if probe.await.is_some() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}
