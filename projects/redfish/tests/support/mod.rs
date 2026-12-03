//! Fixtures shared by the Redfish API tests.
#![allow(dead_code, unused_imports)]
pub use axum::{
    body::Body,
    http::{Request, StatusCode},
};
pub use qrab_redfish::{AppState, auth};
pub use serde_json::{Value, json};
pub use std::{sync::Arc, time::Duration};
pub use tokio::sync::Semaphore;
pub use tower::ServiceExt;

/// The fixture's local admin account.
pub const ADMIN: &str = "admin";

/// The fixture's local viewer account.
pub const VIEWER: &str = "viewer";

/// The password of both accounts.
pub const PASSWORD: &str = "test-only-password";

pub const STATE_ID: &str = "0f0e0d0c-0b0a-4908-8706-050403020100";

pub const PORTAL: &str = "192.0.2.10:3260";

pub struct Fixture {
    pub app: AppState,
    pub receiver: Option<manager::pod::ControlReceiver>,
    pub config: manager::pod::Config,
    pub _dir: tempfile_dir::Dir,
}

/// A tiny tempdir so the test needs no extra dependency.
pub mod tempfile_dir {
    pub struct Dir(pub std::path::PathBuf);
    impl Dir {
        pub fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "qrab-redfish-{}-{}",
                std::process::id(),
                uuid_like()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    fn uuid_like() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// The local accounts ADMIN and VIEWER, both with PASSWORD, hashed once per
/// test binary.
pub fn accounts_file() -> &'static str {
    static FILE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    FILE.get_or_init(|| {
        let account = |name, role| {
            let file: Value =
                serde_json::from_str(&auth::account_file(name, role, PASSWORD).unwrap()).unwrap();
            file["accounts"][0].clone()
        };
        json!({"accounts": [account(ADMIN, auth::Role::Admin), account(VIEWER, auth::Role::Viewer)]})
            .to_string()
    })
}

/// A new Redfish session of the local account `user`: its X-Auth-Token.
pub async fn login(app: &AppState, user: &str) -> String {
    session(app, user).await.0
}

/// A new Redfish session of the local account `user`: its X-Auth-Token and
/// its resource.
pub async fn session(app: &AppState, user: &str) -> (String, String) {
    let body = json!({"UserName": user, "Password": PASSWORD}).to_string();
    let (status, headers, view) = call(
        app,
        "POST",
        "/redfish/v1/SessionService/Sessions",
        None,
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    (
        headers["x-auth-token"].to_str().unwrap().to_owned(),
        headers["location"].to_str().unwrap().to_owned(),
    )
}

/// An `Authorization: Basic` value.
pub fn basic(user: &str, password: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
    )
}

/// A request with Basic credentials and `headers`; POSTs send `{}`.
pub async fn basic_call(
    app: &AppState,
    method: &str,
    path: &str,
    user: &str,
    password: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", basic(user, password));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = if method == "POST" { "{}" } else { "" };
    let response = qrab_redfish::router(app.clone())
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, value)
}

pub fn fixture() -> Fixture {
    let dir = tempfile_dir::Dir::new();
    let config: manager::pod::Config = serde_json::from_value(json!({
        "name":"redfish-vm","kernel":"/unused","cpus":2,"memory_mib":1536,"runtime_dir":dir.0,
        "state_id":STATE_ID,
        "iscsi_disks":[{"id":"root","portal":PORTAL,"target":"iqn.2026-11.dev.qrab:qrab.test.disk",
            "initiator_name":"iqn.2026-11.dev.qrab:qrab.vm.x","username":"chap-user",
            "password_file":"/run/qrab-auth/root/password"}]
    }))
    .unwrap();
    let (control, receiver) =
        manager::pod::control_channel_for(&config, manager::pod::Deployment::default());
    let accounts = dir.0.join("accounts.json");
    std::fs::write(&accounts, accounts_file()).unwrap();
    let authenticator = auth::Authenticator::default();
    let authenticator = authenticator.with_local_accounts(&accounts).unwrap();
    Fixture {
        app: AppState {
            auth: Arc::new(authenticator),
            control: manager::pod::Backend::Local(control),
            manager_calls: Arc::new(Semaphore::new(qrab_redfish::MANAGER_CALLS)),
            streams: Arc::new(qrab_redfish::Streams::new(2)),
            requests: Arc::new(Semaphore::new(32)),
            exporter: Default::default(),
        },
        receiver: Some(receiver),
        config,
        _dir: dir,
    }
}

pub fn write_status(config: &manager::pod::Config, phase: &str, run_state: &str) {
    std::fs::write(
        config.runtime_dir.join("status.json"),
        serde_json::to_vec(&json!({
            "phase":phase,"ready":run_state=="running","manager_pid":1,"manager_start_ticks":1,
            "qemu_pid":2,"qemu_start_ticks":2,"qemu_version":[11,1,3],"run_state":run_state,
            "observed_unix_ms":0,"exit_code":null,"detail":null
        }))
        .unwrap(),
    )
    .unwrap();
}

