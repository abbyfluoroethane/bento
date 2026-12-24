//! The control plane: the holder of the controller lease, the policy
//! layer, and the dashboard.
//!
//! Startup order: lease, host checks, libvirt, runners, user
//! networks, firewall, HTTP listener, then the background tasks and the reboot
//! restore. Shutdown reverses it: stop accepting, cancel the tasks, release
//! the lease.

mod lease;
mod oidc;
mod router;

use std::ffi::OsString;
use std::future::{Future, IntoFuture};
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use bento_hypervisor::NetworkManager;
use bento_network::{NftApplier, PortRange};
use bento_types::{Host, Lease};
use time::OffsetDateTime;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::adapters::{NetworkEnsurer, RunnerRestore, user_network};
use crate::firewall::Firewall;
use crate::keys::{FRONTEND_KEY_FILE, ensure_key, key_path};
use crate::metrics::{self, Sampler, SamplerTask};
use crate::ops::sync_image_allowlist;
use crate::runners::{InstanceSync, NetworkSync, PollTask, RunnerSampler};
use crate::setup::{App, host_checks, shutdown_signal};

/// How long open connections may delay a shutdown. A web terminal WebSocket
/// does not end by itself, so an unbounded drain would keep the process from
/// the lease release.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// How often expired dashboard sessions leave memory.
const SESSION_SWEEP: Duration = Duration::from_secs(300);

/// How often user networks and the firewall are re-applied.
const CONVERGE_EVERY: Duration = Duration::from_secs(30);

/// Runs `step` once per `period` until `shutdown` fires or `step` breaks. The
/// first run comes one period after the call. A late tick is delayed, not
/// repeated: a burst of catch-up runs would see the same instant.
async fn every<F, Fut>(period: Duration, shutdown: &CancellationToken, mut step: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ControlFlow<()>>,
{
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = ticker.tick() => {
                if step().await.is_break() {
                    return;
                }
            }
        }
    }
}

/// Removes expired sessions every [`SESSION_SWEEP`]; lookup alone would leave
/// a session whose cookie never comes back.
async fn sweep_sessions(
    sessions: Arc<bento_auth::MemorySessionStore>,
    now: impl Fn() -> OffsetDateTime,
    shutdown: &CancellationToken,
) {
    every(SESSION_SWEEP, shutdown, || async {
        sessions.delete_expired(now()).await;
        ControlFlow::Continue(())
    })
    .await;
}

/// Serves until `cancel` fires, then lets open requests finish for `grace`
/// and stops waiting; connections still open end with the process.
async fn serve_until(
    listener: tokio::net::TcpListener,
    router: Router,
    cancel: CancellationToken,
    grace: Duration,
) -> std::io::Result<()> {
    let drain = cancel.clone();
    let server = axum::serve(listener, router)
        .with_graceful_shutdown(async move { drain.cancelled().await })
        .into_future();
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => result,
        () = async {
            cancel.cancelled().await;
            tokio::time::sleep(grace).await;
        } => {
            tracing::warn!(?grace, "connections still open after the grace period; shutting down");
            Ok(())
        }
    }
}

/// Logs a task that panicked. A cancelled task is not an error.
fn log_join(name: &str, result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result
        && error.is_panic()
    {
        tracing::error!(task = name, %error, "background task panicked");
    }
}

pub(crate) async fn run_serve(config: &Path, _args: &[OsString]) -> Result<()> {
    let app = App::new(config).await?;
    let holder_id = bento_types::InstanceId::random().to_string();
    let lease = lease::acquire(&app.store, holder_id.clone()).await?;
    tracing::info!(
        controller_epoch = lease.epoch,
        holder_id = %lease.holder_id,
        expires_at = %lease.expires_at,
        "controller lease acquired"
    );

    let cancellation = CancellationToken::new();
    let (lease_sender, lease_receiver) = watch::channel(lease);
    let renewal = lease::spawn_renewal(
        app.store.clone(),
        holder_id.clone(),
        lease_sender,
        cancellation.clone(),
    );
    let result = serve(&app, lease_receiver, cancellation.clone()).await;
    cancellation.cancel();
    let renewed = match renewal.await {
        Ok(renewed) => renewed,
        Err(error) => {
            log_join("lease renewal", Err(error));
            Ok(())
        }
    };
    let release = app.store.release_lease(holder_id).await;
    if let Err(error) = &release {
        tracing::warn!(%error, "controller lease release failed");
    }
    app.close().await;
    result?;
    // The server drains without an error when the lease goes, so the lease
    // is what decides the exit code. A clean exit would leave the control
    // plane down: the unit restarts only on failure.
    renewed.context("controller lease")?;
    release.context("release controller lease")?;
    Ok(())
}

/// Everything startup builds before the first request.
struct ControlPlane {
    host: Host,
    manager: Arc<bento_lifecycle::Manager>,
    hypervisor: Arc<bento_hypervisor::Client>,
    firewall: Arc<Firewall>,
    instances: InstanceSync,
    sampler: Arc<Sampler>,
    sessions: Arc<bento_auth::MemorySessionStore>,
    router: Router,
    listener: tokio::net::TcpListener,
}

