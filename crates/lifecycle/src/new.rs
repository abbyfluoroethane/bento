use bento_cloudinit::Seed;
use bento_network::GuestNetwork;
use bento_types::{
    Arch, Checksum, DesiredState, HardwareState, HostId, Instance, InstanceId, Placing, SlotNumber,
    State, User, Visibility, error_chain,
};

use crate::manager::allocate_in_owned_slot;
use crate::state::{DesiredCause, ObservedCause};
use crate::{Error, Manager, Placed, ProvisionSpec, Result};

/// The one account cloud-init creates in every instance. A fixed name lets
/// the SSH frontend authenticate to every guest (SPEC 6.3, 12).
pub const GUEST_USER: &str = "bento";

const GIB: u64 = 1 << 30;

/// Everything the frontend resolved for a new instance.
#[derive(Debug, Clone)]
pub struct NewRequest {
    pub name: String,
    pub owner: User,
    /// The machine that received the request. Used only when exactly one
    /// machine can take an instance; otherwise placement chooses
    /// (SPEC 8.2).
    pub host_id: HostId,
    /// Owner public keys installed by cloud-init (SPEC 6.3).
    pub ssh_keys: Vec<String>,
    pub image_name: String,
    /// The architecture the user asked for. `None` takes whatever the
    /// chosen machine runs (SPEC 8.2).
    pub arch: Option<Arch>,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub nested: bool,
    /// Same-page merging is on unless this is set (SPEC 6.5).
    pub disable_ksm: bool,
    pub http_port: u16,
}

/// The image an instance is backed by.
pub(crate) struct Backing {
    pub(crate) image_name: String,
    pub(crate) base_checksum: Checksum,
    pub(crate) arch: Arch,
}

impl NewRequest {
    pub(crate) fn check_sizes(&self, message: &'static str) -> Result<()> {
        if self.vcpu == 0 || self.memory_mib == 0 || self.disk_gib == 0 {
            return Err(Error::Invalid(message));
        }
        Ok(())
    }

    /// The row of a new instance, `provisioning` until its create ends. The
    /// poll and restore leave it alone (SPEC 14.4). The address came from a
    /// slot this machine owns, so it alone says where the instance runs
    /// (SPEC 9.1).
    pub(crate) fn provisioning_row(
        &self,
        uuid: InstanceId,
        host_id: HostId,
        backing: Backing,
        address: std::net::Ipv4Addr,
        slot: SlotNumber,
    ) -> Instance {
        Instance {
            uuid,
            name: self.name.clone(),
            owner_id: self.owner.id,
            host_id,
            image_name: backing.image_name,
            base_checksum: backing.base_checksum,
            arch: backing.arch,
            state: ObservedCause::Insert
                .next(None)
                .unwrap_or(State::Provisioning),
            desired_state: DesiredCause::Create
                .target()
                .unwrap_or(DesiredState::Running),
            hardware: HardwareState::Current,
            address,
            mac: bento_network::mac(uuid),
            vcpu: self.vcpu,
            memory_mib: self.memory_mib,
            disk_gib: self.disk_gib,
            nested: self.nested,
            ksm: !self.disable_ksm,
            http_port: self.http_port,
            visibility: Visibility::Off,
            created_at: time::OffsetDateTime::now_utc(),
            last_seen_at: None,
            slot: Some(slot),
        }
    }
}

