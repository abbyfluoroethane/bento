use bento_hypervisor::Error as HypervisorError;
use bento_types::{InstanceId, State};

use crate::{Error, Manager, Result};

impl Manager {
    /// Changes an instance label without moving its UUID-derived disk or seed.
    /// The stopped domain is undefined under the old name and redefined under
    /// the new one; the old name enters cooldown with no alias (SPEC 7.2, 7.3).
    pub async fn rename(&self, uuid: InstanceId, new_name: &str) -> Result<()> {
        // The lock covers the stopped check and the undefine, so a start
        // cannot land between them and lose a running guest (SPEC 7.3).
        let (_guard, mut instance) = self.locked_instance(uuid).await?;
        Self::refuse_provisioning(&instance)?;
        if new_name == instance.name {
            return Ok(());
        }
        let old_name = instance.name.clone();
        let hyp = self.hyp_for(&instance).await?;
        let domain_gone = match hyp.state(&old_name).await {
            Ok(State::Stopped) => false,
            Ok(state) => return Err(Error::RenameNeedsStop(format!("{old_name} is {state}"))),
            Err(HypervisorError::DomainNotFound(_)) => true,
            Err(error) => {
                return Err(Error::operation(format!(
                    "lifecycle: rename {old_name}: {error}",
                    error = bento_types::error_chain(&error)
                )));
            }
        };
        if instance.host_id != self.host_id {
            return self
                .rename_elsewhere(instance, &old_name, new_name, domain_gone)
                .await;
        }
        // A domain that exists must be redefined under the new name, so
        // the capability is checked before the row changes. A domain that
        // is gone needs only the row.
        let definer = if domain_gone {
            None
        } else {
            Some(self.definer.as_ref().ok_or_else(|| {
                Error::operation(format!(
                    "lifecycle: rename {old_name}: hypervisor cannot redefine domains"
                ))
            })?)
        };
        self.store
            .rename_instance(uuid, new_name, self.cooldown)
            .await
            .map_err(crate::actions::external)?;
        let Some(definer) = definer else {
            return Ok(());
        };
        instance.name = new_name.to_string();
        let with_iso = (self.iso_exists)(&self.seed_iso_path(uuid));
        let xml = match self.domain_xml_by_uuid(&instance, with_iso).await {
            Ok(xml) => xml,
            Err(error) => return Err(self.unwind_rename(&instance, &old_name, error).await),
        };
        match hyp.remove(&old_name).await {
            Ok(()) | Err(HypervisorError::DomainNotFound(_)) => {}
            Err(error) => {
                return Err(self
                    .unwind_rename(
                        &instance,
                        &old_name,
                        Error::operation(format!(
                            "undefine {old_name}: {error}",
                            error = bento_types::error_chain(&error)
                        )),
                    )
                    .await);
            }
        }
        if let Err(error) = definer.define(&xml).await {
            let mut old = instance.clone();
            old.name.clone_from(&old_name);
            if let Ok(old_xml) = self.domain_xml_by_uuid(&old, with_iso).await
                && let Err(restore_error) = definer.define(&old_xml).await
            {
                self.log.error(&format!(
                    "rename: domain lost; redefine it by hand: {restore_error}"
                ));
            }
            return Err(self
                .unwind_rename(
                    &instance,
                    &old_name,
                    Error::operation(format!(
                        "define {new_name}: {error}",
                        error = bento_types::error_chain(&error)
                    )),
                )
                .await);
        }
        Ok(())
    }

    /// Renames an instance that runs on another machine (MULTI-NODE 11.5).
    ///
    /// That machine undefines the old name and defines the new one in a
    /// single redefine, and keeps the disk. The local path above must not
    /// run here: on another machine, `Hypervisor::remove` deletes the
    /// overlay and the seed image along with the domain.
    async fn rename_elsewhere(
        &self,
        mut instance: bento_types::Instance,
        old_name: &str,
        new_name: &str,
        domain_gone: bool,
    ) -> Result<()> {
        self.store
            .rename_instance(instance.uuid, new_name, self.cooldown)
            .await
            .map_err(crate::actions::external)?;
        if domain_gone {
            return Ok(());
        }
        instance.name = new_name.to_string();
        if let Err(error) = self.redefine_elsewhere(&instance, Some(old_name)).await {
            return Err(self.unwind_rename(&instance, old_name, error).await);
        }
        Ok(())
    }

    async fn unwind_rename(
        &self,
        instance: &bento_types::Instance,
        old_name: &str,
        cause: Error,
    ) -> Error {
        if let Err(error) = self
            .store
            .rename_instance(instance.uuid, old_name, self.cooldown)
            .await
        {
            self.log.error(&format!(
                "rename: revert to old name failed: {error}",
                error = bento_types::error_chain(&*error)
            ));
        }
        Error::operation(format!(
            "lifecycle: rename {old_name} to {}: {}",
            instance.name,
            bento_types::error_chain(&cause)
        ))
    }
}
