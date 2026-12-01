use bento_hypervisor::Error as HypervisorError;
use bento_types::{Instance, InstanceId, State, error_chain};

use crate::{Error, Manager, Result};

impl Manager {
    /// Changes an instance label without moving its UUID-derived disk or
    /// seed. The stopped domain is undefined under the old name and defined
    /// under the new one; the old name enters cooldown with no alias
    /// (SPEC 10.2, 10.3).
    pub async fn rename(&self, uuid: InstanceId, new_name: &str) -> Result<()> {
        // The lock covers the stopped check and the undefine, so a start
        // cannot land between them and lose a running guest.
        let (_guard, mut instance) = self.locked_instance(uuid).await?;
        Self::refuse_provisioning(&instance)?;
        if new_name == instance.name {
            return Ok(());
        }
        let old_name = instance.name.clone();
        let hyp = self.hyp_for(&instance).await?;
        let domain_gone = match hyp.state(&old_name).await {
            Ok(State::Stopped) => false,
            Ok(state) => {
                return Err(Error::RenameNeedsStop {
                    name: old_name,
                    state,
                });
            }
            Err(HypervisorError::DomainNotFound(_)) => true,
            Err(source) => return Err(Error::hypervisor("state", &old_name, source)),
        };
        if instance.host_id != self.host_id {
            return self
                .rename_elsewhere(instance, &old_name, new_name, domain_gone)
                .await;
        }
        // A domain that exists must be redefined under the new name, so the
        // capability is checked before the row changes. A gone domain needs
        // only the row.
        let definer = if domain_gone {
            None
        } else {
            Some(self.definer.as_ref().ok_or(Error::NoDefiner)?)
        };
        self.store
            .rename_instance(uuid, new_name, self.cooldown)
            .await
            .map_err(Error::Store)?;
        let Some(definer) = definer else {
            return Ok(());
        };
        instance.name = new_name.to_string();
        let with_iso = self.seed_iso_path(uuid).exists();
        let xml = match self.domain_xml_for(&instance, with_iso).await {
            Ok(xml) => xml,
            Err(error) => return Err(self.unwind_rename(&instance, &old_name, error).await),
        };
        match hyp.remove(&old_name).await {
            Ok(()) | Err(HypervisorError::DomainNotFound(_)) => {}
            Err(source) => {
                let error = Error::hypervisor("undefine", &old_name, source);
                return Err(self.unwind_rename(&instance, &old_name, error).await);
            }
        }
        if let Err(source) = definer.define(&xml).await {
            let mut old = instance.clone();
            old.name.clone_from(&old_name);
            if let Ok(old_xml) = self.domain_xml_for(&old, with_iso).await
                && let Err(restore_error) = definer.define(&old_xml).await
            {
                tracing::error!(
                    instance = %old_name,
                    error = %error_chain(&restore_error),
                    "domain lost in a failed rename; redefine it by hand"
                );
            }
            let error = Error::hypervisor("define", new_name, source);
            return Err(self.unwind_rename(&instance, &old_name, error).await);
        }
        Ok(())
    }

    /// Renames an instance that runs on another machine. That machine
    /// undefines the old name and defines the new one in a single redefine
    /// and keeps the disk. The local path must not run here: on another
    /// machine, `Hypervisor::remove` deletes the overlay and the seed image
    /// with the domain (SPEC 14.2).
    async fn rename_elsewhere(
        &self,
        mut instance: Instance,
        old_name: &str,
        new_name: &str,
        domain_gone: bool,
    ) -> Result<()> {
        self.store
            .rename_instance(instance.uuid, new_name, self.cooldown)
            .await
            .map_err(Error::Store)?;
        if domain_gone {
            return Ok(());
        }
        instance.name = new_name.to_string();
        if let Err(error) = self.redefine_elsewhere(&instance, Some(old_name)).await {
            return Err(self.unwind_rename(&instance, old_name, error).await);
        }
        Ok(())
    }

    /// Puts the old name back on the row and returns the cause.
    async fn unwind_rename(&self, instance: &Instance, old_name: &str, cause: Error) -> Error {
        if let Err(error) = self
            .store
            .rename_instance(instance.uuid, old_name, self.cooldown)
            .await
        {
            tracing::error!(
                instance = %old_name,
                error = %error_chain(&*error),
                "revert to the old name failed"
            );
        }
        cause
    }
}
