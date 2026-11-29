use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::PathBuf;

use async_trait::async_trait;

use crate::apply::run_program;
use crate::slot::{MAX_SLOT_BITS, MIN_SLOT_BITS};
use crate::{Error, Ipv4Prefix, Result, check_interface_name};

/// One route to a guest subprefix owned by another machine
/// (MULTI-NODE 8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Route {
    pub destination: Ipv4Prefix,
    pub next_hop: Ipv4Addr,
}

/// A per-bridge sysctl that Bento turns on (MULTI-NODE 8.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterfaceFlag {
    Forwarding,
    ProxyArp,
}

impl InterfaceFlag {
    fn sysctl_key(self) -> &'static str {
        match self {
            Self::Forwarding => "forwarding",
            Self::ProxyArp => "proxy_arp",
        }
    }
}

/// Routes for remotely owned guest subprefixes, and the bridge flags needed
/// to reach them (MULTI-NODE 8.2, 8.3).
#[async_trait]
pub trait RouteApplier: Send + Sync {
    /// Every guest-subprefix route currently installed.
    async fn installed(&self) -> Result<Vec<Route>>;
    async fn add(&self, route: &Route) -> Result<()>;
    async fn remove(&self, route: &Route) -> Result<()>;
    /// Turns a per-interface sysctl on. Rejects interface names that are
    /// not a safe sysctl path component.
    async fn enable_interface_flag(&self, interface: &str, flag: InterfaceFlag) -> Result<()>;
}

/// Applies guest routes with the `ip` command (MULTI-NODE 8.2).
#[derive(Debug, Clone)]
pub struct IpRouteApplier {
    pub program: PathBuf,
    /// The whole private range. [`RouteApplier::installed`] reports only
    /// routes inside it, so [`converge`] never deletes a static route the
    /// operator installed for something else (MULTI-NODE 8.2).
    pub private_range: Ipv4Prefix,
}

impl IpRouteApplier {
    pub fn new(private_range: Ipv4Prefix) -> Self {
        Self {
            program: "ip".into(),
            private_range,
        }
    }
}

#[async_trait]
impl RouteApplier for IpRouteApplier {
    async fn installed(&self) -> Result<Vec<Route>> {
        let output = run_program(&self.program, &["-4", "route", "show"], None).await?;
        Ok(parse_routes(
            &String::from_utf8_lossy(&output),
            self.private_range,
        ))
    }

    async fn add(&self, route: &Route) -> Result<()> {
        let (destination, next_hop) = (route.destination.to_string(), route.next_hop.to_string());
        let args = ["route", "replace", &destination, "via", &next_hop];
        run_program(&self.program, &args, None).await?;
        Ok(())
    }

    async fn remove(&self, route: &Route) -> Result<()> {
        let (destination, next_hop) = (route.destination.to_string(), route.next_hop.to_string());
        let args = ["route", "del", &destination, "via", &next_hop];
        run_program(&self.program, &args, None).await?;
        Ok(())
    }

    async fn enable_interface_flag(&self, interface: &str, flag: InterfaceFlag) -> Result<()> {
        // The name becomes part of a sysctl key (MULTI-NODE 8.3).
        check_interface_name(interface)?;
        let assignment = format!("net.ipv4.conf.{interface}.{}=1", flag.sysctl_key());
        run_program("sysctl".as_ref(), &["-w", &assignment], None).await?;
        Ok(())
    }
}

/// Reads `ip -4 route show` and keeps Bento's guest routes: a runner-slot
/// prefix inside `private_range` with a next hop. That excludes the default
/// route, connected routes, and the operator's own (MULTI-NODE 8.2).
fn parse_routes(text: &str, private_range: Ipv4Prefix) -> Vec<Route> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let destination: Ipv4Prefix = fields.next()?.parse().ok()?;
            if !is_slot_prefix(destination) || !private_range.contains(destination.addr) {
                return None;
            }
            let fields: Vec<_> = fields.collect();
            let via = fields.iter().position(|field| *field == "via")?;
            Some(Route {
                destination,
                next_hop: fields.get(via + 1)?.parse().ok()?,
            })
        })
        .collect()
}

