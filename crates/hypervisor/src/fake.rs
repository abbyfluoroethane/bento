use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use bento_types::{InstanceId, State};

use crate::{DomainInfo, Error, Hypervisor, StopResult, XmlError};

/// One domain held by [`Fake`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeDomain {
    pub name: String,
    pub uuid: InstanceId,
    pub xml: String,
    pub state: State,
    /// Create always clears this flag, so it remains false
    /// unless a test seeds another value.
    pub autostart: bool,
}

type Hook = Arc<dyn Fn(&str, &str) -> Result<(), Error> + Send + Sync>;

#[derive(Default)]
struct Inner {
    domains: HashMap<String, FakeDomain>,
    calls: Vec<String>,
    hook: Option<Hook>,
    force_stop: bool,
}

/// An in-memory hypervisor for tests. Its default value is ready to use.
#[derive(Default)]
pub struct Fake {
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for Fake {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        formatter
            .debug_struct("Fake")
            .field("domains", &inner.domains)
            .field("calls", &inner.calls)
            .field("has_hook", &inner.hook.is_some())
            .field("force_stop", &inner.force_stop)
            .finish()
    }
}

impl Fake {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn begin(inner: &mut Inner, operation: &str, name: &str) -> Result<(), Error> {
        inner.calls.push(format!("{operation} {name}"));
        if let Some(hook) = &inner.hook {
            hook(operation, name)?;
        }
        Ok(())
    }

    /// Returns a snapshot of a stored domain.
    pub fn domain(&self, name: &str) -> Option<FakeDomain> {
        self.lock().domains.get(name).cloned()
    }

    /// Seeds a domain directly for tests that need a preexisting state,
    /// such as host-reboot restoration.
    pub fn set_domain(&self, domain: FakeDomain) {
        self.lock().domains.insert(domain.name.clone(), domain);
    }

    /// Installs a failure-injection hook run before each operation.
    pub fn set_hook<F>(&self, hook: F)
    where
        F: Fn(&str, &str) -> Result<(), Error> + Send + Sync + 'static,
    {
        self.lock().hook = Some(Arc::new(hook));
    }

    /// Removes the current operation hook.
    pub fn clear_hook(&self) {
        self.lock().hook = None;
    }

    /// Makes stops report the forced-destroy path.
    pub fn set_force_stop(&self, force: bool) {
        self.lock().force_stop = force;
    }

    /// The domain with this name, and with this UUID when one is given.
    fn find<'a>(
        inner: &'a mut Inner,
        name: &str,
        uuid: Option<InstanceId>,
    ) -> Result<&'a mut FakeDomain, Error> {
        inner
            .domains
            .get_mut(name)
            .filter(|domain| uuid.is_none_or(|uuid| domain.uuid == uuid))
            .ok_or_else(|| Error::DomainNotFound(name.to_string()))
    }

    fn do_start(&self, name: &str, uuid: Option<InstanceId>) -> Result<(), Error> {
        let mut inner = self.lock();
        Self::begin(&mut inner, "start", name)?;
        Self::find(&mut inner, name, uuid)?.state = State::Running;
        Ok(())
    }

    fn do_stop(&self, name: &str, uuid: Option<InstanceId>) -> Result<StopResult, Error> {
        let mut inner = self.lock();
        Self::begin(&mut inner, "stop", name)?;
        let force_stop = inner.force_stop;
        let domain = Self::find(&mut inner, name, uuid)?;
        if domain.state == State::Stopped {
            return Ok(StopResult::AlreadyStopped);
        }
        domain.state = State::Stopped;
        Ok(if force_stop {
            StopResult::Forced
        } else {
            StopResult::Graceful
        })
    }

    fn do_remove(&self, name: &str, uuid: Option<InstanceId>) -> Result<(), Error> {
        let mut inner = self.lock();
        Self::begin(&mut inner, "remove", name)?;
        Self::find(&mut inner, name, uuid)?;
        inner.domains.remove(name);
        Ok(())
    }

    /// Starts a domain by name alone, as an operator does with `virsh`.
    pub fn virsh_start(&self, name: &str) -> Result<(), Error> {
        self.do_start(name, None)
    }

    /// Stops a domain by name alone, as an operator does with `virsh`.
    pub fn virsh_stop(&self, name: &str) -> Result<StopResult, Error> {
        self.do_stop(name, None)
    }

    /// Removes a domain by name alone, as an operator does with `virsh`.
    pub fn virsh_remove(&self, name: &str) -> Result<(), Error> {
        self.do_remove(name, None)
    }

    /// Returns the recorded `"operation name"` calls.
    pub fn calls(&self) -> Vec<String> {
        self.lock().calls.clone()
    }
}

