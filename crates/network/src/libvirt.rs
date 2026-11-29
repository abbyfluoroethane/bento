use crate::subnet::{gateway, require_slash_24};
use crate::{Error, Ipv4Prefix, Plan, Result, check_interface_name};

/// One per-user libvirt network (SPEC 6.2). Every instance of the user
/// attaches to its bridge.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UserNetwork {
    /// The libvirt network name, e.g. `bento-user-3`.
    pub name: String,
    /// The bridge device, e.g. `bento3`.
    pub bridge: String,
    pub subnet: Ipv4Prefix,
}

impl UserNetwork {
    /// Both names derive from the subnet index, so neither carries
    /// user-controlled text.
    pub fn new(plan: Plan, index: u32) -> Result<Self> {
        Ok(Self::at(index, plan.subnet(index)?))
    }

    pub(crate) fn at(index: u32, subnet: Ipv4Prefix) -> Self {
        Self {
            name: format!("bento-user-{index}"),
            bridge: format!("bento{index}"),
            subnet,
        }
    }

    /// Renders the libvirt network definition. `forward mode="open"` makes
    /// libvirt create the bridge and install no firewall rules, so Bento
    /// owns the policy; there is no `dhcp` element (SPEC 6.2). The `ip`
    /// element puts the `.1` gateway on the host side of the bridge.
    pub fn xml(&self) -> Result<String> {
        if self.name.is_empty() {
            return Err(Error::EmptyName);
        }
        check_interface_name(&self.bridge)?;
        require_slash_24(self.subnet)?;
        let name = escape_xml(&self.name, false)?;
        let bridge = escape_xml(&self.bridge, true)?;
        let address = gateway(self.subnet);
        Ok(format!(
            "<network>\n  <name>{name}</name>\n  <forward mode=\"open\"></forward>\n  \
             <bridge name=\"{bridge}\" stp=\"off\" delay=\"0\"></bridge>\n  \
             <ip address=\"{address}\" netmask=\"255.255.255.0\"></ip>\n</network>\n"
        ))
    }
}

// Every interpolated string is treated as hostile (SPEC 4.2).
fn escape_xml(value: &str, attribute: bool) -> Result<String> {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' if attribute => escaped.push_str("&quot;"),
            '\'' if attribute => escaped.push_str("&apos;"),
            '\u{9}'
            | '\u{a}'
            | '\u{d}'
            | '\u{20}'..='\u{d7ff}'
            | '\u{e000}'..='\u{fffd}'
            | '\u{10000}'..='\u{10ffff}' => escaped.push(character),
            _ => return Err(Error::XmlCharacter),
        }
    }
    Ok(escaped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix(cidr: &str) -> Ipv4Prefix {
        cidr.parse().unwrap()
    }

    fn network(name: &str, bridge: &str, subnet: &str) -> UserNetwork {
        UserNetwork {
            name: name.to_owned(),
            bridge: bridge.to_owned(),
            subnet: prefix(subnet),
        }
    }

    #[test]
    fn names_derive_from_the_subnet_index() {
        let plan = Plan::new("10.77.0.0/16").unwrap();
        let network = UserNetwork::new(plan, 3).unwrap();
        assert_eq!(network.name, "bento-user-3");
        assert_eq!(network.bridge, "bento3");
        assert_eq!(network.subnet.to_string(), "10.77.3.0/24");
        assert!(UserNetwork::new(plan, 256).is_err());
    }

    #[test]
    fn xml_matches_golden() {
        let network = UserNetwork::new(Plan::new("10.77.0.0/16").unwrap(), 3).unwrap();
        assert_eq!(
            network.xml().unwrap(),
            include_str!("../testdata/user_network.xml")
        );
    }

    #[test]
    fn xml_escapes_a_hostile_name() {
        // SPEC 4.2.
        let got = network(
            r#"evil"/><script>alert(1)</script>"#,
            "bento3",
            "10.77.3.0/24",
        )
        .xml()
        .unwrap();
        assert!(!got.contains("<script>"), "{got}");
        assert!(got.contains("&lt;script&gt;"), "{got}");
    }

    #[test]
    fn xml_rejects_bad_input() {
        let long = "b".repeat(16);
        let cases = [
            network("", "bento3", "10.77.3.0/24"),
            network("bento-user-3", "", "10.77.3.0/24"),
            network("n", &long, "10.77.3.0/24"),
            network("n", "bento3", "10.77.0.0/16"),
        ];
        for network in cases {
            assert!(network.xml().is_err(), "{network:?}");
        }
    }
}
