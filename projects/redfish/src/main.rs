use anyhow::{Context, Result, ensure};
use manager::pod;
use std::{sync::Arc, time::Duration};
use tokio::sync::{Semaphore, watch};

const USAGE: &str = "usage: qrab-redfish --socket /run/qrab-control/manager/control.sock
       qrab-redfish account NAME admin|viewer > accounts.json
       qrab-redfish probe-health | probe-ready";

/// The commands and every setting Redfish reads, one per line.
const HELP: &str = "
--socket serves the Redfish API of the qrab-manager behind that control socket.
account prints an account file with the one local account NAME, an admin or
a viewer, for REDFISH_LOCAL_ACCOUNTS_FILE; the file keeps only an Argon2id
hash of the password, which account asks for twice on a terminal and
otherwise reads as one line of standard input.
probe-health exits 0 while Redfish on REDFISH_LISTEN answers /healthz, and
probe-ready while it answers /readyz, which also needs the VM's manager.

Settings (environment variables):
  REDFISH_LISTEN                   API listener, loopback only (default 127.0.0.1:8081)
  REDFISH_METRICS_LISTEN           Prometheus listener (default 127.0.0.1:9181)
  REDFISH_LOCAL_ACCOUNTS_FILE      the local accounts, for HTTP Basic and sessions
  REDFISH_PUBLIC_DISCOVERY         true serves the version object and service root
                                   without credentials (default false)
  QRAB_RESOURCE_SCOPE              container reports the container's resource
                                   usage, not only this process's";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.as_slice() == ["probe-health"] || args.as_slice() == ["probe-ready"] {
        let path = if args[0] == "probe-ready" {
            "/readyz"
        } else {
            "/healthz"
        };
        let address = std::env::var("REDFISH_LISTEN")
            .unwrap_or_else(|_| "127.0.0.1:8081".into())
            .parse()?;
        qrab_redfish::local::probe(address, path).await?;
        return Ok(());
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}\n{HELP}");
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("account") {
        ensure!(args.len() == 3, USAGE);
        return account(&args[1], &args[2]);
    }
    ensure!(args.len() == 2 && args[0] == "--socket", USAGE);
    let config = qrab_redfish::config::Config::from_env()?;
    qrab_redfish::local::require_loopback(config.listen)?;
    qrab_redfish::local::require_loopback(config.metrics_listen)
        .context("REDFISH_METRICS_LISTEN")?;
    let auth = qrab_redfish::auth::Authenticator::from_config(&config)?;
    let remote = pod::Remote::new(args[1].clone().into());
    let state = qrab_redfish::AppState {
        auth: Arc::new(auth),
        control: pod::Backend::Socket(remote.clone()),
        manager_calls: Arc::new(Semaphore::new(qrab_redfish::MANAGER_CALLS)),
        streams: Arc::new(Semaphore::new(8)),
        requests: Arc::new(Semaphore::new(32)),
        exporter: Default::default(),
    };
    let metrics = qrab_redfish::metrics_router(state.clone());
    let app = qrab_redfish::router(state);
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let metrics_listener = tokio::net::TcpListener::bind(config.metrics_listen).await?;
    let (stop, stopped) = watch::channel(false);
    let shutdown = |mut stopped: watch::Receiver<bool>| async move {
        let _ = stopped.wait_for(|v| *v).await;
    };
    let api = axum::serve(listener, app).with_graceful_shutdown(shutdown(stopped.clone()));
    let metrics_stopped = stopped.clone();
    let exporter =
        axum::serve(metrics_listener, metrics).with_graceful_shutdown(shutdown(metrics_stopped));
    // Any listener failing ends the service; all drain on SIGTERM.
    let server = async move {
        tokio::try_join!(
            std::future::IntoFuture::into_future(api),
            std::future::IntoFuture::into_future(exporter)
        )
        .map(|_| ())
    };
    let mut server = std::pin::pin!(server);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    eprintln!(
        "Redfish started: listen={} metrics={} socket={} accounts={}",
        config.listen,
        config.metrics_listen,
        args[1],
        config.local_accounts_file.is_some()
    );
    tokio::select! {
        result=&mut server => result?,
        () = remote.mirror() => unreachable!("the event mirror never returns"),
        _ = async { tokio::select! {_=term.recv()=>{}, _=interrupt.recv()=>{}} } => {
            // Exit 0 promptly: an orderly stop.
            stop.send_replace(true);
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut server).await;
            eprintln!("Redfish stopped");
        }
    }
    Ok(())
}

/// Print an account file with the one account `name`. Its password is asked
/// for twice on a terminal, without echo, and is otherwise one line of
/// standard input.
fn account(name: &str, role: &str) -> Result<()> {
    use std::io::{BufRead, IsTerminal, Write};
    let role = match role {
        "admin" => qrab_redfish::auth::Role::Admin,
        "viewer" => qrab_redfish::auth::Role::Viewer,
        _ => anyhow::bail!("the role is admin or viewer"),
    };
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal();
    let mut lines = stdin.lock();
    let mut read = |prompt: &str| -> Result<String> {
        if terminal {
            eprint!("{prompt}");
            std::io::stderr().flush()?;
        }
        let echo = terminal
            .then(|| without_echo(&std::io::stdin()))
            .transpose()?;
        let mut line = String::new();
        let read = lines.read_line(&mut line);
        if let Some(saved) = echo {
            rustix::termios::tcsetattr(
                std::io::stdin(),
                rustix::termios::OptionalActions::Now,
                &saved,
            )?;
            eprintln!();
        }
        read?;
        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    };
    let password = read(&format!("Password for {name}: "))?;
    if terminal {
        ensure!(read("Again: ")? == password, "the passwords do not match");
    }
    print!(
        "{}",
        qrab_redfish::auth::account_file(name, role, &password)?
    );
    Ok(())
}

/// Turn the terminal's echo off; the result is the setting to restore.
fn without_echo(stdin: &std::io::Stdin) -> Result<rustix::termios::Termios> {
    use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
    let saved = tcgetattr(stdin)?;
    let mut quiet = saved.clone();
    quiet.local_modes.remove(LocalModes::ECHO);
    tcsetattr(stdin, OptionalActions::Now, &quiet)?;
    Ok(saved)
}
