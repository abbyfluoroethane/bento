//! Routes and proxy ARP for the controller's own machine (SPEC 3.4, 9.4).
//!
//! `serve` writes the nftables table and the user bridges of its own machine.
//! A machine also needs routes to the slots that other machines own, and proxy
//! ARP on its bridges. A runner installs them on its own machine; for the
//! controller's machine `serve` does the same work through the same
//! description, so no `[[runners]]` entry is needed for it.

use bento_network::InterfaceFlag;

use super::NetworkSync;

impl NetworkSync {
    /// Converges the routes and proxy ARP of the controller's machine to the
    /// network state the database describes. A machine that has never had a
    /// remote slot is left alone, so a single-machine deployment runs no
    /// `ip` command.
    ///
    /// A route failure is recorded as the machine's network result, which
    /// placement reads (SPEC 15.7). A bridge that does not exist yet is only
    /// logged: the convergence loop creates it, and the next poll retries.
    pub(crate) async fn converge_local(&self) {
        let host_id = self.controller_host_id;
        let result = self.apply_local().await;
        match result {
            Ok(()) => {
                if self.local_routed.load(std::sync::atomic::Ordering::Relaxed) {
                    self.record_result(host_id, None).await;
                }
            }
            Err(error) => {
                tracing::warn!(%error, "routes of the controller machine not applied");
                self.record_result(host_id, Some(format!("{error:#}")))
                    .await;
            }
        }
    }

    async fn apply_local(&self) -> anyhow::Result<()> {
        let network = crate::netstate::machine_network(
            &self.store,
            self.plan,
            self.high_ports,
            self.controller_host_id,
            self.controller_host_id,
        )
        .await?;
        let routed = self.local_routed.load(std::sync::atomic::Ordering::Relaxed);
        if network.remote_slots.is_empty() && !routed {
            return Ok(());
        }
        network.check()?;

        let converged = bento_network::converge(self.routes.as_ref(), &network.routes()?).await?;
        self.local_routed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if !converged.added.is_empty() || !converged.removed.is_empty() {
            tracing::info!(
                added = converged.added.len(),
                removed = converged.removed.len(),
                unchanged = converged.unchanged,
                "routes of the controller machine changed"
            );
        }

        // User bridges only, never host-wide (SPEC 9.4).
        for bridge in network.proxy_arp_bridges() {
            for flag in [InterfaceFlag::Forwarding, InterfaceFlag::ProxyArp] {
                if let Err(error) = self.routes.enable_interface_flag(&bridge, flag).await {
                    tracing::warn!(%bridge, ?flag, %error, "interface flag not set");
                }
            }
        }
        Ok(())
    }
}