/// The startup sequence.
async fn start(app: &App, lease: watch::Receiver<Lease>) -> Result<ControlPlane> {
    host_checks(app).await?;
    let hypervisor = app.connect_libvirt().await?;
    // The machine ID is the key; the hostname is a label.
    let host = app.local_host().await?;
    app.register_runners().await?;

    // The frontend public key rides in every seed so the frontend can reach
    // guests. serve creates it, so serve and sshd agree.
    let frontend_key = ensure_key(&key_path(app, FRONTEND_KEY_FILE), "bento-frontend")?;
    // Only the process that holds the controller lease may send a change to
    // another machine.
    let instances = InstanceSync::new(app.store.clone(), lease);
    let manager = app.manager_with_runners(hypervisor.clone(), host.id, Some(instances.clone()))?;
    sync_image_allowlist(app).await?;

    // Per-user networks, then one whole-table nftables reload.
    let firewall = Arc::new(Firewall::for_config(
        app.store.clone(),
        app.plan,
        &app.cfg,
        Arc::new(NftApplier::default()),
        host.id,
    ));
    ensure_user_networks(app, hypervisor.as_ref()).await?;
    firewall.reload().await.context("load the nftables table")?;

    let sampler = Arc::new(Sampler::new());
    let (router, sessions) = router::build(
        app,
        router::Deps {
            manager: manager.clone(),
            hypervisor: hypervisor.clone(),
            firewall: firewall.clone(),
            frontend_key,
            host_id: host.id,
            sampler: sampler.clone(),
        },
    )
    .await?;
    let address = bento_config::resolve_listen_addr(&app.cfg.listen.http)?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    tracing::info!(
        addr = %app.cfg.listen.http,
        domain = %app.cfg.base_domain,
        "control plane listening"
    );
    Ok(ControlPlane {
        host,
        manager,
        hypervisor,
        firewall,
        instances,
        sampler,
        sessions,
        router,
        listener,
    })
}

/// Starts every background task. Each ends on `cancellation`.
fn spawn_tasks(
    app: &App,
    plane: &ControlPlane,
    lease: watch::Receiver<Lease>,
    cancellation: &CancellationToken,
) -> tokio::task::JoinSet<()> {
    let mut tasks = tokio::task::JoinSet::new();
    let manager = plane.manager.clone();
    tasks.spawn({
        let manager = manager.clone();
        let cancellation = cancellation.clone();
        async move {
            manager.run_poller(cancellation.cancelled()).await;
        }
    });
    tasks.spawn({
        let task = SamplerTask {
            sampler: plane.sampler.clone(),
            store: app.store.clone(),
            manager: manager.clone(),
            domains: plane.hypervisor.clone(),
            storage_dir: app.cfg.storage_dir.clone(),
            local_host_id: plane.host.id,
            // A guest on another machine is not in this machine's libvirt;
            // ask its runner.
            remote: Some(Arc::new(RunnerSampler::new(plane.instances.clone()))),
        };
        let cancellation = cancellation.clone();
        async move {
            // The first reading comes at once, the others one period apart.
            task.tick().await;
            every(metrics::INTERVAL, &cancellation, || async {
                task.tick().await;
                ControlFlow::Continue(())
            })
            .await;
        }
    });
    tasks.spawn({
        let network_sync = NetworkSync::new(
            app.store.clone(),
            lease.clone(),
            app.plan,
            PortRange {
                from: app.cfg.listen.proxy_port_min,
                to: app.cfg.listen.proxy_port_max,
            },
            plane.host.id,
        );
        let task = PollTask::new(
            app.store.clone(),
            lease,
            network_sync,
            plane.host.id,
            Arc::new(RunnerRestore(manager)),
        );
        let cancellation = cancellation.clone();
        async move { task.run(cancellation.cancelled()).await }
    });
    tasks.spawn({
        let app_store = app.store.clone();
        let plan = app.plan;
        let hypervisor = plane.hypervisor.clone();
        let firewall = plane.firewall.clone();
        let cancellation = cancellation.clone();
        async move { converge(app_store, plan, hypervisor, firewall, cancellation).await }
    });
    tasks.spawn({
        let sessions = plane.sessions.clone();
        let cancellation = cancellation.clone();
        async move { sweep_sessions(sessions, OffsetDateTime::now_utc, &cancellation).await }
    });
    tasks
}

