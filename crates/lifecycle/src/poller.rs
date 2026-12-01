use std::collections::{HashMap, HashSet};
use std::future::Future;

use bento_types::{Instance, InstanceId, State, error_chain};
use tokio::time::Instant;

use crate::manager::lock;
use crate::state::{SeedSettle, poll_observation};
use crate::{Error, Manager, Result};

impl Manager {
    /// Runs one observed-state poll of this machine (SPEC 14.6): updates all
    /// rows together, then finishes first boot for running instances whose
    /// seed has settled (SPEC 14.7).
    pub async fn poll_once(&self) -> Result<()> {
        let domains = match self.hyp.list().await {
            Ok(domains) => domains,
            Err(source) => {
                // No answer is no proof of an unbroken run (SPEC 14.7).
                lock(&self.settle).clear();
                return Err(Error::HypervisorHost {
                    action: "list domains",
                    source,
                });
            }
        };
        let listed: HashMap<InstanceId, State> = domains
            .into_iter()
            .map(|domain| (domain.uuid, domain.state))
            .collect();
        let instances = self
            .store
            .instances_on_host(self.host_id)
            .await
            .map_err(Error::Store)?;
        let restoring = self.is_restoring(self.host_id);

        // A domain without a row passes through; the store ignores it.
        let mut writes = listed.clone();
        for row in &instances {
            if let Some(&state) = listed.get(&row.uuid) {
                match poll_observation(row.state, Some(state), restoring) {
                    Some(next) => writes.insert(row.uuid, next),
                    None => writes.remove(&row.uuid),
                };
            }
        }
        self.store
            .update_observed_states(writes)
            .await
            .map_err(Error::Store)?;

        // libvirt is authoritative (SPEC 14.1). A row with no listed domain
        // is not running, whatever it says. The list is a moment old, so
        // libvirt is asked about that one domain before the row changes: a
        // domain that a start or a create made since is not a missing one.
        for row in instances
            .iter()
            .filter(|row| !listed.contains_key(&row.uuid))
        {
            let domain = match self.hyp.state(&row.name).await {
                Ok(state) => Some(state),
                Err(bento_hypervisor::Error::DomainNotFound(_)) => None,
                Err(error) => {
                    tracing::warn!(instance = %row.name, error = %error_chain(&error), "state not read");
                    continue;
                }
            };
            let Some(next) = poll_observation(row.state, domain, restoring) else {
                continue;
            };
            if let Err(error) = self.store.set_observed_state(row.uuid, next).await {
                tracing::warn!(instance = %row.name, error = %error_chain(&*error), "state not recorded");
            }
        }
        self.finish_settled_first_boots(&instances, &listed).await;
        Ok(())
    }

    /// Advances the seed settle table with this poll and cleans up the
    /// instances that settled (SPEC 14.7).
    async fn finish_settled_first_boots(
        &self,
        instances: &[Instance],
        listed: &HashMap<InstanceId, State>,
    ) {
        let now = Instant::now();
        let mut due = Vec::new();
        {
            let mut table = lock(&self.settle);
            table.retain_rows(&instances.iter().map(|row| row.uuid).collect::<HashSet<_>>());
            for row in instances {
                let running = row.state != State::Provisioning
                    && listed.get(&row.uuid) == Some(&State::Running);
                let seed_present = self.seed_iso_path(row.uuid).exists();
                if table.observe(row.uuid, seed_present, running, now) == SeedSettle::Settled {
                    due.push(row);
                }
            }
        }
        for instance in due {
            match self.finish_first_boot(instance).await {
                Ok(true) => lock(&self.settle).set(instance.uuid, SeedSettle::Untracked),
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    instance = %instance.name,
                    error = %error_chain(&error),
                    "first boot cleanup failed; retrying at the next poll"
                ),
            }
        }
    }

    /// Polls at the configured interval until `shutdown` resolves.
    pub async fn run_poller<F>(&self, shutdown: F)
    where
        F: Future<Output = ()> + Send,
    {
        tokio::pin!(shutdown);
        let mut interval = tokio::time::interval(self.poll_every);
        interval.tick().await;
        loop {
            tokio::select! {
                () = &mut shutdown => return,
                _ = interval.tick() => {
                    if let Err(error) = self.poll_once().await {
                        tracing::warn!(error = %error_chain(&error), "poll failed");
                    }
                }
            }
        }
    }

    /// Detaches and deletes the owner's public-key seed after a settled
    /// first boot (SPEC 6.3, 14.7). Redefinition changes the persistent
    /// domain; the live device stays until the guest stops. Returns whether
    /// the cleanup is complete: `false` means an action holds the instance or
    /// the row is `provisioning`, and the next poll tries again.
    pub(crate) async fn finish_first_boot(&self, snapshot: &Instance) -> Result<bool> {
        let path = self.seed_iso_path(snapshot.uuid);
        if !path.exists() {
            return Ok(true);
        }
        // An action on this instance is running. The seed stays, so the
        // sweep does not wait behind one slow action.
        let Some(_guard) = self.try_lock_instance(snapshot.uuid) else {
            return Ok(false);
        };
        // The caller's row can predate a resize that just ended, and its XML
        // would put the old size back.
        let instance = self
            .store
            .instance(snapshot.uuid)
            .await
            .map_err(Error::Store)?;
        // A row a crash left `provisioning` has no settled boot (SPEC 14.4).
        if instance.state == State::Provisioning {
            return Ok(false);
        }
        if let Some(definer) = &self.definer {
            let xml = self.domain_xml_for(&instance, false).await?;
            definer.define(&xml).await.map_err(|source| {
                Error::hypervisor("detach the seed ISO", &instance.name, source)
            })?;
        } else {
            tracing::warn!(
                instance = %instance.name,
                "hypervisor cannot redefine; the CD-ROM stays in the definition until the next redefine"
            );
        }
        bento_cloudinit::delete(&path).map_err(|source| Error::SeedDelete {
            name: instance.name.clone(),
            source,
        })?;
        tracing::info!(instance = %instance.name, "first boot complete; seed ISO removed");
        Ok(true)
    }
}