fn is_slot_prefix(prefix: Ipv4Prefix) -> bool {
    (MIN_SLOT_BITS..=MAX_SLOT_BITS).contains(&prefix.bits)
}

/// The changes made by [`converge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Converged {
    pub added: Vec<Route>,
    pub removed: Vec<Route>,
    pub unchanged: usize,
}

/// Brings the installed guest routes to exactly `desired` (MULTI-NODE 8.2).
pub async fn converge<A: RouteApplier + ?Sized>(
    applier: &A,
    desired: &[Route],
) -> Result<Converged> {
    if let Some(route) = desired.iter().find(|r| !is_slot_prefix(r.destination)) {
        return Err(Error::NotSlotPrefix(route.destination));
    }
    let installed = applier.installed().await?;
    let wanted: HashSet<Route> = desired.iter().copied().collect();
    let present: HashSet<Route> = installed.iter().copied().collect();
    let mut converged = Converged {
        added: Vec::new(),
        removed: Vec::new(),
        unchanged: 0,
    };

    for route in unique(&installed).filter(|route| !wanted.contains(route)) {
        applier.remove(&route).await?;
        converged.removed.push(route);
    }
    for route in unique(desired) {
        if present.contains(&route) {
            converged.unchanged += 1;
        } else {
            applier.add(&route).await?;
            converged.added.push(route);
        }
    }
    Ok(converged)
}

