use anyhow::{Context, Result};
use futures::StreamExt;
use k8s_openapi::api::core::v1::Pod;
use kube::{
    Client, ResourceExt,
    api::{Api, Patch, PatchParams},
    runtime::{WatchStreamExt, reflector, watcher},
};
use qrab_node_agent::{
    PLUMBED_CONDITION, SOCKET_DIR, SOCKET_NAME,
    anchor::{Anchor, DhcpWorker},
    authz,
    plan::NicPlan,
    process::SocketPeer,
    sys, wire,
};
use std::{
    collections::HashMap,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// A plumbed anchor is re-verified this often; an unplumbed one every pass.
const REVERIFY: Duration = Duration::from_secs(60);

#[cfg(test)]
#[path = "status_tests.rs"]
mod status_tests;

fn log(event: &str, detail: serde_json::Value) {
    eprintln!("{}", serde_json::json!({"event": event, "detail": detail}));
}

#[derive(Clone)]
struct Plumbed {
    anchor: Arc<Anchor>,
    verified_at: Instant,
    summary: String,
}

struct Agent {
    proc_root: PathBuf,
    store: reflector::Store<Pod>,
    /// Anchor UID → the namespace last plumbed and when it was verified.
    plumbed: Mutex<HashMap<String, Plumbed>>,
    /// Anchor UID → the condition last written (status, message).
    reported: Mutex<HashMap<String, (bool, String)>>,
    /// One grant at a time, so two grants cannot both pass the busy check.
    /// Queues in flight (sent, not yet received) show in no fdinfo: the
    /// check sees only queues a process holds.
    granting: Mutex<()>,
    /// Anchor UID → its namespace-bound DHCP responder.
    dhcp: Mutex<HashMap<String, DhcpWorker>>,
    /// Pods of the VM namespace on every node: the anchors' conditions are
    /// written through it.
    api: Api<Pod>,
}

impl Agent {
    fn remember_applied(&self, uid: String, ready: Plumbed) -> String {
        let summary = ready.summary.clone();
        let mut plans = self.plumbed.lock().unwrap();
        plans.insert(uid, ready);
        summary
    }

    fn ready_anchor(&self, pod: &Pod) -> Result<Arc<Anchor>, String> {
        self.ready_plan(pod).map(|ready| ready.anchor)
    }

    fn ready_plan(&self, pod: &Pod) -> Result<Plumbed, String> {
        let uid = pod.uid().ok_or("Pod has no UID")?;
        let ready = self
            .plumbed
            .lock()
            .unwrap()
            .get(&uid)
            .cloned()
            .ok_or("NIC is not plumbed yet")?;
        let anchor = &ready.anchor;
        anchor.ensure_for(pod).map_err(|e| e.to_string())?;
        if !self
            .dhcp
            .lock()
            .unwrap()
            .get(&uid)
            .is_some_and(|worker| worker.serves(anchor))
        {
            return Err("NIC DHCP responder is not running".into());
        }
        Ok(ready)
    }

    fn invalidate_ready(&self, uid: &str) {
        self.plumbed.lock().unwrap().remove(uid);
        // A process can restart while its namespace stays the same. Keep
        // its responder until the replacement context identifies the
        // namespace; matching healthy sockets can then be reused. `plumb`
        // retires the worker of a changed namespace, `reconcile` that of a
        // gone Pod.
    }

    fn anchor_for(&self, pod: &Pod) -> Result<Arc<Anchor>, String> {
        Anchor::find(&self.proc_root, pod)
            .map(Arc::new)
            .map_err(|e| e.to_string())
    }

    /// The Pod with UID `uid` in this agent's watch.
    fn pod(&self, uid: &str) -> Option<Arc<Pod>> {
        self.store
            .state()
            .into_iter()
            .find(|p| p.uid().as_deref() == Some(uid))
    }

    fn plumb(&self, pod: &Pod) -> Result<Plumbed, String> {
        let uid = pod.uid().ok_or("Pod has no UID")?;
        let plan = NicPlan::for_anchor(pod)?;
        let anchor = self.anchor_for(pod)?;
        let resolver = sys::pod_resolver(anchor.process());
        let summary = format!("tap {} routes {}", plan.tap, plan.guest_ip);
        let (tap, guest_mac, guest_ip) = (plan.tap.clone(), plan.guest_mac.clone(), plan.guest_ip);
        // The gateway is the guest's DNS server only while `apply` forwards
        // its DNS, which needs an IPv4 nameserver.
        let dns = resolver.map(|_| qrab_node_agent::GUEST_GATEWAY);
        let summary = match dns {
            Some(_) => summary,
            None => format!("{summary}, without DNS (no IPv4 nameserver)"),
        };
        let mtu = sys::in_namespace(anchor.namespace().map_err(|e| e.to_string())?, move || {
            sys::apply(&plan, resolver)
        })
        .map_err(|e| e.to_string())?;
        let lease = qrab_node_agent::dhcp::Lease {
            mac: qrab_node_agent::dhcp::mac(&guest_mac).ok_or("bad guest MAC")?,
            ip: guest_ip,
            seconds: 86400,
            dns,
            mtu: u16::try_from(mtu).ok(),
        };
        // The socket belongs to the namespace; the offered lease belongs
        // to the applied plan. Refresh the latter without rebinding port 67.
        let mut workers = self.dhcp.lock().unwrap();
        if workers
            .get(&uid)
            .is_some_and(|worker| !worker.serves(&anchor))
        {
            workers.remove(&uid);
        }
        match workers.entry(uid) {
            std::collections::hash_map::Entry::Occupied(slot) => slot.get().update(lease),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let worker = DhcpWorker::new(&anchor, lease);
                sys::serve_dhcp(
                    anchor.namespace().map_err(|e| e.to_string())?,
                    tap,
                    worker.lease(),
                    worker.stop_flag(),
                )
                .map_err(|e| e.to_string())?;
                slot.insert(worker);
            }
        }
        anchor.ensure_for(pod).map_err(|e| e.to_string())?;
        Ok(Plumbed {
            summary,
            anchor,
            verified_at: Instant::now(),
        })
    }

    fn grant(&self, stream: &UnixStream) -> Result<String, String> {
        let peer = SocketPeer::capture(stream).map_err(|e| e.to_string())?;
        let (process, uid) = peer.process(&self.proc_root).map_err(|e| e.to_string())?;
        let pid = process.pid();
        // Only a VM Pod may hold a connection slot while its request is read.
        authz::vm_owner(self.pod(&uid).as_deref()).map_err(|r| r.to_string())?;
        let request = wire::read_request(stream).map_err(|e| e.to_string())?;
        if process.pod_uid().map_err(|e| e.to_string())? != uid {
            return Err("socket peer changed Pod while the request was read".into());
        }
        peer.ensure_alive().map_err(|e| e.to_string())?;
        let pods = self.store.state();
        let requester = pods
            .iter()
            .find(|p| p.uid().as_deref() == Some(uid.as_str()));
        if request.op == wire::Op::Kvm {
            authz::authorize_kvm(requester.map(|p| p.as_ref())).map_err(|r| r.to_string())?;
            let kvm = sys::open_kvm().map_err(|e| format!("{}: {e}", sys::KVM))?;
            wire::send_kvm(stream, &kvm).map_err(|e| e.to_string())?;
            return Ok(format!("pid {pid} of Pod {uid} received {}", sys::KVM));
        }
        let anchor = authz::select_anchor(
            requester.map(|p| p.as_ref()),
            &request.nic,
            pods.iter().map(|p| p.as_ref()),
        )
        .map_err(|r| r.to_string())?;
        let anchor_uid = anchor.uid().unwrap_or_default();
        if request.op == wire::Op::Probe {
            let ready = self.ready_anchor(anchor)?;
            wire::send_probe(stream, &ready.token()).map_err(|e| e.to_string())?;
            return Ok(format!(
                "pid {pid}: NIC {:?} is served by anchor {anchor_uid}",
                request.nic
            ));
        }
        let plan = NicPlan::for_anchor(anchor)?;
        let _one = self.granting.lock().unwrap();
        let ready = self.ready_anchor(anchor)?;
        let holders = sys::tap_holders(&self.proc_root, &plan.tap);
        if !holders.is_empty() {
            return Err(format!(
                "tap {} is already held by pid {holders:?}",
                plan.tap
            ));
        }
        let (tap, queues) = (plan.tap.clone(), request.queues);
        let taps = sys::in_namespace(ready.namespace().map_err(|e| e.to_string())?, move || {
            sys::open_tap_queues(&tap, queues)
        })
        .map_err(|e| e.to_string())?;
        let vhosts = sys::open_vhost(queues).map_err(|e| e.to_string())?;
        ready.ensure_for(anchor).map_err(|e| e.to_string())?;
        wire::send_grant(stream, &plan.tap, &ready.token(), &taps, &vhosts)
            .map_err(|e| e.to_string())?;
        Ok(format!(
            "pid {pid} received {queues} queue(s) of {} for NIC {:?}",
            plan.tap, request.nic
        ))
    }
}

