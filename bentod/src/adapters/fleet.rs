//! Builds instances on whichever machine runs them, and restores a runner.

use std::{path::PathBuf, sync::Arc};

use anyhow::Context as _;
use async_trait::async_trait;
use bento_hypervisor::Hypervisor;
use bento_lifecycle::SeamError as LifecycleError;
use bento_store::Store;
use bento_types::{Arch, HostId, Instance, InstanceId, State};

use crate::runners::InstanceSync;

/// Builds an instance on whichever machine will run it. The
/// controller's own machine is built in-process; any other is reached
/// through its runner.
pub(crate) struct RunnerFleet {
    pub(crate) store: Store,
    pub(crate) images: Arc<bento_images::Store>,
    pub(crate) seeds: Arc<bento_cloudinit::Builder>,
    pub(crate) hypervisor: Arc<bento_hypervisor::Client>,
    pub(crate) storage_dir: PathBuf,
    /// This machine.
    pub(crate) host_id: HostId,
    /// Sends work to other machines; `None` in a one-machine deployment.
    pub(crate) runners: Option<InstanceSync>,
}

impl RunnerFleet {
    fn overlay_path(&self, uuid: InstanceId) -> PathBuf {
        self.storage_dir.join(format!("{uuid}.qcow2"))
    }

    fn seed_iso_path(&self, uuid: InstanceId) -> PathBuf {
        self.storage_dir.join(format!("{uuid}-seed.iso"))
    }

    /// The runner client and host row for a machine other than this one.
    async fn remote(
        &self,
        host_id: HostId,
        action: &'static str,
    ) -> Result<(&InstanceSync, bento_types::Host), LifecycleError> {
        let runners = self
            .runners
            .as_ref()
            .ok_or_else(|| Box::new(FleetError::NoRunnerEndpoints(action)) as LifecycleError)?;
        let host = self.store.host(host_id).await?;
        Ok((runners, host))
    }

    /// Builds an instance on this machine, cleaning up after itself when
    /// a step fails.
    async fn provision_here(&self, spec: &bento_lifecycle::ProvisionSpec) -> anyhow::Result<State> {
        let uuid = spec.instance.uuid;
        let overlay = self.overlay_path(uuid);
        let seed_iso = self.seed_iso_path(uuid);
        anyhow::ensure!(
            Arch::host() == Some(spec.instance.arch),
            "this machine cannot run a {} instance",
            spec.instance.arch
        );

        self.images
            .create_overlay(
                &spec.instance.base_checksum,
                &overlay,
                spec.instance.disk_gib,
            )
            .await
            .with_context(|| format!("overlay for {uuid}"))?;

        let built = async {
            self.seeds
                .build(&spec.seed, &seed_iso)
                .await
                .with_context(|| format!("seed image for {uuid}"))?;
            let xml = bento_hypervisor::domain_xml(&bento_hypervisor::DomainSpec {
                name: spec.instance.name.clone(),
                uuid,
                vcpu: spec.instance.vcpu,
                memory_mib: spec.instance.memory_mib,
                disk_path: overlay.display().to_string(),
                iso_path: Some(seed_iso.display().to_string()),
                network: spec.network.clone(),
                mac: spec.instance.mac,
                nested: spec.instance.nested,
                ksm: spec.instance.ksm,
                arch: spec.instance.arch,
            })?;
            if spec.start {
                bento_hypervisor::Hypervisor::create(self.hypervisor.as_ref(), &xml).await?;
            } else {
                bento_hypervisor::Definer::define(self.hypervisor.as_ref(), &xml).await?;
            }
            anyhow::Ok(())
        }
        .await;

        if let Err(error) = built {
            self.remove_files(uuid).await;
            return Err(error);
        }
        // The domain was just created; if libvirt cannot say, read it as stopped
        // and let the poller correct it.
        Ok(self
            .hypervisor
            .state(&spec.instance.name, uuid)
            .await
            .unwrap_or(State::Stopped))
    }

    /// Removes the overlay and seed image of an instance that is gone or never
    /// finished. Failures are logged: the caller is already reporting the
    /// real reason.
    async fn remove_files(&self, uuid: InstanceId) {
        for path in [self.seed_iso_path(uuid), self.overlay_path(uuid)] {
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(
                    path = %path.display(),
                    %error,
                    "could not remove the file of an instance that is gone"
                ),
            }
        }
    }
}