#[async_trait]
impl Hypervisor for Fake {
    /// Parses name and UUID from the XML, which also proves the document is
    /// well formed.
    async fn create(&self, xml: &str) -> Result<(), Error> {
        let (name, uuid) = crate::xml::domain_identity(xml)?;
        if name.is_empty() {
            return Err(Error::InvalidDomainXml(XmlError::MissingName));
        }

        let mut inner = self.lock();
        Self::begin(&mut inner, "create", &name)?;
        if inner.domains.contains_key(&name) {
            return Err(Error::DomainExists(name));
        }
        inner.domains.insert(
            name.clone(),
            FakeDomain {
                name,
                uuid,
                xml: xml.to_string(),
                state: State::Running,
                autostart: false,
            },
        );
        Ok(())
    }

    async fn start(&self, name: &str, uuid: InstanceId) -> Result<(), Error> {
        self.do_start(name, Some(uuid))
    }

    async fn stop(&self, name: &str, uuid: InstanceId) -> Result<StopResult, Error> {
        self.do_stop(name, Some(uuid))
    }

    async fn reboot(&self, name: &str, uuid: InstanceId) -> Result<(), Error> {
        let mut inner = self.lock();
        Self::begin(&mut inner, "reboot", name)?;
        if Self::find(&mut inner, name, Some(uuid))?.state != State::Running {
            return Err(Error::NotRunning(name.to_string()));
        }
        Ok(())
    }

    async fn remove(&self, name: &str, uuid: InstanceId) -> Result<(), Error> {
        self.do_remove(name, Some(uuid))
    }

    async fn list(&self) -> Result<Vec<DomainInfo>, Error> {
        let mut inner = self.lock();
        Self::begin(&mut inner, "list", "")?;
        let mut domains: Vec<_> = inner
            .domains
            .values()
            .map(|domain| DomainInfo {
                name: domain.name.clone(),
                uuid: domain.uuid,
                state: domain.state,
            })
            .collect();
        domains.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(domains)
    }

