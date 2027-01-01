//! Bento: virtual machines for a small group of people, on a few machines.
//!
//! One binary, one subcommand for each process:
//!
//! - `serve`, on the controller: the database, the API, and the dashboard. It
//!   is the only process that changes a VM.
//! - `proxy` and `sshd`, on the controller: how people reach their VMs. They
//!   are separate so that restarting `serve` cuts nobody off.
//! - `runner`, on every other machine: does what the controller asks.
//!
//! From the outside in: [`dashboard`], [`ssh::cli`], and [`mcp`] are clients
//! of [`api`]. The API checks access and calls [`vms`], which holds the rules
//! for a VM. That goes through [`fleet`] to the [`node`] agent of a machine,
//! in this process or through [`runner`]. [`store`] is the record of it all.

mod api;
mod auth;
mod check;
mod config;
mod dashboard;
mod error;
mod fleet;
mod locks;
mod mcp;
mod metrics;
mod net;
mod node;
mod oidc;
mod ops;
mod pages;
mod proxy;
mod runner;
mod ssh;
mod store;
mod terminal;
mod types;
mod vms;

use std::io::IsTerminal;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::signal::unix::{SignalKind, signal};
use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::config::Config;
use crate::error::{Context, Result, bail};
use crate::locks::VmLocks;
use crate::store::Store;
use crate::types::random_token;

const USAGE: &str = "\
usage: bentod [--config PATH] <command>

services
  serve                    run the control plane: database, API, and dashboard
  proxy                    publish the websites of VMs, behind a TLS terminator
  sshd                     run the SSH frontend
  runner                   run this machine for a controller on another one

operations
  check                    show what this machine still needs
  status                   show every machine, and what does not match the database
  drain <machine>          place no new VMs on a machine
  undrain <machine>        place VMs on it again
  slots                    show which machine owns which part of each user's network
  slots set-prefix <n>     divide every slot, up to /27
  slots give <n> <machine> give an empty slot to a machine
  slots plan <machine>     show the routes and firewall a machine will get
  images                   list images and the machines that hold them
  sync-images              download every image again
  dump-db [path]           back up the database; never copy the file itself
  restore-db <path>        replace the database with a backup

The configuration is /etc/bento/bento.toml unless --config names another file.";

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let filter = std::env::var("RUST_LOG")
        .ok()
        .and_then(|s| s.parse::<Targets>().ok())
        .unwrap_or_else(|| Targets::new().with_default(LevelFilter::INFO));
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(std::io::stderr().is_terminal())
                .with_target(false),
        )
        .with(filter)
        .init();
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bentod: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut path = "/etc/bento/bento.toml".to_owned();
    let is_config =
        |arg: &String| matches!(&**arg, "--config" | "-c") || arg.starts_with("--config=");
    if let Some(at) = args.iter().position(is_config) {
        let flag = args.remove(at);
        path = match flag.split_once('=') {
            Some((_, path)) => path.to_owned(),
            None if at < args.len() => args.remove(at),
            None => bail!("--config needs a path"),
        };
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if matches!(*args, [] | ["help" | "-h" | "--help"]) {
        println!("{USAGE}");
        return Ok(());
    }
    if let ["version" | "--version"] = *args {
        println!("bentod {} (runner protocol {})", env!("CARGO_PKG_VERSION"), runner::PROTOCOL);
        return Ok(());
    }
    let config = Config::load(Path::new(&path))?;
    for key in config.retired() {
        tracing::warn!(key, "this configuration key does nothing any more; remove it");
    }
    match *args {
        ["serve"] => serve(config).await,
        ["proxy"] => proxy::serve(config).await,
        ["sshd"] => ssh::serve(Arc::new(config)).await,
        ["runner"] => {
            check::require(&config).await?;
            runner::serve(&config).await
        }
        ["check"] if check::report(&config).await => Ok(()),
        ["check"] => bail!("this machine is not ready"),
        ["status" | "reconcile"] => ops::status(&config).await,
        ["drain", machine] => ops::set_active(&config, machine, false),
        ["undrain", machine] => ops::set_active(&config, machine, true),
        ["slots", ref rest @ ..] => ops::slots(&config, rest),
        ["images"] => ops::images(&config),
        ["sync-images" | "fetch-images"] => ops::sync_images(&config).await,
        ["dump-db"] => ops::dump_db(&config, None),
        ["dump-db", path] => ops::dump_db(&config, Some(path)),
        ["restore-db", path] => ops::restore_db(&config, path),
        _ => bail!("no such command: {}\n\n{USAGE}", args.join(" ")),
    }
}

/// Resolves when the process is asked to stop.
pub async fn shutdown() {
    let mut terminate = signal(SignalKind::terminate()).expect("install a SIGTERM handler");
    let mut interrupt = signal(SignalKind::interrupt()).expect("install a SIGINT handler");
    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
}

