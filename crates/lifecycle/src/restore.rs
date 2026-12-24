use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bento_hypervisor::Hypervisor;
use bento_types::{HostId, Instance, InstanceId, State, error_chain};

use crate::manager::lock;
use crate::state::{DesiredCause, ObservedCause};
use crate::{Error, Manager, Result};

impl Manager {
    /// Restores each instance of this machine to its last desired state
    /// after a reboot. Starts run in batches, and every batch
    /// reaches `running` or times out before the next, which avoids a
    /// memory and disk spike.
    pub async fn restore(&self) -> Result<()> {
        let _restoring = Restoring::raise(self, self.host_id);
        let domains = self
            .hyp
            .list()
            .await
            .map_err(|source| Error::HypervisorHost {
                action: "list domains",
                source,
            })?;
        if let Some(clearer) = &self.autostart_clearer {
            for domain in &domains {
                if let Err(error) = clearer.clear_autostart(&domain.name).await {
                    tracing::warn!(domain = %domain.name, error = %error_chain(&error), "autostart not cleared");
                }
            }
        } else {
            tracing::warn!(
                "hypervisor cannot clear autostart; persistent definitions catch up when redefined"
            );
        }
        let states = domain_states(domains);
        self.settle_provisioning(self.host_id, &states).await?;
        let known: HashSet<InstanceId> = states.keys().copied().collect();
        // This also clears a `starting` that an interrupted restore left on a
        // row whose domain is shut off. The store leaves `provisioning` rows
        // alone.
        self.store
            .update_observed_states(states)
            .await
            .map_err(Error::Store)?;
        self.start_queued(self.host_id, &self.hyp, &known).await
    }

    /// Restores the instances of one machine with the rules of
    /// [`Manager::restore`], through that machine's hypervisor. The runner
    /// agent triggers it after the machine restarts.
    ///
    /// Two calls for one machine start a VM once: each start holds the
    /// instance lock and reads the row again first. A runner's observer
    /// writes its observed states, so this call settles only the rows that a
    /// crash left `provisioning`.
    pub async fn restore_host(&self, host_id: HostId) -> Result<()> {
        let hyp = self.hyp_of_host(host_id).await?;
        let _restoring = Restoring::raise(self, host_id);
        let domains = hyp.list().await.map_err(|source| Error::HypervisorHost {
            action: "list domains",
            source,
        })?;
        let states = domain_states(domains);
        self.settle_provisioning(host_id, &states).await?;
        let known: HashSet<InstanceId> = states.keys().copied().collect();
        self.start_queued(host_id, &hyp, &known).await
    }

    /// True while a restore of that machine runs. Its observer must then
    /// leave a `starting` row alone, as the local poll does.
    pub fn is_restoring(&self, host_id: HostId) -> bool {
        lock(&self.restoring).contains_key(&host_id)
    }

    /// Handles the rows of one machine that are still `provisioning` when a
    /// restore starts. Each is a create that a crash cut short,
    /// unless that create still runs, here or in `sshd`: its action lock is
    /// then held and the row is left alone.
    ///
    /// A row whose domain exists takes the state libvirt shows. A row with
    /// no domain becomes a stopped instance with desired state stopped, so
    /// nothing starts it. The user removes it or creates it again.
    async fn settle_provisioning(
        &self,
        host_id: HostId,
        domains: &HashMap<InstanceId, State>,
    ) -> Result<()> {
        let rows = self
            .store
            .provisioning_instances(host_id)
            .await
            .map_err(Error::Store)?;
        for row in rows {
            let Some(_guard) = self.try_lock_instance(row.uuid) else {
                continue;
            };
            let domain = domains.get(&row.uuid).copied();
            let cause = domain.map_or(ObservedCause::SettleWithoutDomain, |state| {
                ObservedCause::SettleWithDomain(state)
            });
            let outcome = async {
                let observed = cause.next(Some(row.state))?;
                let changed = self
                    .store
                    .finish_provisioning(row.uuid, observed)
                    .await
                    .map_err(Error::Store)?;
                if changed && domain.is_none() {
                    self.record_desired(row.uuid, DesiredCause::SettleWithoutDomain)
                        .await?;
                }
                Ok::<_, Error>(changed)
            }
            .await;
            match (outcome, domain) {
                (Ok(true), Some(_)) => tracing::info!(
                    instance = %row.name,
                    "was provisioning when bentod stopped; its domain exists, state taken from libvirt"
                ),
                (Ok(true), None) => tracing::warn!(
                    instance = %row.name,
                    "was provisioning when bentod stopped and has no domain; it is now a stopped instance: remove it or create it again"
                ),
                (Ok(false), _) => {}
                (Err(error), _) => tracing::warn!(
                    instance = %row.name,
                    error = %error_chain(&error),
                    "provisioning row not settled"
                ),
            }
        }
        Ok(())
    }

    /// Starts the desired-running, observed-stopped instances of one machine
    /// in batches.
    async fn start_queued(
        &self,
        host_id: HostId,
        hyp: &Arc<dyn Hypervisor>,
        known: &HashSet<InstanceId>,
    ) -> Result<()> {
        let instances = self
            .store
            .instances_to_restore(host_id)
            .await
            .map_err(Error::Store)?;
        if instances.is_empty() {
            tracing::info!("restore: nothing to start");
            return Ok(());
        }
        let batches = instances.len().div_ceil(self.batch_size);
        tracing::info!(count = instances.len(), batches, "restore: starting");
        for (index, batch) in instances.chunks(self.batch_size).enumerate() {
            let mut started = Vec::new();
            for queued in batch {
                if let Some(instance) = self.start_one(hyp, queued, known).await {
                    started.push(instance);
                }
            }
            for instance in started {
                self.settle_started(hyp, &instance).await;
            }
            tracing::info!(batch = index + 1, "restore: batch done");
        }
        tracing::info!("restore: complete");
        Ok(())
    }

