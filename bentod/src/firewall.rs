//! The one Bento nftables table (SPEC 9.7), built from database state and
//! applied atomically at startup, after each change, and on every convergence
//! tick (SPEC 9.8). An apply is never skipped: two processes write the one
//! kernel table, so a remembered text does not say what the kernel holds.

use std::sync::Arc;

use anyhow::Result;
use bento_network::{Applier, Plan, PortRange, Ruleset};
use bento_store::Store;
use bento_types::HostId;
#[cfg(test)]
use bento_types::Visibility;
use tokio::sync::Mutex;

/// Builds and applies this machine's ruleset.
pub(crate) struct Firewall {
    store: Store,
    plan: Plan,
    applier: Arc<dyn Applier>,
    high_ports: PortRange,
    /// This machine: the policy describes its guests and admits the ones
    /// that reach it over the underlay (SPEC 9.4).
    host_id: HostId,
    /// The last applied text; only picks the log level. Its lock also keeps
    /// applies one at a time.
    last: Mutex<Option<String>>,
}

impl Firewall {
    pub(crate) fn new(
        store: Store,
        plan: Plan,
        applier: Arc<dyn Applier>,
        high_ports: PortRange,
        host_id: HostId,
    ) -> Self {
        Self {
            store,
            plan,
            applier,
            high_ports,
            host_id,
            last: Mutex::new(None),
        }
    }

    /// The constructor for the processes that write the table (`serve` and
    /// `sshd`); differing port ranges would make each overwrite the other's
    /// table with the wrong text (SPEC 9.7).
    pub(crate) fn for_config(
        store: Store,
        plan: Plan,
        cfg: &bento_config::Config,
        applier: Arc<dyn Applier>,
        host_id: HostId,
    ) -> Self {
        let high_ports = PortRange {
            from: cfg.listen.proxy_port_min,
            to: cfg.listen.proxy_port_max,
        };
        Self::new(store, plan, applier, high_ports, host_id)
    }

    /// Rebuilds the ruleset and applies it, even when unchanged: another
    /// process or `nft flush ruleset` can change the kernel table without a
    /// store change.
    pub(crate) async fn reload(&self) -> Result<()> {
        // A slow older build must not land after a newer one.
        let mut last = self.last.lock().await;
        let ruleset = build_ruleset(&self.store, self.plan, self.high_ports, self.host_id).await?;
        let text = ruleset.render()?;
        self.applier.apply_ruleset(&text).await?;
        if last.as_deref() == Some(&text) {
            tracing::debug!("nftables table reapplied");
        } else {
            tracing::info!(users = ruleset.users.len(), "nftables table reloaded");
        }
        *last = Some(text);
        Ok(())
    }
}