/// The SSE id (and Event `Id`) of the fixture manager's event `seq`.
pub fn sse_id(fixture: &Fixture, seq: u64) -> String {
    let epoch = fixture.app.control.events(None, 1).epoch;
    format!("{}.{seq}", epoch.expect("a manager's events have an epoch"))
}

pub fn record(fixture: &Fixture, name: &str, data: Value) {
    fixture.receiver.as_ref().unwrap().record_event(
        serde_json::from_value(json!({
            "event":name,"data":data,"timestamp":{"seconds":1_700_000_000,"microseconds":250_000}
        }))
        .unwrap(),
    );
}

pub async fn call(
    app: &AppState,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    let request = match token {
        Some(token) => request.header("x-auth-token", token),
        None => request,
    };
    let response = qrab_redfish::router(app.clone())
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, headers, value)
}

pub fn assert_error(body: &Value, message_id: &str) {
    let info = &body["error"]["@Message.ExtendedInfo"][0];
    assert_eq!(
        info["MessageId"],
        format!("Base.1.18.{message_id}"),
        "{body}"
    );
    assert_eq!(info["@odata.type"], "#Message.v1_2_0.Message");
    assert!(
        body["error"]["code"]
            .as_str()
            .unwrap()
            .starts_with("Base.1.18.")
    );
    assert!(body["error"]["message"].is_string());
}

pub const SYSTEM_PATH: &str = "/redfish/v1/Systems/1";

pub const RESET: &str = "/redfish/v1/Systems/1/Actions/ComputerSystem.Reset";

/// Open the SSE stream as a viewer, optionally resuming after `last`.
pub async fn open_stream(app: &AppState, last: Option<&str>) -> axum::body::BodyDataStream {
    let mut request = Request::builder()
        .uri("/redfish/v1/EventService/SSE")
        .header("x-auth-token", login(app, VIEWER).await);
    if let Some(last) = last {
        request = request.header("last-event-id", last);
    }
    let response = qrab_redfish::router(app.clone())
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().into_data_stream()
}

/// SSE frames as (`id`, decoded `data`), read until one carries `until` as its id.
pub async fn frames_until(
    body: &mut axum::body::BodyDataStream,
    until: &str,
) -> Vec<(Option<String>, Value)> {
    use futures_util::StreamExt;
    let mut text = String::new();
    let complete = tokio::time::timeout(Duration::from_secs(5), async {
        while !text.contains(&format!("id: {until}\n")) {
            let chunk = body.next().await.unwrap().unwrap();
            text.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    })
    .await;
    assert!(complete.is_ok(), "no SSE frame with id {until}: {text}");
    text.split("\n\n")
        .filter_map(|frame| {
            let data = frame.lines().find_map(|line| line.strip_prefix("data: "))?;
            let id = frame
                .lines()
                .find_map(|line| line.strip_prefix("id: "))
                .map(str::to_string);
            Some((id, serde_json::from_str(data).unwrap()))
        })
        .collect()
}

pub fn message_id(data: &Value) -> &Value {
    &data["Events"][0]["MessageId"]
}

/// Open the SSE stream at `uri`, optionally with a Last-Event-ID header.
pub async fn open_stream_at(
    app: &AppState,
    uri: &str,
    last: Option<&str>,
) -> axum::response::Response {
    let mut request = Request::builder()
        .uri(uri)
        .header("x-auth-token", login(app, VIEWER).await);
    if let Some(last) = last {
        request = request.header("last-event-id", last);
    }
    qrab_redfish::router(app.clone())
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

/// A fake manager control socket: answers each operation in `replies`,
/// refuses unknown ones and never answers the `silent` ones, whose requests it
/// counts.
pub fn fake_control(
    listener: tokio::net::UnixListener,
    replies: std::collections::BTreeMap<&'static str, Value>,
    silent: &'static [&'static str],
) -> (
    tokio::task::JoinHandle<()>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let replies = Arc::new(replies);
    let unanswered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = unanswered.clone();
    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let replies = replies.clone();
            let seen = seen.clone();
            tokio::spawn(async move {
                fake_connection(stream, &replies, silent, &seen, Duration::ZERO).await;
            });
        }
    });
    (server, unanswered)
}

