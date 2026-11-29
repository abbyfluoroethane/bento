use std::fmt::Write as _;
use std::net::IpAddr;

/// The guest path of the DAMON_RECLAIM unit (SPEC 5.2).
pub const DAMON_UNIT_PATH: &str = "/etc/systemd/system/bento-damon-reclaim.service";

/// Turns on DAMON_RECLAIM at every boot (SPEC 5.2, 5.3): it reclaims cold
/// page cache so free page reporting can return it to the host. Module
/// parameters reset on boot and `runcmd` runs once per instance-id, hence a
/// unit. Hand-applied instances carry the same bytes; edit the file, never
/// a copy.
pub const DAMON_UNIT: &str = include_str!("../guest/bento-damon-reclaim.service");

/// The data for one NoCloud seed (SPEC 5.2, 6.2).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Seed {
    /// Becomes the NoCloud instance-id. Use the instance UUID.
    pub instance_id: String,
    /// The instance name (SPEC 5.2: host name = instance name).
    pub hostname: String,
    /// The one user account to create.
    pub user_name: String,
    /// The public keys of the owner, one per entry.
    pub authorized_keys: Vec<String>,
    /// The interface MAC address Bento assigned.
    pub mac: String,
    /// The static instance address with prefix length, for example
    /// `10.20.3.5/24`.
    pub address_cidr: String,
    /// The gateway address.
    pub gateway: String,
    /// The DNS server address.
    pub dns: String,
}

/// The three NoCloud files rendered from one [`Seed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedFiles {
    pub meta_data: String,
    pub user_data: String,
    pub network_config: String,
}