/// Raises the soft limit on open files to the hard one. systemd gives a service 1024.
pub fn raise_file_limit() -> Result<()> {
    use rustix::process::{Resource, getrlimit, setrlimit};
    let mut limit = getrlimit(Resource::Nofile);
    limit.current = limit.maximum;
    setrlimit(Resource::Nofile, limit).context("raise the limit on open files")
}

/// How long the lease lasts after its last renewal. A controller that dies
/// blocks the next one for this long.
const LEASE_TTL: Duration = Duration::from_secs(30);

async fn serve(config: Config) -> Result<()> {
    // Every request and every open terminal holds a socket.
    raise_file_limit()?;
    check::require(&config).await?;
    let store = Arc::new(Store::open(&config.db_path)?);
    let holder = random_token();
    let epoch = wait_for_lease(&store, &holder).await?;
    let result = tokio::select! {
        result = control_plane(Arc::new(config), Arc::clone(&store), epoch) => result,
        lost = keep_lease(&store, &holder) => Err(lost),
        () = shutdown() => Ok(()),
    };
    store.release_lease(&holder)?;
    result
}

/// Takes the lease. A controller that crashed left one behind, and this waits
/// until it runs out. One that is still held after that has a live owner.
async fn wait_for_lease(store: &Store, holder: &str) -> Result<i64> {
    let started = std::time::Instant::now();
    let mut waiting = false;
    loop {
        match store.acquire_lease(holder, LEASE_TTL)? {
            Ok(epoch) => return Ok(epoch),
            Err(until) if started.elapsed() > LEASE_TTL => {
                bail!(
                    "another `bentod serve` is running: it holds the controller lease until {until}"
                );
            }
            Err(until) if !std::mem::replace(&mut waiting, true) => {
                tracing::warn!("waiting for the lease of another controller, valid until {until}");
            }
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Renews the lease until that fails.
async fn keep_lease(store: &Store, holder: &str) -> anyhow::Error {
    let mut renewed = std::time::Instant::now();
    loop {
        tokio::time::sleep(LEASE_TTL / 6).await;
        match store.renew_lease(holder, LEASE_TTL) {
            Ok(true) => renewed = std::time::Instant::now(),
            Ok(false) => return anyhow::anyhow!("another controller took the lease"),
            Err(error) if renewed.elapsed() > LEASE_TTL * 2 / 3 => {
                return error.context("renew the controller lease");
            }
            Err(error) => tracing::warn!("renewing the controller lease, trying again: {error:#}"),
        }
    }
}

async fn control_plane(config: Arc<Config>, store: Arc<Store>, epoch: i64) -> Result<()> {
    let frontend_key = ssh::keys::load_or_create(&config.key_dir, ssh::keys::FRONTEND_KEY)?;
    let internal_key = ssh::keys::internal_key(&frontend_key)?;
    let metrics = Arc::new(metrics::Metrics::default());
    let fleet = Arc::new(fleet::Fleet::new(
        Arc::clone(&config),
        Arc::clone(&store),
        Arc::clone(&metrics),
        epoch,
    )?);
    let vms = Arc::new(vms::Vms {
        config: Arc::clone(&config),
        store: Arc::clone(&store),
        fleet: Arc::clone(&fleet),
        metrics: Arc::clone(&metrics),
        frontend_key: ssh::keys::public_line(&frontend_key)?,
        locks: VmLocks::default(),
    });
    fleet.watch(&vms)?;
    let auth = auth::Auth::new(Arc::clone(&config), Arc::clone(&store), &internal_key);
    let app = Arc::new(api::App {
        guests: ssh::guest::Guests { store: Arc::clone(&store), key: frontend_key },
        auth: Arc::clone(&auth),
        config: Arc::clone(&config),
        store,
        fleet,
        metrics,
        vms,
    });

    let api = api::router(Arc::clone(&app));
    let (mcp_dashboard, mcp_protocol) = mcp::routers(&app, api.clone(), internal_key);
    let gate = axum::middleware::from_fn_with_state(Arc::clone(&auth), auth::dashboard_gate);
    let origin: Arc<str> = format!("https://{}", config.base_domain).into();
    let router = dashboard::router()
        .layer(gate)
        .merge(api)
        .merge(mcp_dashboard)
        .merge(auth::router(auth))
        .layer(axum::middleware::from_fn_with_state(origin, auth::guard))
        .merge(mcp_protocol);

    let listener = tokio::net::TcpListener::bind(config.listen.http)
        .await
        .with_context(|| format!("listen on {}", config.listen.http))?;
    tracing::info!(listen = %config.listen.http, domain = %config.base_domain, epoch, "control plane listening");
    axum::serve(listener, router).await.context("serve the API")
}