#[async_trait]
impl bento_lifecycle::Fleet for RunnerFleet {
    async fn provision(
        &self,
        spec: &bento_lifecycle::ProvisionSpec,
    ) -> Result<State, LifecycleError> {
        if spec.host_id == self.host_id {
            return Ok(self.provision_here(spec).await?);
        }
        let (runners, host) = self.remote(spec.host_id, "build an instance").await?;
        Ok(runners.provision(&host, spec).await?)
    }

    async fn copy(&self, spec: &bento_lifecycle::CopySpec) -> Result<State, LifecycleError> {
        let host_id = spec.provision.host_id;
        if host_id == self.host_id {
            // The manager copies this machine's own overlays itself.
            return Err(Box::new(FleetError::LocalCopy));
        }
        let (runners, host) = self.remote(host_id, "copy an instance").await?;
        Ok(runners.copy(&host, spec).await?)
    }

    async fn discard(&self, instance: &Instance) -> Result<(), LifecycleError> {
        if instance.host_id == self.host_id {
            // A build on this machine removed its own files when it failed.
            return Ok(());
        }
        let (runners, host) = self.remote(instance.host_id, "remove an instance").await?;
        Ok(runners.discard(&host, instance).await?)
    }

    async fn hypervisor(&self, host_id: HostId) -> Option<Arc<dyn bento_hypervisor::Hypervisor>> {
        if host_id == self.host_id {
            return Some(self.hypervisor.clone());
        }
        // Read on every call, not cached: an action sent to a stale endpoint
        // would act on nothing and report success.
        let runners = self.runners.clone()?;
        let host = self.store.host(host_id).await.ok()?;
        Some(Arc::new(crate::runners::RunnerHypervisor::new(
            runners, host,
        )))
    }

    async fn redefine(
        &self,
        spec: &bento_lifecycle::RedefineSpec,
    ) -> Result<State, LifecycleError> {
        if spec.host_id == self.host_id {
            // The manager redefines this machine's own domains itself.
            return Err(Box::new(FleetError::LocalRedefine));
        }
        let (runners, host) = self.remote(spec.host_id, "redefine an instance").await?;
        let instance = &spec.instance;
        let request = bento_runner::RedefineRequest {
            instance: bento_runner::InstanceRef {
                uuid: instance.uuid,
                name: instance.name.clone(),
            },
            previous_name: spec.previous_name.clone(),
            vcpu: instance.vcpu,
            memory_mib: instance.memory_mib,
            nested: instance.nested,
            ksm: instance.ksm,
            network: spec.network.clone(),
            mac: instance.mac,
            arch: instance.arch,
        };
        Ok(runners.redefine(&host, request).await?)
    }

    async fn resize_disk(
        &self,
        host_id: HostId,
        instance: &Instance,
        disk_gib: u64,
    ) -> Result<(), LifecycleError> {
        if host_id == self.host_id {
            // The manager resizes this machine's own overlays itself.
            return Err(Box::new(FleetError::LocalResize));
        }
        let (runners, host) = self.remote(host_id, "resize a disk").await?;
        runners
            .resize_disk(
                &host,
                bento_runner::InstanceRef {
                    uuid: instance.uuid,
                    name: instance.name.clone(),
                },
                disk_gib,
            )
            .await?;
        Ok(())
    }

    async fn deprovision(
        &self,
        host_id: HostId,
        instance: &Instance,
    ) -> Result<(), LifecycleError> {
        if host_id == self.host_id {
            self.remove_files(instance.uuid).await;
            return Ok(());
        }
        // Another machine removed its own files when it undefined the domain.
        Ok(())
    }
}

/// A refusal raised by the fleet adapter itself. Store and runner failures
/// pass through with their own types, so a missing host stays a 404.
#[derive(Debug, thiserror::Error)]
enum FleetError {
    #[error("this deployment has no runner endpoints, so it cannot {0} on another machine")]
    NoRunnerEndpoints(&'static str),
    #[error("this machine redefines its own domains locally, not through the fleet")]
    LocalRedefine,
    #[error("this machine copies its own disks locally, not through the fleet")]
    LocalCopy,
    #[error("this machine resizes its own disks locally, not through the fleet")]
    LocalResize,
}

/// Restores the instances of one runner through the lifecycle manager.
pub(crate) struct RunnerRestore(pub(crate) Arc<bento_lifecycle::Manager>);

#[async_trait]
impl crate::runners::HostRestore for RunnerRestore {
    async fn restore_host(&self, host_id: HostId) -> anyhow::Result<()> {
        Ok(self.0.restore_host(host_id).await?)
    }
}