impl Manager {
    /// Creates a capacity-checked row, assigns network identity, creates the
    /// overlay and seed, then defines and starts the domain (SPEC 14.4).
    /// A failure after the insert unwinds the partial work.
    pub async fn create(&self, request: NewRequest) -> Result<Instance> {
        if request.name.is_empty() {
            return Err(Error::Invalid("a new instance needs a name"));
        }
        if request.image_name.is_empty() {
            return Err(Error::Invalid("a new instance needs an image"));
        }
        request.check_sizes("a new instance needs positive vcpu, memory, and disk")?;
        self.check_vcpu(request.vcpu)?;
        if request.nested {
            self.check_nested()?;
        }
        let image = self
            .store
            .image(&request.image_name)
            .await
            .map_err(Error::Store)?;
        if image.is_retired() {
            return Err(Error::ImageRetired(request.image_name.clone()));
        }
        let subnet = request.owner.subnet;
        let placed = self.place(&request).await?;
        let host_id = placed.host_id;
        // The overlay cannot be smaller than the image behind it (SPEC 7.6).
        if let Some(virtual_size) = placed.version.virtual_size
            && request.disk_gib.saturating_mul(GIB) < virtual_size
        {
            return Err(Error::DiskTooSmall {
                image_name: request.image_name.clone(),
                min_gib: virtual_size.div_ceil(GIB),
            });
        }
        let (address, slot) = allocate_in_owned_slot(&self.store, host_id, subnet).await?;
        let uuid = InstanceId::random();
        let mut instance = request.provisioning_row(
            uuid,
            host_id,
            Backing {
                image_name: request.image_name.clone(),
                base_checksum: placed.version.checksum.clone(),
                arch: placed.version.arch,
            },
            address,
            slot,
        );
        // The ceiling of the machine that will run the instance (SPEC 8.1).
        let capacity = self
            .store
            .host_capacity(host_id)
            .await
            .map_err(Error::Store)?;
        // Held until the create ends, so a remove, a start, or the first-boot
        // cleanup cannot act on a half-built instance (SPEC 14.3).
        let _guard = self.lock_instance(uuid).await;
        self.store
            .create_instance(instance.clone(), self.cooldown, capacity)
            .await
            .map_err(Error::Store)?;
        let guest = match GuestNetwork::new(subnet, address, Some(&self.dns)) {
            Ok(guest) => guest,
            Err(error) => return Err(self.unwind_new(&instance, error.into(), false).await),
        };
        let network = match self.user_network_name(&request.owner) {
            Ok(name) => name,
            Err(error) => return Err(self.unwind_new(&instance, error, false).await),
        };
        let spec = ProvisionSpec {
            host_id,
            instance: instance.clone(),
            network,
            seed: seed(&instance, &request, &guest),
            start: true,
        };
        // The machine that runs the instance builds it and removes its own
        // partial work; only the row is left for this side (SPEC 15.6).
        let observed = match self.fleet.provision(&spec).await {
            Ok(state) => state,
            Err(error) => return Err(self.unwind_new(&instance, Error::Fleet(error), true).await),
        };
        instance.state = self.end_provisioning(&instance, observed).await;
        tracing::info!(instance = %request.name, "created");
        Ok(instance)
    }

    /// Chooses the machine for a new instance and the version of the image
    /// it backs the instance with (SPEC 8.2). A deployment with one machine
    /// that can take an instance keeps using it, so it needs no health poll.
    async fn place(&self, request: &NewRequest) -> Result<Placed> {
        let placeable = self.store.placeable_hosts().await.map_err(Error::Store)?;
        if placeable <= 1 {
            let version = self
                .store
                .host_current_version(request.host_id, &request.image_name)
                .await
                .map_err(Error::Store)?
                .filter(|version| request.arch.is_none_or(|arch| arch == version.arch))
                .ok_or_else(|| Error::NoImageOnHost {
                    image_name: request.image_name.clone(),
                    arch: request.arch,
                })?;
            return Ok(Placed {
                host_id: request.host_id,
                version,
            });
        }
        self.store
            .choose_host(Placing {
                vcpu: request.vcpu,
                memory_mib: request.memory_mib,
                disk_gib: request.disk_gib,
                image_name: request.image_name.clone(),
                arch: request.arch,
            })
            .await
            .map_err(Error::Store)
    }

    /// Ends `provisioning` with the state the machine reported and returns
    /// the state the row now has. When the write fails the row stays
    /// `provisioning`: the poll leaves it, the next start of bentod settles
    /// it from libvirt, and a remove always works (SPEC 14.4).
    pub(crate) async fn end_provisioning(&self, instance: &Instance, reported: State) -> State {
        let observed = ObservedCause::CreateEnded(reported)
            .next(Some(instance.state))
            .unwrap_or(reported);
        match self
            .store
            .finish_provisioning(instance.uuid, observed)
            .await
        {
            Ok(true) => {}
            Ok(false) => tracing::warn!(
                instance = %instance.name,
                "no longer provisioning; its state was not recorded"
            ),
            Err(error) => tracing::warn!(
                instance = %instance.name,
                error = %error_chain(&*error),
                "observed state not recorded; the row stays provisioning until bentod restarts"
            ),
        }
        observed
    }

