use std::collections::HashSet;

use bento_hypervisor::DomainInfo;
use bento_types::Instance;

use crate::{Error, Manager, Result};

/// The disagreement between libvirt and the database (SPEC 8.3). Operators
/// inspect and correct it by hand.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReconcileReport {
    pub domains_without_rows: Vec<DomainInfo>,
    pub rows_without_domains: Vec<Instance>,
}

impl ReconcileReport {
    pub fn is_empty(&self) -> bool {
        self.domains_without_rows.is_empty() && self.rows_without_domains.is_empty()
    }
}

impl Manager {
    /// Compares this machine's domains and rows by UUID (SPEC 8.3). Other
    /// machines' domains are not visible in local libvirt. It never writes
    /// or deletes: a reconciliation bug that deleted a domain would be worse
    /// than a wrong row.
    pub async fn reconcile(&self) -> Result<ReconcileReport> {
        let domains = self
            .hyp
            .list()
            .await
            .map_err(|source| Error::HypervisorHost {
                action: "list domains",
                source,
            })?;
        let rows = self
            .store
            .instances_on_host(self.host_id)
            .await
            .map_err(Error::Store)?;
        let row_ids: HashSet<_> = rows.iter().map(|row| row.uuid).collect();
        let domain_ids: HashSet<_> = domains.iter().map(|domain| domain.uuid).collect();
        Ok(ReconcileReport {
            domains_without_rows: domains
                .into_iter()
                .filter(|domain| !row_ids.contains(&domain.uuid))
                .collect(),
            rows_without_domains: rows
                .into_iter()
                .filter(|row| !domain_ids.contains(&row.uuid))
                .collect(),
        })
    }
}