/// Derives this machine's policy (SPEC 9.7) from its desired network state.
/// Policy and routes come from one description (SPEC 9.4), so the
/// controller's firewall and the one it sends a runner cannot disagree.
pub(crate) async fn build_ruleset(
    store: &Store,
    plan: Plan,
    high_ports: PortRange,
    host_id: HostId,
) -> Result<Ruleset> {
    let network =
        crate::netstate::machine_network(store, plan, high_ports, host_id, host_id).await?;
    Ok(network.ruleset())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;
    use bento_network::ApplyError;
    use bento_types::User;
    use time::OffsetDateTime;

    use super::*;

    /// The proxy port range of the default config.
    pub(crate) const HIGH_PORTS: PortRange = PortRange {
        from: bento_proxy::HIGH_PORT_MIN,
        to: bento_proxy::HIGH_PORT_MAX,
    };

    #[derive(Default)]
    pub(crate) struct RecordingApplier(pub(crate) StdMutex<Vec<String>>);

    #[async_trait]
    impl Applier for RecordingApplier {
        async fn apply_ruleset(&self, ruleset: &str) -> Result<(), ApplyError> {
            self.0.lock().unwrap().push(ruleset.to_owned());
            Ok(())
        }
    }

    async fn store_with_user() -> (tempfile::TempDir, Store, Plan, User) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("bento.db")).await.unwrap();
        let plan = Plan::new("10.100.0.0/16").unwrap();
        let user = store
            .register_user("amber", "amber@example.org", None, plan.range())
            .await
            .unwrap();
        store
            .ensure_host(
                "00000000000000000000000000000001",
                "testhost",
                "qemu:///system",
            )
            .await
            .unwrap();
        (dir, store, plan, user)
    }

    async fn create_web_instance(store: &Store, user: &User, visibility: Visibility) {
        crate::test_fixtures::seed_image(store, HostId(1)).await;
        store
            .create_instance(
                bento_types::Instance {
                    uuid: crate::test_fixtures::test_uuid("1"),
                    name: "web".into(),
                    owner_id: user.id,
                    host_id: HostId(1),
                    image_name: "debian-13".into(),
                    base_checksum: crate::test_fixtures::seeded_checksum(),
                    arch: crate::test_fixtures::host_arch(),
                    state: bento_types::State::Stopped,
                    desired_state: bento_types::DesiredState::Stopped,
                    hardware: bento_types::HardwareState::Current,
                    address: "10.100.0.2".parse().unwrap(),
                    mac: "52:54:00:00:00:01".parse().unwrap(),
                    vcpu: 2,
                    memory_mib: 2048,
                    disk_gib: 20,
                    nested: false,
                    ksm: true,
                    http_port: 0,
                    visibility,
                    created_at: OffsetDateTime::now_utc(),
                    last_seen_at: None,
                    slot: None,
                },
                std::time::Duration::from_secs(1),
                bento_types::Capacity::unbounded(),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn off_instance_keeps_ssh_only() {
        let (_dir, store, plan, user) = store_with_user().await;
        create_web_instance(&store, &user, Visibility::Off).await;
        let text = build_ruleset(&store, plan, HIGH_PORTS, HostId(1))
            .await
            .unwrap()
            .render()
            .unwrap();
        assert!(text.contains("ip daddr 10.100.0.2 tcp dport { 22 } accept"));
        assert!(!text.contains("3000-9999"));
    }

    #[tokio::test]
    async fn reload_always_applies() {
        let (_dir, store, plan, _) = store_with_user().await;
        let applier = Arc::new(RecordingApplier::default());
        let firewall = Firewall::new(store.clone(), plan, applier.clone(), HIGH_PORTS, HostId(1));
        firewall.reload().await.unwrap();
        firewall.reload().await.unwrap();
        assert_eq!(applier.0.lock().unwrap().len(), 2);
        store
            .register_user("blair", "blair@example.org", None, plan.range())
            .await
            .unwrap();
        firewall.reload().await.unwrap();
        assert_eq!(applier.0.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_flushed_table_is_restored_by_the_next_reload() {
        let (_dir, store, plan, _) = store_with_user().await;
        let applier = Arc::new(RecordingApplier::default());
        let firewall = Firewall::new(store, plan, applier.clone(), HIGH_PORTS, HostId(1));
        firewall.reload().await.unwrap();
        // `nft flush ruleset` empties the kernel. The recorder stands for it.
        applier.0.lock().unwrap().clear();
        firewall.reload().await.unwrap();
        assert_eq!(applier.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn two_processes_do_not_leave_a_stale_table() {
        let (_dir, store, plan, user) = store_with_user().await;
        create_web_instance(&store, &user, Visibility::Public).await;
        let applier = Arc::new(RecordingApplier::default());
        let range = HIGH_PORTS;
        let serve = Firewall::new(store.clone(), plan, applier.clone(), range, HostId(1));
        let sshd = Firewall::new(store.clone(), plan, applier.clone(), range, HostId(1));
        serve.reload().await.unwrap();
        let public = applier.0.lock().unwrap().last().cloned().unwrap();
        store
            .set_visibility(crate::test_fixtures::test_uuid("1"), Visibility::Off)
            .await
            .unwrap();
        sshd.reload().await.unwrap();
        assert_ne!(applier.0.lock().unwrap().last(), Some(&public));
        store
            .set_visibility(crate::test_fixtures::test_uuid("1"), Visibility::Public)
            .await
            .unwrap();
        serve.reload().await.unwrap();
        assert_eq!(applier.0.lock().unwrap().last(), Some(&public));
    }

    #[tokio::test]
    async fn serve_and_sshd_render_the_same_table() {
        let (_dir, store, plan, user) = store_with_user().await;
        // A public VM is the one that makes the proxy range show in the text.
        create_web_instance(&store, &user, Visibility::Public).await;
        let mut cfg = bento_config::Config::default();
        cfg.listen.proxy_port_min = 20000;
        cfg.listen.proxy_port_max = 20999;
        let first = Arc::new(RecordingApplier::default());
        let second = Arc::new(RecordingApplier::default());
        Firewall::for_config(store.clone(), plan, &cfg, first.clone(), HostId(1))
            .reload()
            .await
            .unwrap();
        Firewall::for_config(store, plan, &cfg, second.clone(), HostId(1))
            .reload()
            .await
            .unwrap();
        let first = first.0.lock().unwrap().clone();
        assert_eq!(first, *second.0.lock().unwrap());
        assert!(first[0].contains("20000-20999"), "{}", first[0]);
    }
}