/// The routes in first-seen order, without repeats.
fn unique(routes: &[Route]) -> impl Iterator<Item = Route> {
    let mut seen = HashSet::new();
    routes
        .iter()
        .copied()
        .filter(move |route| seen.insert(*route))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct FakeRouteApplier {
        installed: Mutex<Vec<Route>>,
        added: Mutex<Vec<Route>>,
        removed: Mutex<Vec<Route>>,
    }

    #[async_trait]
    impl RouteApplier for FakeRouteApplier {
        async fn installed(&self) -> Result<Vec<Route>> {
            Ok(self.installed.lock().unwrap().clone())
        }

        async fn add(&self, route: &Route) -> Result<()> {
            self.added.lock().unwrap().push(*route);
            self.installed.lock().unwrap().push(*route);
            Ok(())
        }

        async fn remove(&self, route: &Route) -> Result<()> {
            self.removed.lock().unwrap().push(*route);
            self.installed.lock().unwrap().retain(|item| item != route);
            Ok(())
        }

        async fn enable_interface_flag(&self, _: &str, _: InterfaceFlag) -> Result<()> {
            Ok(())
        }
    }

    fn route(destination: &str, next_hop: &str) -> Route {
        Route {
            destination: destination.parse().unwrap(),
            next_hop: next_hop.parse().unwrap(),
        }
    }

    fn with_installed(routes: Vec<Route>) -> FakeRouteApplier {
        FakeRouteApplier {
            installed: Mutex::new(routes),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn converge_installs_every_desired_route() {
        let fake = FakeRouteApplier::default();
        let desired = [
            route("10.100.0.128/25", "10.0.0.97"),
            route("10.100.1.128/25", "10.0.0.98"),
        ];
        let result = converge(&fake, &desired).await.unwrap();
        assert_eq!(result.added, desired);
        assert!(result.removed.is_empty());
        assert_eq!(*fake.installed.lock().unwrap(), desired);
    }

    #[tokio::test]
    async fn converge_is_idempotent() {
        let fake = FakeRouteApplier::default();
        let desired = [route("10.100.0.128/25", "10.0.0.97")];
        converge(&fake, &desired).await.unwrap();
        fake.added.lock().unwrap().clear();

        let result = converge(&fake, &desired).await.unwrap();
        assert!(result.added.is_empty() && result.removed.is_empty());
        assert_eq!(result.unchanged, 1);
        assert!(fake.added.lock().unwrap().is_empty());
        assert!(fake.removed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn converge_removes_a_stale_route() {
        let stale = route("10.100.0.128/25", "10.0.0.97");
        let fake = with_installed(vec![stale]);
        let result = converge(&fake, &[]).await.unwrap();
        assert_eq!(result.removed, [stale]);
        assert!(fake.installed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn converge_replaces_a_changed_next_hop() {
        let old = route("10.100.0.128/25", "10.0.0.97");
        let new = route("10.100.0.128/25", "10.0.0.98");
        let fake = with_installed(vec![old]);
        let result = converge(&fake, &[new]).await.unwrap();
        assert_eq!((result.added, result.removed), (vec![new], vec![old]));
        assert_eq!(*fake.installed.lock().unwrap(), [new]);
    }

    #[tokio::test]
    async fn converge_refuses_a_destination_that_is_not_a_slot_prefix() {
        let fake = FakeRouteApplier::default();
        let result = converge(&fake, &[route("10.100.0.0/16", "10.0.0.97")]).await;
        assert!(matches!(result, Err(Error::NotSlotPrefix(_))));
        assert!(fake.added.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn interface_flag_rejects_unsafe_interface_names() {
        let applier = IpRouteApplier::new("10.100.0.0/16".parse().unwrap());
        for interface in ["bridge;reboot", "bridge name", "bridge/name", ""] {
            let result = applier
                .enable_interface_flag(interface, InterfaceFlag::ProxyArp)
                .await;
            assert!(
                matches!(result, Err(Error::InterfaceName(_))),
                "{interface:?}"
            );
        }
    }

    #[test]
    fn parses_guest_routes_only() {
        // From a real machine, plus two guest routes.
        let text = "\
default via 10.0.0.1 dev end0 proto dhcp src 10.0.0.188 metric 100
10.0.0.0/24 dev end0 proto kernel scope link src 10.0.0.188 metric 100
192.168.122.0/24 dev virbr0 proto kernel scope link src 192.168.122.1 linkdown
10.100.0.0/24 dev bento0 proto kernel scope link src 10.100.0.1
10.100.0.128/25 via 10.0.0.97 dev end0
10.100.1.192/26 via 10.0.0.98 dev end0 proto static
";
        assert_eq!(
            parse_routes(text, "10.100.0.0/16".parse().unwrap()),
            [
                route("10.100.0.128/25", "10.0.0.97"),
                route("10.100.1.192/26", "10.0.0.98"),
            ]
        );
    }

    #[test]
    fn a_route_outside_the_private_range_is_not_ours_to_manage() {
        // converge deletes installed routes it did not plan, so one the
        // operator added must never be reported as installed.
        let text = "\
192.168.5.0/24 via 10.0.0.1 dev end0 proto static
172.16.9.0/25 via 10.0.0.5 dev end0
10.100.0.128/25 via 10.0.0.97 dev end0
";
        assert_eq!(
            parse_routes(text, "10.100.0.0/16".parse().unwrap()),
            [route("10.100.0.128/25", "10.0.0.97")]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ip_route_applier_replaces_with_the_next_hop() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let ok = directory.path().join("ip-ok");
        std::fs::write(&ok, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\n").unwrap();
        std::fs::set_permissions(&ok, std::fs::Permissions::from_mode(0o755)).unwrap();
        let applier = IpRouteApplier {
            program: ok.clone(),
            private_range: "10.100.0.0/16".parse().unwrap(),
        };

        applier
            .add(&route("10.100.0.128/25", "10.0.0.97"))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(format!("{}.args", ok.display())).unwrap(),
            "route\nreplace\n10.100.0.128/25\nvia\n10.0.0.97\n"
        );
    }
}