/// A fake manager control socket like [`fake_control`] that answers each
/// request after `delay` and records the most connections it had open at
/// once.
pub fn counting_control(
    listener: tokio::net::UnixListener,
    replies: std::collections::BTreeMap<&'static str, Value>,
    delay: Duration,
) -> (
    tokio::task::JoinHandle<()>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let replies = Arc::new(replies);
    let open = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let most = peak.clone();
    let server = tokio::spawn(async move {
        let unanswered = Arc::new(AtomicUsize::new(0));
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            most.fetch_max(open.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            let (replies, open, unanswered) = (replies.clone(), open.clone(), unanswered.clone());
            tokio::spawn(async move {
                fake_connection(stream, &replies, &[], &unanswered, delay).await;
                open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    (server, peak)
}

/// One connection of a fake control socket, until the client closes it.
async fn fake_connection(
    stream: tokio::net::UnixStream,
    replies: &std::collections::BTreeMap<&'static str, Value>,
    silent: &[&str],
    unanswered: &std::sync::atomic::AtomicUsize,
    delay: Duration,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut stream = BufReader::new(stream);
    let operations: Vec<&str> = replies.keys().chain(silent).copied().collect();
    let hello = json!({"protocol":"qrab-control","version":1,"vm":"test",
        "operations":operations})
    .to_string()
        + "\n";
    stream.get_mut().write_all(hello.as_bytes()).await.unwrap();
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let request: Value = serde_json::from_str(&line).unwrap();
        let op = request["op"].as_str().unwrap();
        if silent.contains(&op) {
            unanswered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            continue;
        }
        tokio::time::sleep(delay).await;
        // Hardware inventory and boot reads are optional for Systems/1.
        let reply = match replies.get(op) {
            Some(result) => json!({"v":1,"id":request["id"],"result":result}),
            None => json!({"v":1,"id":request["id"],
                "error":{"code":"unavailable","message":"not in this fixture"}}),
        };
        let reply = reply.to_string() + "\n";
        if stream.get_mut().write_all(reply.as_bytes()).await.is_err() {
            return;
        }
    }
}

pub const GUEST_MAC: &str = "02:00:00:00:00:01";

pub const GUEST_IP: &str = "198.51.100.7";

pub async fn scrape(
    app: &AppState,
    method: &str,
    path: &str,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let response = qrab_redfish::metrics_router(app.clone())
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

pub type Sample = (String, Vec<(String, String)>, f64);

/// A strict reader for the Prometheus text format subset the exporter emits:
/// every line is HELP, TYPE or a sample of a family already typed.
pub fn parse_exposition(text: &str) -> Vec<Sample> {
    fn metric_name(name: &str) -> bool {
        let mut bytes = name.bytes();
        bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_' || b == b':')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':')
    }
    assert!(text.ends_with('\n'), "exposition ends with a newline");
    let mut types = std::collections::BTreeMap::new();
    let mut helped = std::collections::BTreeSet::new();
    let mut samples = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# HELP ") {
            let (name, help) = rest.split_once(' ').expect(line);
            assert!(metric_name(name) && !help.is_empty(), "{line}");
            assert!(helped.insert(name.to_owned()), "duplicate HELP: {line}");
            continue;
        }
        if let Some(rest) = line.strip_prefix("# TYPE ") {
            let (name, kind) = rest.split_once(' ').expect(line);
            assert!(metric_name(name) && helped.contains(name), "{line}");
            assert!(matches!(kind, "gauge" | "counter"), "{line}");
            assert!(
                types.insert(name.to_owned(), kind.to_owned()).is_none(),
                "{line}"
            );
            continue;
        }
        assert!(
            !line.starts_with('#') && !line.is_empty(),
            "unexpected line {line:?}"
        );
        let (series, value) = line.rsplit_once(' ').expect(line);
        let value: f64 = value.parse().expect(line);
        let (name, labels) = match series.split_once('{') {
            None => (series, Vec::new()),
            Some((name, rest)) => {
                let body = rest.strip_suffix('}').expect(line);
                let mut labels = Vec::new();
                let mut chars = body.chars().peekable();
                while chars.peek().is_some() {
                    let key: String = chars.by_ref().take_while(|c| *c != '=').collect();
                    assert!(metric_name(&key) && !key.contains(':'), "{line}");
                    assert_eq!(chars.next(), Some('"'), "{line}");
                    let mut value = String::new();
                    loop {
                        match chars.next().expect(line) {
                            '"' => break,
                            '\\' => match chars.next().expect(line) {
                                'n' => value.push('\n'),
                                c @ ('\\' | '"') => value.push(c),
                                other => panic!("bad escape {other} in {line}"),
                            },
                            c => value.push(c),
                        }
                    }
                    labels.push((key, value));
                    match chars.next() {
                        None => break,
                        Some(',') => {}
                        Some(other) => panic!("unexpected {other} in {line}"),
                    }
                }
                (name, labels)
            }
        };
        let kind = types
            .get(name)
            .unwrap_or_else(|| panic!("untyped sample {line}"));
        if kind == "counter" {
            assert!(name.ends_with("_total"), "{line}");
            assert!(value >= 0.0, "{line}");
        }
        samples.push((name.to_owned(), labels, value));
    }
    samples
}

pub fn sensitive(value: &str) -> bool {
    let mac = |sep: char| {
        let parts: Vec<_> = value.split(sep).collect();
        parts.len() == 6
            && parts
                .iter()
                .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    value.contains('/')
        || value.contains(':')
        || ["iqn.", "eui.", "naa."]
            .iter()
            .any(|p| value.to_ascii_lowercase().starts_with(p))
        || value.parse::<std::net::IpAddr>().is_ok()
        || mac(':')
        || mac('-')
}

pub fn label_set<'a>(samples: &'a [Sample], key: &str) -> std::collections::BTreeSet<&'a str> {
    samples
        .iter()
        .flat_map(|(_, labels, _)| labels.iter())
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .collect()
}

pub async fn session_call(
    app: &AppState,
    method: &str,
    path: &str,
    session: &str,
) -> (StatusCode, Value) {
    let response = qrab_redfish::router(app.clone())
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("x-auth-token", session)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}
