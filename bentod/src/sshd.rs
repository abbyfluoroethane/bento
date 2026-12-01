//! The SSH frontend (SPEC 3, 12, 18.1): public-key authentication, instance
//! forwarding, key linking, and the command-line interface.

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use bento_network::NftApplier;

use crate::adapters::{Backend, CliBackend, CliRunner, Linker, Starter};
use crate::firewall::Firewall;
use crate::keys::{FRONTEND_KEY_FILE, HOST_KEY_FILE, authorized_key_line, ensure_key, key_path};
use crate::setup::{App, shutdown_signal};

pub(crate) async fn run_sshd(config: &Path, _args: &[OsString]) -> Result<()> {
    let app = App::new(config).await?;
    let result = sshd_inner(&app).await;
    app.close().await;
    result
}

async fn sshd_inner(app: &App) -> Result<()> {
    let hypervisor = app.connect_libvirt().await?;

    // One host key for every instance, so a rename or a name reuse gives no
    // known_hosts warning (SPEC 12).
    let host_key = ensure_key(&key_path(app, HOST_KEY_FILE), "bento-host")?;
    let frontend_key = ensure_key(&key_path(app, FRONTEND_KEY_FILE), "bento-frontend")?;
    let frontend_public = authorized_key_line(frontend_key.public_key(), "bento-frontend")?;
    let host = app.local_host().await?;
    // Placement can put an instance on another machine. This process is not the
    // controller, so it follows the lease `serve` holds instead of taking one
    // (SPEC 15.4).
    let manager = app.manager_with_runners(
        hypervisor.clone(),
        host.id,
        Some(crate::runners::InstanceSync::following(app.store.clone())),
    )?;

    // CLI changes reload the whole table at once rather than wait for the
    // convergence tick (SPEC 9.8).
    let firewall = Arc::new(Firewall::for_config(
        app.store.clone(),
        app.plan,
        &app.cfg,
        Arc::new(NftApplier::default()),
        host.id,
    ));
    // The table does not survive a host restart, and a connection can start a
    // stopped VM (SPEC 12 step 7), so load it before the listener binds.
    firewall.reload().await.context("load the nftables table")?;
    let lifecycle = Arc::new(CliBackend(Backend {
        manager: manager.clone(),
        store: app.store.clone(),
        host_id: host.id,
        frontend_key: Some(frontend_public),
        firewall: Some(firewall.clone()),
    }));
    let cli = Arc::new(bento_cli::Cli::new(
        Arc::new(app.store.clone()),
        lifecycle,
        bento_cli::Options {
            domain: Some(app.cfg.base_domain.clone()),
            instance_domain: app.cfg.instance_domain.clone(),
            reserved_names: app.cfg.reserved(),
            default_image: app.cfg.default_image().map(str::to_owned),
            default_vcpu: app.cfg.defaults.vcpu,
            default_memory_mib: app.cfg.defaults.memory_mib,
            default_disk_gib: app.cfg.defaults.disk_gib,
            name_cooldown: app.cfg.cooldown(),
            ..Default::default()
        },
    ));
    // An unknown key gets a sign-in link, not an account (SPEC 13.2).
    let server = bento_sshfront::Server::new(bento_sshfront::ServerConfig {
        keys: Arc::new(app.store.clone()),
        instances: Arc::new(app.store.clone()),
        starter: Arc::new(Starter(manager.clone())),
        cli: Arc::new(CliRunner(cli)),
        linker: Some(Arc::new(Linker {
            store: app.store.clone(),
            base_domain: app.cfg.base_domain.clone(),
        })),
        host_key,
        guest_key: frontend_key,
        guest_user: bento_lifecycle::GUEST_USER.to_owned(),
        dialer: Arc::new(bento_sshfront::TcpDialer),
        start_timeout: bento_sshfront::DEFAULT_START_TIMEOUT,
        dial_interval: bento_sshfront::DEFAULT_DIAL_INTERVAL,
    })?;

    let address = bento_config::resolve_listen_addr(&app.cfg.listen.ssh)?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    tracing::info!(
        addr = %app.cfg.listen.ssh,
        domain = %app.cfg.base_domain,
        "ssh frontend listening"
    );
    tokio::select! {
        result = server.serve(listener) => result?,
        () = shutdown_signal() => {}
    }
    drop((server, manager, firewall));
    hypervisor.close().await?;
    Ok(())
}
