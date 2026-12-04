use anyhow::Result;
use anyhow::{Context as _, ensure};
use axum::{Router, routing::get};
use futures::StreamExt;
use k8s_openapi::api::core::v1::{ConfigMap, PersistentVolumeClaim, Pod};
use kube::{
    Api, Client,
    runtime::{Controller, watcher},
};
use qrab_operator::{
    api::VirtualMachine, context::Context, controller, resources::pinned_repository,
    settings::Settings,
};
use std::sync::Arc;

/// The VM controller's health listener, which `probe-health` checks.
const HEALTH_ADDRESS: &str = "127.0.0.1:8081";

const USAGE: &str = concat!(
    "usage: qrab-operator <",
    "run|",
    "crd|",
    "image-crd|",
    "dashboard-update-policy>",
);

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.as_slice() == ["probe-health"] {
        return probe_health().await;
    }
    if args.as_slice() == ["crd"] {
        println!(
            "{}",
            serde_json::to_string_pretty(&qrab_operator::api::crd())?
        );
        return Ok(());
    }
    if args.as_slice() == ["image-crd"] {
        println!(
            "{}",
            serde_json::to_string_pretty(&qrab_operator::image::crd())?
        );
        return Ok(());
    }
    if args.as_slice() == ["dashboard-update-policy"] {
        println!(
            "{}",
            serde_json::to_string_pretty(&qrab_operator::api::dashboard_update_policy())?
        );
        return Ok(());
    }
    if args.as_slice() == ["run"] {
        return run().await;
    }
    anyhow::bail!(USAGE)
}

/// `qrab-operator run`: the VM controller.
async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_target(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "qrab_operator=info,kube=warn".into()),
        )
        .init();
    let vm_image = std::env::var("QRAB_VM_IMAGE").context("QRAB_VM_IMAGE is required")?;
    ensure!(
        pinned_repository(&vm_image).is_some(),
        "QRAB_VM_IMAGE must pin the manager image by digest: <registry>/<path>@sha256:<digest>"
    );
    let namespace = std::env::var("QRAB_NAMESPACE").unwrap_or_else(|_| "qrab".into());
    let settings = Settings {
        namespace,
        vm_image,
    };
    let client = Client::try_default().await?;
    let vms: Api<VirtualMachine> = Api::namespaced(client.clone(), &settings.namespace);
    vms.list(&kube::api::ListParams::default().limit(1))
        .await
        .context("list VirtualMachines (install CRD and RBAC first)")?;
    let pods: Api<Pod> = Api::namespaced(client.clone(), &settings.namespace);
    let configs: Api<ConfigMap> = Api::namespaced(client.clone(), &settings.namespace);
    let claims: Api<PersistentVolumeClaim> = Api::namespaced(client.clone(), &settings.namespace);
    let disks =
        qrab_operator::provision::DiskBackend::from_env(|name| std::env::var(name).ok()).await?;
    let ctx = Arc::new(Context {
        client,
        settings,
        disks,
    });
    let controller = Controller::new(vms, watcher::Config::default())
        .owns(
            pods,
            watcher::Config::default().labels("app.kubernetes.io/name=qrab"),
        )
        .owns(
            configs,
            watcher::Config::default().labels("app.kubernetes.io/name=qrab"),
        )
        // CSI binding and resize progress reach the disk's status promptly.
        .watches(
            claims,
            watcher::Config::default().labels("app.kubernetes.io/name=qrab"),
            |claim| controller::claim_vm(&claim),
        );
    let controller = controller
        .run(controller::reconcile, controller::error_policy, ctx.clone())
        .for_each(|result| async move {
            use kube::runtime::controller::Error as Event;
            match result {
                Ok(_) => {}
                // A child's event for a VM that is already gone: expected
                // after every deletion.
                Err(Event::ObjectNotFound(vm)) => {
                    tracing::debug!(%vm, "event for a deleted VM");
                }
                // error_policy has logged it with the VM's name.
                Err(Event::ReconcilerFailed(..)) => {}
                Err(error) => tracing::warn!(%error, "controller event failed"),
            }
        });
    let listener = tokio::net::TcpListener::bind(HEALTH_ADDRESS).await?;
    let server = axum::serve(
        listener,
        Router::new().route("/healthz", get(|| async { "ok" })),
    );
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let orphan_context = ctx.clone();
    let orphan_cleanup = async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
        loop {
            tick.tick().await;
            if let Err(error) = controller::sweep_orphans(orphan_context.clone()).await {
                tracing::warn!(%error,"iSCSI orphan drain inspection failed");
            }
        }
    };
    tracing::info!(namespace=%ctx.settings.namespace,"qrab operator started");
    tokio::select! {
        _=controller=>anyhow::bail!("controller stream ended"),
        result=server=>result?,
        _=orphan_cleanup=>anyhow::bail!("orphan cleanup loop ended"),
        _=term.recv()=>{},
        _=tokio::signal::ctrl_c()=>{},
    }
    Ok(())
}

/// `qrab-operator probe-health`: the kubelet's exec probe of the VM
/// controller. One deadline covers connecting, the request and the status
/// line of `/healthz`.
async fn probe_health() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut stream = tokio::net::TcpStream::connect(HEALTH_ADDRESS).await?;
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut status = [0; 16];
        stream.read_exact(&mut status).await?;
        ensure!(
            status.starts_with(b"HTTP/1.1 200 "),
            "the operator is not healthy"
        );
        Ok(())
    })
    .await
    .context("the health probe timed out")?
}