/// Bind a delayed local outcome to the exact Pod snapshot observed. A
/// same-name replacement or a newer status update must reject the whole patch.
async fn write_condition(
    pods: &Api<Pod>,
    pod: &Pod,
    condition: serde_json::Value,
) -> Result<(), String> {
    let uid = pod
        .metadata
        .uid
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or("Pod has no UID")?;
    let version = pod
        .metadata
        .resource_version
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or("Pod has no resourceVersion")?;
    let patch = Patch::Strategic(serde_json::json!({
        "metadata": {"uid":uid, "resourceVersion":version},
        "status": {"conditions": [condition]},
    }));
    pods.patch_status(&pod.name_any(), &PatchParams::default(), &patch)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

async fn report(agent: &Agent, pod: &Pod, outcome: &Result<String, String>) {
    let (Some(uid), name) = (pod.uid(), pod.name_any()) else {
        return;
    };
    let (ok, message) = match outcome {
        Ok(summary) => (true, summary.clone()),
        Err(error) => (false, error.clone()),
    };
    if agent.reported.lock().unwrap().get(&uid) == Some(&(ok, message.clone())) {
        return;
    }
    let condition = serde_json::json!({
        "type": PLUMBED_CONDITION,
        "status": if ok { "True" } else { "False" },
        "reason": if ok { "Plumbed" } else { "NotPlumbed" },
        "message": message,
        "lastTransitionTime": k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(k8s_openapi::jiff::Timestamp::now()),
    });
    match write_condition(&agent.api, pod, condition).await {
        Ok(_) => {
            log(
                "reported",
                serde_json::json!({"pod": name, "plumbed": ok, "message": message}),
            );
            agent.reported.lock().unwrap().insert(uid, (ok, message));
        }
        Err(error) => log(
            "report_failed",
            serde_json::json!({"pod": name, "error": error.to_string()}),
        ),
    }
}

async fn reconcile(agent: &Arc<Agent>) {
    let anchors: Vec<_> = agent
        .store
        .state()
        .into_iter()
        .filter(|p| authz::is_tap_anchor(p))
        .collect();
    for pod in &anchors {
        let uid = pod.uid().unwrap_or_default();
        let cached = agent.plumbed.lock().unwrap().get(&uid).cloned();
        let current = agent.ready_anchor(pod);
        let fresh = current.is_ok()
            && cached
                .as_ref()
                .is_some_and(|ready| ready.verified_at.elapsed() < REVERIFY);
        if let Err(reason) = &current {
            agent.invalidate_ready(&uid);
            if cached.is_some() {
                report(agent, pod, &Err(format!("{reason}; plumbing is pending"))).await;
            }
        }
        if fresh {
            // A previous status PATCH may have conflicted or failed after
            // successful kernel work. Retry from this current watch snapshot
            // without repeating plumbing or waiting for the reverify interval.
            if let Some(ready) = cached {
                report(agent, pod, &Ok(ready.summary)).await;
            }
            continue;
        }
        let worker = agent.clone();
        let target = pod.clone();
        let outcome = tokio::task::spawn_blocking(move || worker.plumb(&target))
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        let outcome = outcome.map(|ready| agent.remember_applied(uid.clone(), ready));
        if let Err(error) = &outcome {
            agent.invalidate_ready(&uid);
            log(
                "plumb_failed",
                serde_json::json!({"pod":pod.name_any(),"error":error}),
            );
        }
        report(agent, pod, &outcome).await;
    }
    let live: Vec<String> = anchors.iter().filter_map(|p| p.uid()).collect();
    // A responder's socket pins its anchor's namespace: stop those of gone anchors.
    agent
        .dhcp
        .lock()
        .unwrap()
        .retain(|uid, _| live.contains(uid));
    agent
        .plumbed
        .lock()
        .unwrap()
        .retain(|uid, _| live.contains(uid));
    agent
        .reported
        .lock()
        .unwrap()
        .retain(|uid, _| live.contains(uid));
}

/// Control connections served at once; see [`serve`].
const CONTROL_CONCURRENCY: usize = 16;

async fn serve(agent: Arc<Agent>, socket: PathBuf) -> Result<()> {
    std::fs::create_dir_all(socket.parent().context("socket path has no directory")?)?;
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket)?;
    // VM managers run unprivileged; access control is the peer check.
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666))?;
    log("listening", serde_json::json!(socket));
    let slots = Arc::new(tokio::sync::Semaphore::new(CONTROL_CONCURRENCY));
    let mut turned_away: u64 = 0;
    loop {
        let (stream, _) = listener.accept().await?;
        // Each connection holds a blocking thread for up to its request
        // deadline; past the bound, refuse at once instead of queueing behind
        // slow peers (managers retry). Plumbing shares the blocking pool.
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            turned_away += 1;
            if turned_away.is_power_of_two() {
                log("busy", serde_json::json!({"turned_away": turned_away}));
            }
            drop(stream);
            continue;
        };
        let agent = agent.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let stream = match stream
                .into_std()
                .and_then(|s| s.set_nonblocking(false).map(|()| s))
            {
                Ok(stream) => stream,
                Err(error) => return log("accept_failed", serde_json::json!(error.to_string())),
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            match agent.grant(&stream) {
                Ok(summary) => log("granted", serde_json::json!(summary)),
                Err(error) => {
                    log("refused", serde_json::json!(error));
                    let _ = wire::send_refusal(&stream, &error);
                }
            }
        });
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => {}
        ["request", nic] | ["request", nic, _] => {
            // Diagnostic client: what a VM's manager would receive.
            let queues = args
                .get(2)
                .map_or(Ok(1), |q| q.parse())
                .context("queues must be 1..=8")?;
            let grant = wire::request(&Path::new(SOCKET_DIR).join(SOCKET_NAME), nic, queues)?;
            println!(
                "{}",
                serde_json::json!({"tap": grant.tap, "taps": grant.taps.len(), "vhosts": grant.vhosts.len()})
            );
            return Ok(());
        }
        _ => anyhow::bail!(
            "usage: qrab-node-agent (configure with NODE_NAME, QRAB_NAMESPACE, QRAB_NODE_AGENT_PROC)\n       qrab-node-agent request NIC [QUEUES]"
        ),
    }
    let node =
        std::env::var("NODE_NAME").context("NODE_NAME (the downward-API node name) is required")?;
    let namespace = std::env::var("QRAB_NAMESPACE").unwrap_or_else(|_| "qrab".into());
    let proc_root =
        PathBuf::from(std::env::var("QRAB_NODE_AGENT_PROC").unwrap_or_else(|_| "/proc".into()));
    qrab_node_agent::process::check_peer_support()
        .context("qrab-node-agent socket peer identity support")?;
    if let Err(error) = sys::check_devices() {
        log("devices_unavailable", serde_json::json!(error));
        anyhow::bail!(error);
    }
    let pods: Api<Pod> = Api::namespaced(Client::try_default().await?, &namespace);
    let (store, writer) = reflector::store();
    let config = watcher::Config::default()
        .fields(&format!("spec.nodeName={node}"))
        .labels("app.kubernetes.io/name=qrab");
    let changed = Arc::new(tokio::sync::Notify::new());
    let events = reflector(writer, watcher(pods.clone(), config))
        .default_backoff()
        .touched_objects();
    let notify = changed.clone();
    tokio::spawn(events.for_each(move |event| {
        if let Err(error) = event {
            log("watch_error", serde_json::json!(error.to_string()));
        }
        notify.notify_one();
        std::future::ready(())
    }));
    store
        .wait_until_ready()
        .await
        .context("pod watch never synced")?;
    log(
        "started",
        serde_json::json!({"node": node, "namespace": namespace, "kvm": Path::new(sys::KVM).exists()}),
    );
    let agent = Arc::new(Agent {
        proc_root,
        store,
        plumbed: Mutex::default(),
        reported: Mutex::default(),
        granting: Mutex::default(),
        dhcp: Mutex::default(),
        api: pods.clone(),
    });
    let mut server = tokio::spawn(serve(
        agent.clone(),
        Path::new(SOCKET_DIR).join(SOCKET_NAME),
    ));
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            _ = changed.notified() => {}
            _ = tick.tick() => {}
            _ = term.recv() => return Ok(()),
            result = &mut server => {
                return result?.context("socket server stopped");
            }
        }
        reconcile(&agent).await;
    }
}