async fn serve(
    app: &App,
    lease: watch::Receiver<Lease>,
    cancellation: CancellationToken,
) -> Result<()> {
    let plane = start(app, lease.clone()).await?;
    let mut tasks = spawn_tasks(app, &plane, lease, &cancellation);
    let restore = tokio::spawn({
        let manager = plane.manager.clone();
        async move {
            if let Err(error) = manager.restore().await {
                tracing::error!(%error, "restore failed");
            }
        }
    });
    let signal = tokio::spawn({
        let shutdown = cancellation.clone();
        async move {
            tokio::select! {
                _ = shutdown_signal() => shutdown.cancel(),
                _ = shutdown.cancelled() => {}
            }
        }
    });

    let ControlPlane {
        manager,
        hypervisor,
        firewall,
        router,
        listener,
        ..
    } = plane;
    let served = serve_until(listener, router, cancellation.clone(), SHUTDOWN_GRACE).await;

    signal.abort();
    cancellation.cancel();
    restore.abort();
    log_join("restore", restore.await);
    // Every task ends on cancellation; a panic is logged, not dropped.
    while let Some(result) = tasks.join_next().await {
        log_join("background", result);
    }
    drop((manager, firewall));
    hypervisor.close().await?;
    Ok(served?)
}

/// Defines and starts every registered user's libvirt network.
pub(crate) async fn ensure_user_networks(app: &App, networks: &dyn NetworkEnsurer) -> Result<()> {
    for user in app.store.users().await? {
        let network = match user_network(app.plan, user.subnet) {
            Ok(network) => network,
            Err(error) => {
                tracing::warn!(user = %user.name, %error, "user network skipped");
                continue;
            }
        };
        networks
            .ensure_network(&network.name, &network.xml()?)
            .await
            .with_context(|| format!("network {} of {}", network.name, user.name))?;
    }
    Ok(())
}

/// Re-applies every user network and the firewall, so a registration or a
/// lost rule heals without a restart.
async fn converge(
    store: bento_store::Store,
    plan: bento_network::Plan,
    networks: Arc<bento_hypervisor::Client>,
    firewall: Arc<Firewall>,
    cancellation: CancellationToken,
) {
    every(CONVERGE_EVERY, &cancellation, || async {
        for user in store.users().await.unwrap_or_default() {
            let result = async {
                let network = user_network(plan, user.subnet)?;
                NetworkManager::ensure_network(networks.as_ref(), &network.name, &network.xml()?)
                    .await?;
                anyhow::Ok(())
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(user = %user.name, %error, "network convergence");
            }
        }
        if let Err(error) = firewall.reload().await {
            tracing::warn!(%error, "firewall convergence");
        }
        ControlFlow::Continue(())
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use bento_types::UserId;

    #[tokio::test(start_paused = true)]
    async fn every_runs_each_period_and_stops_on_shutdown() {
        let shutdown = CancellationToken::new();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let task = tokio::spawn({
            let shutdown = shutdown.clone();
            let count = count.clone();
            async move {
                every(Duration::from_secs(10), &shutdown, || async {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    ControlFlow::Continue(())
                })
                .await;
            }
        });
        tokio::time::sleep(Duration::from_secs(35)).await;
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 3);
        shutdown.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn every_stops_when_the_step_breaks() {
        let shutdown = CancellationToken::new();
        let mut runs = 0;
        every(Duration::from_secs(1), &shutdown, || {
            runs += 1;
            let flow = if runs == 2 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            };
            async move { flow }
        })
        .await;
        assert_eq!(runs, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_sweep_removes_a_session_that_never_returns() {
        use bento_auth::{Session, SessionStore};
        let epoch = OffsetDateTime::UNIX_EPOCH;
        let sessions = Arc::new(bento_auth::MemorySessionStore::new());
        for (id, expires_at) in [("dead", epoch), ("live", epoch + time::Duration::DAY)] {
            sessions
                .put(Session {
                    id: id.into(),
                    user_id: UserId(1),
                    created_at: epoch,
                    expires_at,
                })
                .await
                .unwrap();
        }
        let shutdown = CancellationToken::new();
        // The clock stands one hour after the epoch.
        let task = tokio::spawn({
            let sessions = sessions.clone();
            let shutdown = shutdown.clone();
            async move {
                sweep_sessions(sessions, || epoch + time::Duration::HOUR, &shutdown).await;
            }
        });
        tokio::time::sleep(SESSION_SWEEP + Duration::from_secs(1)).await;
        assert!(sessions.get("dead").await.is_none());
        assert!(sessions.get("live").await.is_some());
        shutdown.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_does_not_wait_for_a_connection_that_never_ends() {
        use tokio::io::AsyncWriteExt;
        let entered = Arc::new(tokio::sync::Notify::new());
        let router = Router::new().route(
            "/hang",
            get({
                let entered = entered.clone();
                move || {
                    let entered = entered.clone();
                    async move {
                        entered.notify_one();
                        std::future::pending::<&'static str>().await
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let server = tokio::spawn(serve_until(
            listener,
            router,
            cancel.clone(),
            Duration::from_secs(10),
        ));
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        client
            .write_all(b"GET /hang HTTP/1.1\r\nHost: example.org\r\n\r\n")
            .await
            .unwrap();
        entered.notified().await;
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(60), server)
            .await
            .expect("serve_until returns after the grace period");
        result.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_panicking_task_surfaces_as_a_join_error() {
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async { panic!("boom") });
        let error = tasks.join_next().await.unwrap().unwrap_err();
        assert!(error.is_panic());
        // log_join must accept it without panicking itself.
        log_join("test", Err(error));
    }
}
