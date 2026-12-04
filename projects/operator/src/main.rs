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
    "image-importer|",
    "image-job|",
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
    if args.first().map(String::as_str) == Some("image-job") {
        return qrab_operator::image_job::main(&args[1..]).await;
    }
    if args.as_slice() == ["image-importer"] {
        return image_importer().await;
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
    #[cfg(feature = "node-agent")]
    // Opt-in stable NIC addresses: needs Cilium multi-pool IPAM, and frr-k8s
    // base configurations labelled qrab.dev/nic-route-base with
    // QRAB_NIC_ROUTES=frr.
    let nic_addresses =
        qrab_operator::address::Addressing::from_env(|name| std::env::var(name).ok())
            .map_err(anyhow::Error::msg)?;
    #[cfg(feature = "node-agent")]
    if let Some(addressing) = &nic_addresses {
        tracing::info!(routes=?addressing.routes, masquerade=addressing.masquerade, range=%addressing.range, "guest NIC addressing");
    }
    let namespace = std::env::var("QRAB_NAMESPACE").unwrap_or_else(|_| "qrab".into());
    let settings = Settings {
        namespace,
        vm_image,
        #[cfg(feature = "node-agent")]
        nic_addresses,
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

/// `qrab-operator image-importer`: reconciles BaseImages into CSI block PVCs
/// and snapshots, or into another configured disk backend.
/// docs/base-images.md describes the import.
async fn image_importer() -> Result<()> {
    use qrab_operator::{image::BaseImage, image_import};
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_target(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "qrab_operator=info,kube=warn".into()),
        )
        .init();
    let namespace = std::env::var("QRAB_NAMESPACE").unwrap_or_else(|_| "qrab".into());
    let job_image =
        std::env::var("QRAB_IMAGE_JOB_IMAGE").context("QRAB_IMAGE_JOB_IMAGE is required")?;
    ensure!(
        pinned_repository(&job_image).is_some(),
        "QRAB_IMAGE_JOB_IMAGE must pin the operator image by digest: <registry>/<path>@sha256:<digest>"
    );
    let service_account = std::env::var("QRAB_IMAGE_JOB_SERVICE_ACCOUNT")
        .unwrap_or_else(|_| image_import::MANAGER.into());
    // The operator's disk-backend selection: CSI block PVCs and snapshots
    // unless another backend is selected.
    let backend = match image_import::CsiImages::from_env(|name| std::env::var(name).ok())
        .map_err(|e| anyhow::anyhow!(e))?
    {
        Some(csi) => {
            tracing::info!(storage_class=?csi.storage_class, snapshot_class=?csi.snapshot_class, "image backend: CSI");
            image_import::ImportBackend::Csi(csi)
        }
        None => unreachable!("only CSI is built in"),
    };
    let client = Client::try_default().await?;
    let images: Api<BaseImage> = Api::namespaced(client.clone(), &namespace);
    images
        .list(&kube::api::ListParams::default().limit(1))
        .await
        .context("list BaseImages (install the CRD and RBAC first)")?;
    let jobs: Api<k8s_openapi::api::batch::v1::Job> = Api::namespaced(client.clone(), &namespace);
    let importer = Arc::new(image_import::Importer {
        cluster: Arc::new(image_import::KubeImportCluster::new(client, &namespace)),
        backend,
        namespace: namespace.clone(),
        job_image,
        service_account,
    });
    let controller = Controller::new(images, watcher::Config::default())
        .owns(
            jobs,
            watcher::Config::default().labels("app.kubernetes.io/name=qrab-image-job"),
        )
        .run(
            |image: Arc<BaseImage>, importer: Arc<image_import::Importer>| async move {
                importer
                    .reconcile(&image)
                    .await
                    .map(kube::runtime::controller::Action::requeue)
                    .map_err(ImportError)
            },
            |_image, error: &ImportError, _| {
                tracing::warn!(error = %format!("{:#}", error.0), "BaseImage reconcile failed");
                kube::runtime::controller::Action::requeue(std::time::Duration::from_secs(30))
            },
            importer,
        )
        .for_each(|result| async move {
            if let Err(error) = result {
                tracing::debug!(%error, "image importer event");
            }
        });
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8081").await?;
    let server = axum::serve(
        listener,
        Router::new().route("/healthz", get(|| async { "ok" })),
    );
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tracing::info!(%namespace, "qrab image importer started");
    tokio::select! {
        _ = controller => anyhow::bail!("controller stream ended"),
        result = server => result.map_err(Into::into),
        _ = term.recv() => Ok(()),
    }
}

#[derive(Debug)]
struct ImportError(anyhow::Error);
impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}
impl std::error::Error for ImportError {}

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