    /// Starts one queued instance, or says why it was skipped. Returns the
    /// row as it stands, `starting`, when the domain started.
    async fn start_one(
        &self,
        hyp: &Arc<dyn Hypervisor>,
        queued: &Instance,
        known: &HashSet<InstanceId>,
    ) -> Option<Instance> {
        // A row with no domain cannot start, and `starting` would be a
        // state no start can fix. The operator sees the difference with
        // `bentod reconcile`.
        if !known.contains(&queued.uuid) {
            tracing::warn!(
                instance = %queued.name,
                "no domain in libvirt; not started. Run `bentod reconcile` to see the difference"
            );
            return None;
        }
        // The action lock and a fresh row: a `stop` or an `rm` can land
        // while an earlier batch runs, and it wins over the list read above.
        // A second restore of the same machine sees `starting` here and
        // skips the row.
        let _guard = match self.lock_instance(queued.uuid).await {
            Ok(guard) => guard,
            Err(error) => {
                tracing::warn!(instance = %queued.name, error = %error_chain(&error), "not locked; not started");
                return None;
            }
        };
        let Ok(mut instance) = self.store.instance(queued.uuid).await else {
            tracing::info!(instance = %queued.name, "gone; skipped");
            return None;
        };
        if !is_restorable(&instance) {
            tracing::info!(instance = %instance.name, "changed while queued; skipped");
            return None;
        }
        match self
            .record_observed(&instance, ObservedCause::RestoreStarts)
            .await
        {
            Ok(state) => instance.state = state,
            Err(error) => {
                tracing::warn!(instance = %instance.name, error = %error_chain(&error), "starting state not recorded");
            }
        }
        if let Err(error) = hyp.start(&instance.name, instance.uuid).await {
            tracing::warn!(instance = %instance.name, error = %error_chain(&error), "did not start");
            self.sync_observed(hyp, &instance).await;
            return None;
        }
        Some(instance)
    }

    /// Waits for a started instance to reach `running` and records it.
    async fn settle_started(&self, hyp: &Arc<dyn Hypervisor>, instance: &Instance) {
        match self.wait_running(hyp, instance).await {
            Ok(()) => {
                if let Err(error) = self
                    .record_observed(instance, ObservedCause::RestoreRunning)
                    .await
                {
                    tracing::warn!(instance = %instance.name, error = %error_chain(&error), "running state not recorded");
                }
            }
            Err(error) => {
                tracing::warn!(instance = %instance.name, error = %error_chain(&error), "did not reach running");
                self.sync_observed(hyp, instance).await;
            }
        }
    }

    async fn wait_running(&self, hyp: &Arc<dyn Hypervisor>, instance: &Instance) -> Result<()> {
        let name = &instance.name;
        let attempts = (self.start_wait.as_nanos() / self.start_poll.as_nanos()).max(1);
        let mut last = State::Stopped;
        for attempt in 0..attempts {
            last = hyp
                .state(name, instance.uuid)
                .await
                .map_err(|source| Error::hypervisor("state", name, source))?;
            if last == State::Running {
                return Ok(());
            }
            if attempt + 1 < attempts {
                tokio::time::sleep(self.start_poll).await;
            }
        }
        Err(Error::StartTimeout {
            name: name.to_owned(),
            waited: self.start_wait,
            last,
        })
    }

    /// Records the state libvirt shows after a start that failed.
    async fn sync_observed(&self, hyp: &Arc<dyn Hypervisor>, instance: &Instance) {
        let state = hyp
            .state(&instance.name, instance.uuid)
            .await
            .unwrap_or(State::Stopped);
        let cause = if instance.state == State::Starting {
            ObservedCause::RestoreFailed(state)
        } else {
            ObservedCause::Poll(state)
        };
        if let Err(error) = self.record_observed(instance, cause).await {
            tracing::warn!(instance = %instance.name, error = %error_chain(&error), "observed state not recorded");
        }
    }
}

/// A queued row is still worth starting: the user wants it running and it
/// is stopped.
fn is_restorable(instance: &Instance) -> bool {
    instance.desired_state == bento_types::DesiredState::Running && instance.state == State::Stopped
}

fn domain_states(domains: Vec<bento_hypervisor::DomainInfo>) -> HashMap<InstanceId, State> {
    domains
        .into_iter()
        .map(|domain| (domain.uuid, domain.state))
        .collect()
}

/// Marks one machine as restoring for the length of one restore, on every
/// way out.
struct Restoring<'a> {
    manager: &'a Manager,
    host_id: HostId,
}

impl<'a> Restoring<'a> {
    fn raise(manager: &'a Manager, host_id: HostId) -> Self {
        *lock(&manager.restoring).entry(host_id).or_default() += 1;
        Self { manager, host_id }
    }
}

impl Drop for Restoring<'_> {
    fn drop(&mut self) {
        let mut hosts = lock(&self.manager.restoring);
        if let Some(count) = hosts.get_mut(&self.host_id) {
            *count -= 1;
            if *count == 0 {
                hosts.remove(&self.host_id);
            }
        }
    }
}