    /// Turns a kept `provisioning` row into a stopped instance whose desired
    /// state is stopped (SPEC 14.4).
    async fn keep_row_stopped(&self, instance: &Instance) {
        let observed = ObservedCause::KeepFailedCreate
            .next(Some(instance.state))
            .unwrap_or(State::Stopped);
        if let Err(error) = self
            .store
            .finish_provisioning(instance.uuid, observed)
            .await
        {
            tracing::warn!(
                instance = %instance.name,
                error = %error_chain(&*error),
                "row not set to stopped"
            );
        }
        if let Err(error) = self
            .record_desired(instance.uuid, DesiredCause::KeepFailedCreate)
            .await
        {
            tracing::warn!(
                instance = %instance.name,
                error = %error_chain(&error),
                "desired state not set to stopped"
            );
        }
    }

    /// Deletes the row of an instance that could not be built, and keeps the
    /// lock table tidy. A failed delete is logged: the cause is the error
    /// the caller needs.
    async fn delete_failed_row(&self, instance: &Instance) {
        match self.store.delete_instance(instance.uuid).await {
            Ok(_) => self.forget(instance.uuid),
            Err(error) => tracing::warn!(
                instance = %instance.name,
                error = %error_chain(&*error),
                "row of a failed build not deleted"
            ),
        }
    }

    /// Removes the row and the local files of a copy that failed. A copy is
    /// built here, so this side made the files and removes them.
    pub(crate) async fn unwind_copy(&self, instance: &Instance, cause: Error) -> Error {
        if let Err(error) = bento_cloudinit::delete(self.seed_iso_path(instance.uuid)) {
            tracing::warn!(instance = %instance.name, error = %error_chain(&error), "seed ISO not removed");
        }
        if let Err(error) = crate::fs::remove_file(&self.overlay_path(instance.uuid)).await {
            tracing::warn!(instance = %instance.name, error = %error_chain(&error), "overlay not removed");
        }
        self.delete_failed_row(instance).await;
        tracing::warn!(instance = %instance.name, error = %error_chain(&cause), "copy failed, partial work unwound");
        cause
    }

    /// Removes the row of an instance that could not be built. The machine
    /// that tried to build it removed its own files before it reported the
    /// failure. `sent` says whether the machine was asked to build it: before
    /// that, it holds no domain.
    pub(crate) async fn unwind_new(&self, instance: &Instance, cause: Error, sent: bool) -> Error {
        // An error from another machine does not prove that it did nothing:
        // a timeout or a lost reply can follow a finished create. The row
        // is the only record of that domain and its address, so it goes only
        // after the machine confirms the domain is gone (SPEC 14.4).
        if sent
            && instance.host_id != self.host_id
            && let Err(unconfirmed) = self.remove_remote_domain(instance).await
        {
            tracing::warn!(
                instance = %instance.name,
                error = %error_chain(&cause),
                "create failed, row kept"
            );
            // Desired stopped keeps restore from starting a domain that may
            // be half built (SPEC 14.5).
            self.keep_row_stopped(instance).await;
            return Error::RowKept {
                name: instance.name.clone(),
                unconfirmed: Box::new(unconfirmed),
                cause: Box::new(cause),
            };
        }
        self.delete_failed_row(instance).await;
        tracing::warn!(instance = %instance.name, error = %error_chain(&cause), "create failed, partial work unwound");
        cause
    }

    /// Removes the domain of an instance that failed to build on another
    /// machine, when that machine has one. A domain is matched by UUID, never
    /// by name alone, so a domain that belongs to something else stays.
    async fn remove_remote_domain(&self, instance: &Instance) -> Result<()> {
        let hyp = self.hyp_for(instance).await?;
        let domains = hyp
            .list()
            .await
            .map_err(|source| Error::hypervisor("list domains", &instance.name, source))?;
        if !domains.iter().any(|domain| domain.uuid == instance.uuid) {
            return Ok(());
        }
        match hyp.remove(&instance.name).await {
            Ok(()) | Err(bento_hypervisor::Error::DomainNotFound(_)) => Ok(()),
            Err(source) => Err(Error::hypervisor("remove", &instance.name, source)),
        }
    }
}

pub(crate) fn seed(instance: &Instance, request: &NewRequest, guest: &GuestNetwork) -> Seed {
    Seed {
        instance_id: instance.uuid,
        hostname: request.name.clone(),
        user_name: GUEST_USER.to_string(),
        authorized_keys: request.ssh_keys.clone(),
        mac: instance.mac,
        address_cidr: guest.address,
        gateway: guest.gateway,
        dns: guest.dns[0],
    }
}