/// A [`Seed`] field that cannot be rendered safely.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SeedError {
    #[error("{0} is empty")]
    Empty(&'static str),
    #[error("{0} contains a control character")]
    ControlCharacter(&'static str),
    #[error("{0} contains whitespace")]
    Whitespace(&'static str),
    #[error("no authorized keys; the instance would be unreachable")]
    NoKeys,
    #[error("invalid MAC address {value:?}: {reason}")]
    Mac { value: String, reason: &'static str },
    #[error("invalid address {value:?} (want address/prefix): {reason}")]
    Address { value: String, reason: &'static str },
    #[error("invalid gateway {value:?}: {reason}")]
    Gateway { value: String, reason: &'static str },
    #[error("invalid DNS server {value:?}: {reason}")]
    Dns { value: String, reason: &'static str },
}

impl Seed {
    /// Checks every field. Rendering validates first, so a malformed seed
    /// cannot reach an ISO.
    pub fn validate(&self) -> Result<(), SeedError> {
        self.canonical_mac().map(drop)
    }

    /// Validates, returning the MAC in canonical form.
    fn canonical_mac(&self) -> Result<String, SeedError> {
        for (field, value) in [
            ("instance id", &self.instance_id),
            ("hostname", &self.hostname),
            ("user name", &self.user_name),
        ] {
            if value.is_empty() {
                return Err(SeedError::Empty(field));
            }
            single_line(field, value)?;
        }
        for (field, value) in [("hostname", &self.hostname), ("user name", &self.user_name)] {
            if value.contains([' ', '\t']) {
                return Err(SeedError::Whitespace(field));
            }
        }
        if self.authorized_keys.is_empty() {
            return Err(SeedError::NoKeys);
        }
        for key in &self.authorized_keys {
            if key.trim().is_empty() {
                return Err(SeedError::Empty("authorized key"));
            }
            single_line("authorized key", key)?;
        }

        let mac = parse_mac(&self.mac).map_err(|reason| SeedError::Mac {
            value: self.mac.clone(),
            reason,
        })?;
        parse_prefix(&self.address_cidr).map_err(|reason| SeedError::Address {
            value: self.address_cidr.clone(),
            reason,
        })?;
        parse_addr(&self.gateway).map_err(|reason| SeedError::Gateway {
            value: self.gateway.clone(),
            reason,
        })?;
        parse_addr(&self.dns).map_err(|reason| SeedError::Dns {
            value: self.dns.clone(),
            reason,
        })?;
        Ok(mac)
    }

    /// Renders `meta-data`, `user-data` and `network-config` (SPEC 5.2).
    pub fn render(&self) -> Result<SeedFiles, SeedError> {
        let mac = self.canonical_mac()?;
        Ok(SeedFiles {
            meta_data: self.meta_data(),
            user_data: self.user_data(),
            network_config: self.network_config(&mac),
        })
    }

    fn meta_data(&self) -> String {
        format!(
            "instance-id: {}\nlocal-hostname: {}\n",
            quote(&self.instance_id),
            quote(&self.hostname)
        )
    }

    /// Host name, one sudo user with the owner's keys, qemu-guest-agent,
    /// and the DAMON_RECLAIM unit. Network settings go in `network-config`.
    fn user_data(&self) -> String {
        let mut out = String::from("#cloud-config\n");
        writeln!(out, "hostname: {}", quote(&self.hostname)).unwrap();
        out.push_str("users:\n");
        writeln!(out, "  - name: {}", quote(&self.user_name)).unwrap();
        out.push_str("    shell: /bin/bash\n");
        out.push_str("    lock_passwd: true\n");
        out.push_str("    sudo: \"ALL=(ALL) NOPASSWD:ALL\"\n");
        out.push_str("    ssh_authorized_keys:\n");
        for key in &self.authorized_keys {
            writeln!(out, "      - {}", quote(key.trim())).unwrap();
        }
        out.push_str("package_update: true\n");
        out.push_str("packages:\n");
        out.push_str("  - qemu-guest-agent\n");
        out.push_str("write_files:\n");
        write_file(&mut out, DAMON_UNIT_PATH, "0644", DAMON_UNIT);
        out.push_str("runcmd:\n");
        out.push_str("  - [systemctl, enable, --now, qemu-guest-agent]\n");
        // write_files runs after systemd loaded its units, so reload
        // before the enable (SPEC 5.2).
        out.push_str("  - [systemctl, daemon-reload]\n");
        out.push_str("  - [systemctl, enable, --now, bento-damon-reclaim.service]\n");
        out
    }

    /// Netplan v2: the assigned static address, gateway and DNS, matched by
    /// MAC so the guest interface name does not matter (SPEC 5.2, 6.2).
    fn network_config(&self, mac: &str) -> String {
        let mut out = String::from("version: 2\n");
        out.push_str("ethernets:\n");
        out.push_str("  primary:\n");
        out.push_str("    match:\n");
        writeln!(out, "      macaddress: {}", quote(mac)).unwrap();
        out.push_str("    addresses:\n");
        writeln!(out, "      - {}", quote(&self.address_cidr)).unwrap();
        out.push_str("    routes:\n");
        out.push_str("      - to: \"0.0.0.0/0\"\n");
        writeln!(out, "        via: {}", quote(&self.gateway)).unwrap();
        out.push_str("    nameservers:\n");
        out.push_str("      addresses:\n");
        writeln!(out, "        - {}", quote(&self.dns)).unwrap();
        out
    }
}

/// One root-owned `write_files` entry. A literal block keeps quotes, `$`,
/// backslashes and `#` verbatim, and clip chomping keeps one final newline.
fn write_file(rendered: &mut String, path: &str, permissions: &str, content: &str) {
    writeln!(rendered, "  - path: {}", quote(path)).unwrap();
    rendered.push_str("    owner: \"root:root\"\n");
    writeln!(rendered, "    permissions: {}", quote(permissions)).unwrap();
    rendered.push_str("    content: |\n");
    for line in content.lines() {
        if line.is_empty() {
            rendered.push('\n');
        } else {
            writeln!(rendered, "      {line}").unwrap();
        }
    }
}

fn single_line(field: &'static str, value: &str) -> Result<(), SeedError> {
    if value.chars().any(|c| c < ' ' || c == '\u{7f}') {
        return Err(SeedError::ControlCharacter(field));
    }
    Ok(())
}

/// A double-quoted YAML scalar. Validation rejected control characters, so
/// escaping backslash and quote is enough.
fn quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for character in value.chars() {
        match character {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

fn parse_prefix(value: &str) -> Result<(), &'static str> {
    let (address, bits) = value.rsplit_once('/').ok_or("missing prefix length")?;
    let address: IpAddr = address.parse().map_err(|_| "invalid IP address")?;
    if bits.is_empty()
        || (bits.len() > 1 && !matches!(bits.as_bytes()[0], b'1'..=b'9'))
        || !bits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("invalid prefix length");
    }
    let bits: u16 = bits.parse().map_err(|_| "invalid prefix length")?;
    let max_bits = if address.is_ipv4() { 32 } else { 128 };
    if bits > max_bits {
        return Err("prefix length out of range");
    }
    Ok(())
}

fn parse_addr(value: &str) -> Result<(), &'static str> {
    if value.parse::<IpAddr>().is_ok() {
        return Ok(());
    }
    let (address, zone) = value.split_once('%').ok_or("invalid IP address")?;
    if zone.is_empty() || address.parse::<std::net::Ipv6Addr>().is_err() {
        return Err("invalid IP address");
    }
    Ok(())
}

/// Accepts the IEEE 802 and InfiniBand forms and returns the lower-case,
/// colon-separated form.
fn parse_mac(value: &str) -> Result<String, &'static str> {
    let bytes = if value.as_bytes().get(4) == Some(&b'.') {
        let groups: Vec<_> = value.split('.').collect();
        if !matches!(groups.len(), 3 | 4 | 10) || groups.iter().any(|group| group.len() != 4) {
            return Err("invalid format");
        }
        let joined = groups.concat();
        parse_hex_pairs(&joined)?
    } else if matches!(value.as_bytes().get(2), Some(b':' | b'-')) {
        let separator = char::from(value.as_bytes()[2]);
        let groups: Vec<_> = value.split(separator).collect();
        if !matches!(groups.len(), 6 | 8 | 20) || groups.iter().any(|group| group.len() != 2) {
            return Err("invalid format");
        }
        let joined = groups.concat();
        parse_hex_pairs(&joined)?
    } else {
        if !matches!(value.len(), 12 | 16 | 40) {
            return Err("invalid format");
        }
        parse_hex_pairs(value)?
    };

    Ok(bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":"))
}

fn parse_hex_pairs(value: &str) -> Result<Vec<u8>, &'static str> {
    let (pairs, remainder) = value.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return Err("invalid length");
    }
    pairs
        .iter()
        .map(|pair| {
            let pair = std::str::from_utf8(pair).map_err(|_| "invalid hexadecimal digit")?;
            u8::from_str_radix(pair, 16).map_err(|_| "invalid hexadecimal digit")
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn test_seed() -> Seed {
        Seed {
            instance_id: "6f1d2c3a-9b8e-4f5a-a1b2-c3d4e5f60789".to_string(),
            hostname: "web-1".to_string(),
            user_name: "alice".to_string(),
            authorized_keys: vec![
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIB6C5rzYtZQoYXsQ2N4YFJmXW4L0Yw1v9uW3o2n8m4Qq alice@laptop".to_string(),
                "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABgQCk7example alice@desktop".to_string(),
            ],
            mac: "52:54:00:aa:bb:cc".to_string(),
            address_cidr: "10.20.3.5/24".to_string(),
            gateway: "10.20.3.1".to_string(),
            dns: "10.20.3.1".to_string(),
        }
    }

    fn golden(name: &str) -> String {
        std::fs::read_to_string(format!("{}/testdata/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    #[test]
    fn rendered_files_match_golden() {
        let files = test_seed().render().unwrap();
        assert_eq!(files.meta_data, golden("meta-data.golden"));
        assert_eq!(files.user_data, golden("user-data.golden"));
        assert_eq!(files.network_config, golden("network-config.golden"));
    }

    #[test]
    fn user_data_starts_with_cloud_config_header() {
        let rendered = test_seed().render().unwrap().user_data;
        assert!(rendered.starts_with("#cloud-config\n"));
    }

    /// Reads back the `content: |` block after the entry for `path` the
    /// way a YAML literal block parser does: strip the six-space indent,
    /// keep empty lines, stop at the first less-indented line.
    fn literal_content(rendered: &str, path: &str) -> String {
        let mut lines = rendered.lines();
        let entry = format!("  - path: {}", quote(path));
        lines
            .by_ref()
            .find(|line| *line == entry)
            .expect("no entry");
        lines
            .by_ref()
            .find(|line| *line == "    content: |")
            .expect("no content block");
        let mut content = String::new();
        for line in lines {
            if line.is_empty() {
                content.push('\n');
            } else if let Some(text) = line.strip_prefix("      ") {
                content.push_str(text);
                content.push('\n');
            } else {
                break;
            }
        }
        while content.ends_with("\n\n") {
            content.pop();
        }
        content
    }

    /// SHA-256 of the unit on the hand-applied instance (SPEC 5.2).
    const DAMON_UNIT_SHA256: &str =
        "99ea853d56c94aad71ef3ee9aabd7f502d1e99a871491fda188467901e5f9c0a";

    #[test]
    fn user_data_installs_damon_reclaim() {
        let rendered = test_seed().render().unwrap().user_data;
        let header = format!(
            "  - path: \"{DAMON_UNIT_PATH}\"\n    owner: \"root:root\"\n    permissions: \"0644\"\n    content: |\n"
        );
        assert!(rendered.contains(&header), "{rendered}");
        assert_eq!(literal_content(&rendered, DAMON_UNIT_PATH), DAMON_UNIT);
        let runcmd = rendered.split_once("runcmd:\n").unwrap().1;
        assert_eq!(
            runcmd,
            "  - [systemctl, enable, --now, qemu-guest-agent]\n  - [systemctl, daemon-reload]\n  - [systemctl, enable, --now, bento-damon-reclaim.service]\n"
        );
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn damon_unit_matches_hand_applied_instance() {
        assert_eq!(sha256_hex(DAMON_UNIT.as_bytes()), DAMON_UNIT_SHA256);
        // A literal block cannot carry these without change.
        assert!(DAMON_UNIT.ends_with('\n') && !DAMON_UNIT.ends_with("\n\n"));
        assert!(!DAMON_UNIT.contains('\t') && !DAMON_UNIT.contains('\r'));
        assert!(DAMON_UNIT.lines().all(|line| line == line.trim_end()));
        assert!(
            DAMON_UNIT
                .contains("ConditionPathExists=/sys/module/damon_reclaim/parameters/enabled\n")
        );
    }

    #[test]
    fn damon_unit_writes_parameters_before_enabled() {
        // DAMON_RECLAIM reads its parameters when it turns on, so a
        // parameter written after `enabled` waits for `commit_inputs`.
        let enabled = DAMON_UNIT.find("echo Y > enabled").unwrap();
        for write in [
            "echo 300000000 > min_age",
            "echo Y > skip_anon",
            "echo 1000 > wmarks_high",
            "echo 999 > wmarks_mid",
            "echo 0 > wmarks_low",
        ] {
            assert!(DAMON_UNIT.find(write).unwrap() < enabled, "{write}");
        }
    }

    #[test]
    fn validate_names_the_bad_field() {
        type Mutate = fn(&mut Seed);
        let cases: &[(&str, Mutate, SeedError)] = &[
            (
                "empty instance id",
                |s| s.instance_id.clear(),
                SeedError::Empty("instance id"),
            ),
            (
                "empty hostname",
                |s| s.hostname.clear(),
                SeedError::Empty("hostname"),
            ),
            (
                "hostname with space",
                |s| s.hostname = "web 1".into(),
                SeedError::Whitespace("hostname"),
            ),
            (
                "hostname with newline",
                |s| s.hostname = "web\n1".into(),
                SeedError::ControlCharacter("hostname"),
            ),
            (
                "empty user",
                |s| s.user_name.clear(),
                SeedError::Empty("user name"),
            ),
            (
                "user with space",
                |s| s.user_name = "a b".into(),
                SeedError::Whitespace("user name"),
            ),
            ("no keys", |s| s.authorized_keys.clear(), SeedError::NoKeys),
            (
                "blank key",
                |s| s.authorized_keys = vec!["  ".into()],
                SeedError::Empty("authorized key"),
            ),
            (
                "key with newline injection",
                |s| s.authorized_keys = vec!["ssh-ed25519 AAAA x\nusers:".into()],
                SeedError::ControlCharacter("authorized key"),
            ),
        ];
        for (name, mutate, expected) in cases {
            let mut seed = test_seed();
            mutate(&mut seed);
            assert_eq!(seed.validate().expect_err(name), *expected, "{name}");
        }
    }

    #[test]
    fn validate_rejects_bad_network_values() {
        type Mutate = fn(&mut Seed);
        let cases: &[(&str, Mutate)] = &[
            ("mac", |s| s.mac = "not-a-mac".into()),
            ("address", |s| s.address_cidr = "10.20.3.5".into()),
            ("gateway", |s| s.gateway = "10.20.3.999".into()),
            ("dns", |s| s.dns.clear()),
        ];
        for (name, mutate) in cases {
            let mut seed = test_seed();
            mutate(&mut seed);
            let error = seed.validate().expect_err(name);
            let matched = matches!(
                (*name, &error),
                ("mac", SeedError::Mac { .. })
                    | ("address", SeedError::Address { .. })
                    | ("gateway", SeedError::Gateway { .. })
                    | ("dns", SeedError::Dns { .. })
            );
            assert!(matched, "{name}: {error:?}");
        }
        test_seed().validate().unwrap();
    }

    #[test]
    fn quote_escapes() {
        for (input, expected) in [
            ("plain", r#""plain""#),
            (r#"has "quotes""#, r#""has \"quotes\"""#),
            (r#"back\slash"#, r#""back\\slash""#),
        ] {
            assert_eq!(quote(input), expected, "quote({input:?})");
        }
    }
}