    async fn state(&self, name: &str, uuid: InstanceId) -> Result<State, Error> {
        let mut inner = self.lock();
        Self::begin(&mut inner, "state", name)?;
        Self::find(&mut inner, name, Some(uuid)).map(|domain| domain.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bento_types::Arch;

    use crate::{DomainSpec, domain_xml};

    fn base_spec() -> DomainSpec {
        DomainSpec {
            name: "bento-web".to_string(),
            uuid: "6d1e0f1c-9a3b-4f6e-8a2d-3c5b7e9f1a2b".parse().unwrap(),
            vcpu: 2,
            memory_mib: 2048,
            disk_path: "/var/lib/bento/instances/6d1e0f1c.qcow2".to_string(),
            iso_path: None,
            network: "bento-user-1".to_string(),
            mac: "52:54:00:ab:cd:ef".parse().unwrap(),
            nested: false,
            ksm: true,
            arch: Arch::X86_64,
        }
    }

    async fn fake_with_domain() -> Fake {
        let fake = Fake::default();
        fake.create(&domain_xml(&base_spec()).unwrap())
            .await
            .unwrap();
        fake
    }

    #[tokio::test]
    async fn fake_lifecycle() {
        let fake = fake_with_domain().await;
        let domain = fake.domain("bento-web").unwrap();
        assert_eq!(domain.uuid, base_spec().uuid);
        assert!(!domain.autostart);
        assert_eq!(
            fake.state("bento-web", base_spec().uuid).await.unwrap(),
            State::Running
        );

        assert_eq!(
            fake.stop("bento-web", base_spec().uuid).await.unwrap(),
            StopResult::Graceful
        );
        assert_eq!(
            fake.state("bento-web", base_spec().uuid).await.unwrap(),
            State::Stopped
        );
        assert_eq!(
            fake.stop("bento-web", base_spec().uuid).await.unwrap(),
            StopResult::AlreadyStopped
        );
        fake.start("bento-web", base_spec().uuid).await.unwrap();
        fake.reboot("bento-web", base_spec().uuid).await.unwrap();
        fake.remove("bento-web", base_spec().uuid).await.unwrap();
        assert!(matches!(
            fake.state("bento-web", base_spec().uuid).await,
            Err(Error::DomainNotFound(name)) if name == "bento-web"
        ));
    }

    #[tokio::test]
    async fn fake_create_rejects_duplicate_and_bad_xml() {
        let fake = fake_with_domain().await;
        assert!(matches!(
            fake.create(&domain_xml(&base_spec()).unwrap()).await,
            Err(Error::DomainExists(name)) if name == "bento-web"
        ));
        assert!(Fake::default().create("not xml <").await.is_err());
        assert!(
            Fake::default()
                .create("<domain><name>x</name></domain>")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn fake_unknown_domain_errors() {
        let fake = Fake::default();
        assert!(matches!(
            fake.start("ghost", base_spec().uuid).await,
            Err(Error::DomainNotFound(_))
        ));
        assert!(matches!(
            fake.stop("ghost", base_spec().uuid).await,
            Err(Error::DomainNotFound(_))
        ));
        assert!(matches!(
            fake.reboot("ghost", base_spec().uuid).await,
            Err(Error::DomainNotFound(_))
        ));
        assert!(matches!(
            fake.remove("ghost", base_spec().uuid).await,
            Err(Error::DomainNotFound(_))
        ));
    }

    #[tokio::test]
    async fn fake_list_is_sorted_and_can_be_seeded() {
        let fake = Fake::default();
        fake.set_domain(FakeDomain {
            name: "b-vm".to_string(),
            uuid: InstanceId::from_u128(2),
            xml: String::new(),
            state: State::Stopped,
            autostart: false,
        });
        fake.set_domain(FakeDomain {
            name: "a-vm".to_string(),
            uuid: InstanceId::from_u128(1),
            xml: String::new(),
            state: State::Running,
            autostart: false,
        });
        let domains = fake.list().await.unwrap();
        assert_eq!(domains.len(), 2);
        assert_eq!(domains[0].name, "a-vm");
        assert_eq!(domains[1].name, "b-vm");
        assert_eq!(domains[0].state, State::Running);
        assert_eq!(domains[1].state, State::Stopped);
    }

    #[tokio::test]
    async fn fake_hook_and_forced_stop() {
        let fake = fake_with_domain().await;
        fake.set_hook(|operation, name| {
            if operation == "start" && name == "bento-web" {
                Err(Error::Remote("boom".to_string()))
            } else {
                Ok(())
            }
        });
        assert!(fake.start("bento-web", base_spec().uuid).await.is_err());

        fake.clear_hook();
        fake.set_force_stop(true);
        assert_eq!(
            fake.stop("bento-web", base_spec().uuid).await.unwrap(),
            StopResult::Forced
        );
        assert_eq!(
            fake.calls().first().map(String::as_str),
            Some("create bento-web")
        );
    }

    #[tokio::test]
    async fn fake_treats_a_domain_with_another_uuid_as_missing() {
        let fake = fake_with_domain().await;
        assert!(matches!(
            fake.remove("bento-web", InstanceId::from_u128(9)).await,
            Err(Error::DomainNotFound(_))
        ));
        assert!(fake.domain("bento-web").is_some());
    }
}
