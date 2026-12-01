//! What part this machine plays in the deployment (SPEC 3.4).
//!
//! A controller runs four units. A runner machine runs the runner unit
//! alone, so a screen that expected all four everywhere would report a
//! healthy runner as a half-installed controller. The role comes from the
//! configuration and unit files the machine already has; nothing is added
//! to the configuration for it.

use bento_config::Config;
pub use bento_preflight::Role;

use crate::systemd::{RUNNER, SERVE, UNITS, Unit, UnitStatus};

/// What the screens need to know about a role.
pub trait RoleExt {
    /// The units this machine is meant to run, in screen order.
    fn units(self) -> Vec<&'static Unit>;
    fn wants(self, unit: &str) -> bool;
    /// What the screen says when an action names a unit this machine does
    /// not run.
    fn not_here(self, unit: &str) -> String;
}

impl RoleExt for Role {
    fn units(self) -> Vec<&'static Unit> {
        UNITS.iter().filter(|unit| self.wants(unit.name)).collect()
    }

    fn wants(self, unit: &str) -> bool {
        match self {
            Role::Controller => true,
            Role::Runner => unit == RUNNER,
        }
    }

    fn not_here(self, unit: &str) -> String {
        format!(
            "{unit} does not run on a {self} machine. The control plane, the proxy,\n\
             and the SSH frontend run on the controller (SPEC 3.4).",
            self = self.as_str()
        )
    }
}

/// The role from the configuration and the unit files systemd reports.
pub fn detect(config: Option<&Config>, units: &[UnitStatus]) -> Role {
    let serve = units
        .iter()
        .any(|unit| unit.name == SERVE && unit.installed());
    bento_preflight::detect_role(config, serve)
}

/// The role for this reading, and the role to remember for the next.
/// A configuration that does not parse (mid-edit) keeps the last role a
/// loading one decided, so a runner never flips to controller; only a
/// machine that never had one falls back to the unit files.
pub fn next_role(
    remembered: Option<Role>,
    config: Option<&Config>,
    units: &[UnitStatus],
) -> (Role, Option<Role>) {
    match (config, remembered) {
        (Some(_), _) => {
            let role = detect(config, units);
            (role, Some(role))
        }
        (None, Some(role)) => (role, Some(role)),
        (None, None) => (detect(None, units), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::merge_units;
    use crate::install::UNIT_DIR;
    use crate::systemd::PROXY;

    fn installed(name: &str) -> UnitStatus {
        UnitStatus {
            name: name.to_string(),
            load_state: "loaded".to_string(),
            fragment_path: Some(format!("{UNIT_DIR}/{name}")),
            ..Default::default()
        }
    }

    fn config(listen: &str, runners: usize) -> Config {
        let mut config = Config::default();
        listen.clone_into(&mut config.runner.listen);
        config.runners = (0..runners)
            .map(|index| bento_config::RunnerEntry {
                name: format!("runner-{index}"),
                endpoint: format!("http://10.0.0.2{index}:10443"),
                underlay: None,
            })
            .collect();
        config
    }

    #[test]
    fn a_configuration_that_names_runners_belongs_to_the_controller() {
        let config = config("10.0.0.188:10443", 2);
        assert_eq!(detect(Some(&config), &[]), Role::Controller);
        assert_eq!(detect(Some(&config), &[]).units().len(), UNITS.len());
    }

    #[test]
    fn a_runner_listener_on_an_underlay_address_and_nothing_else_is_a_runner() {
        let config = config("10.0.0.97:10443", 0);
        let role = detect(Some(&config), &[]);
        assert_eq!(role, Role::Runner);
        let units = role.units();
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].name, RUNNER);
        assert!(!role.wants(PROXY));
    }

    #[test]
    fn a_serve_unit_file_outranks_the_listener() {
        // A controller pointed at an underlay address still serves.
        let config = config("10.0.0.97:10443", 0);
        let units = merge_units(&[installed(SERVE)], Role::Controller);
        assert_eq!(detect(Some(&config), &units), Role::Controller);
    }

    #[test]
    fn a_fresh_host_with_no_configuration_installs_as_a_controller() {
        assert_eq!(detect(None, &[]), Role::Controller);
        let config = config(bento_config::defaults::RUNNER_LISTEN, 0);
        assert_eq!(detect(Some(&config), &[]), Role::Controller);
    }

    #[test]
    fn a_wildcard_listener_says_nothing_about_the_role() {
        for listen in ["0.0.0.0:10443", "[::]:10443", "10443", ""] {
            let config = config(listen, 0);
            assert_eq!(detect(Some(&config), &[]), Role::Controller, "{listen}");
        }
    }

    #[test]
    fn a_configuration_that_stops_loading_keeps_the_role_it_had() {
        let runner = config("10.0.0.97:10443", 0);
        let (role, remembered) = next_role(None, Some(&runner), &[]);
        assert_eq!(role, Role::Runner);

        // The file does not parse for a moment: still a runner.
        let (role, remembered) = next_role(remembered, None, &[]);
        assert_eq!(role, Role::Runner);
        assert_eq!(remembered, Some(Role::Runner));

        // It parses again and says controller: that wins.
        let controller = config("10.0.0.97:10443", 1);
        let (role, _) = next_role(remembered, Some(&controller), &[]);
        assert_eq!(role, Role::Controller);

        // A machine that never had a loaded file reads its unit files.
        let (role, remembered) = next_role(None, None, &[]);
        assert_eq!((role, remembered), (Role::Controller, None));
    }
}
