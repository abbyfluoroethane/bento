//! `/etc/bento/bento.toml`. `bento.example.toml` documents every key.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};

use crate::error::{Context, Result, bail};
use crate::types::{Arch, Checksum, ImageSource, Prefix};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub base_domain: String,
    /// Empty in the file means `base_domain`; [`Config::load`] fills it in.
    pub instance_domain: String,
    pub reserved_names: Vec<String>,
    pub libvirt_uri: String,
    pub image_dir: PathBuf,
    pub storage_dir: PathBuf,
    pub db_path: PathBuf,
    pub key_dir: PathBuf,
    pub overcommit_ratio: f64,
    pub max_vcpu: u32,
    #[serde(with = "humantime_serde")]
    pub name_cooldown: Duration,
    pub restore_batch_size: usize,
    pub private_range: Prefix,
    pub dns: Vec<IpAddr>,
    /// Private networks that VMs may reach. Without it they reach only the
    /// internet, their owner's VMs, and the resolvers in `dns`.
    pub vm_private_access: Vec<Prefix>,
    pub operators: Vec<String>,
    pub listen: Listen,
    pub defaults: Defaults,
    pub oidc: Oidc,
    pub mcp: Mcp,
    pub runner: Runner,
    pub runners: Vec<RunnerEntry>,
    pub images: Vec<ImageEntry>,
    /// Tables of versions that terminated TLS and built bootc images.
    #[serde(skip_serializing)]
    acme: Option<toml::Value>,
    #[serde(skip_serializing)]
    bootc: Option<toml::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Listen {
    #[serde(deserialize_with = "listen_address")]
    pub http: SocketAddr,
    #[serde(deserialize_with = "listen_address")]
    pub https: SocketAddr,
    #[serde(deserialize_with = "listen_address")]
    pub ssh: SocketAddr,
    pub proxy_port_min: u16,
    pub proxy_port_max: u16,
    #[serde(skip_serializing)]
    tls: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Defaults {
    /// `None` in the file means the first `[[images]]` entry.
    pub image: Option<String>,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Oidc {
    pub issuer: Option<String>,
    pub client_id: String,
    pub client_secret: String,
    pub allow_signup: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Mcp {
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Runner {
    pub listen: SocketAddr,
    /// The runner keeps the highest controller epoch beside this path.
    pub fence_db: PathBuf,
    /// Accepted for older files. Nothing compares clocks any more.
    #[serde(skip_serializing)]
    max_clock_skew: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerEntry {
    pub name: String,
    pub endpoint: String,
    underlay: Option<Ipv4Addr>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageEntry {
    pub name: String,
    #[serde(default)]
    pub sources: Vec<SourceEntry>,
    /// The older form: one source, for this machine's architecture.
    #[serde(skip_serializing)]
    url: Option<String>,
    #[serde(skip_serializing)]
    pinned_checksum: Option<Checksum>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceEntry {
    pub arch: Arch,
    pub url: String,
    pub checksum: Option<Checksum>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_domain: String::new(),
            instance_domain: String::new(),
            reserved_names: vec!["www".into(), "bento".into()],
            libvirt_uri: "qemu:///system".into(),
            image_dir: "/var/lib/bento/images".into(),
            storage_dir: "/var/lib/bento/storage".into(),
            db_path: "/var/lib/bento/bento.db".into(),
            key_dir: "/var/lib/bento/keys".into(),
            overcommit_ratio: 1.0,
            max_vcpu: 8,
            name_cooldown: Duration::from_secs(24 * 3600),
            restore_batch_size: 4,
            private_range: Prefix::new(Ipv4Addr::new(10, 100, 0, 0), 16),
            dns: vec![Ipv4Addr::new(1, 1, 1, 1).into(), Ipv4Addr::new(9, 9, 9, 9).into()],
            vm_private_access: Vec::new(),
            operators: Vec::new(),
            listen: Listen::default(),
            defaults: Defaults::default(),
            oidc: Oidc::default(),
            mcp: Mcp::default(),
            runner: Runner::default(),
            runners: Vec::new(),
            images: Vec::new(),
            acme: None,
            bootc: None,
        }
    }
}

impl Default for Listen {
    fn default() -> Self {
        Self {
            http: ([127, 0, 0, 1], 10080).into(),
            https: ([127, 0, 0, 1], 10443).into(),
            ssh: ([0, 0, 0, 0], 22).into(),
            proxy_port_min: 3000,
            proxy_port_max: 9999,
            tls: None,
        }
    }
}

impl Default for Defaults {
    fn default() -> Self {
        Self { image: None, vcpu: 2, memory_mib: 2048, disk_gib: 20 }
    }
}

impl Default for Oidc {
    fn default() -> Self {
        Self {
            issuer: None,
            client_id: String::new(),
            client_secret: String::new(),
            allow_signup: true,
        }
    }
}

impl Default for Runner {
    fn default() -> Self {
        Self {
            listen: ([127, 0, 0, 1], 10443).into(),
            fence_db: "/var/lib/bento/runner.db".into(),
            max_clock_skew: None,
        }
    }
}

/// `:22` means port 22 on every address.
fn listen_address<'de, D: Deserializer<'de>>(deserializer: D) -> Result<SocketAddr, D::Error> {
    let text = String::deserialize(deserializer)?;
    let full = if text.starts_with(':') { format!("0.0.0.0{text}") } else { text.clone() };
    full.parse().map_err(|_| serde::de::Error::custom(format!("{text:?} is not a listen address")))
}

impl RunnerEntry {
    /// `host:port` of the endpoint.
    pub fn authority(&self) -> &str {
        let rest = self.endpoint.split_once("://").map_or(&*self.endpoint, |(_, rest)| rest);
        rest.split('/').next().unwrap_or(rest)
    }

    /// The host of the endpoint, without the port.
    pub fn host(&self) -> &str {
        self.authority().rsplit_once(':').map_or(self.authority(), |(host, _)| host)
    }

    /// Where other machines send packets for this machine's VMs.
    pub fn underlay(&self) -> Result<Ipv4Addr> {
        let parse = || {
            let (host, name) = (self.host(), &self.name);
            host.parse().with_context(|| {
                format!("runner {name:?}: {host:?} is not an IPv4 address; set `underlay`")
            })
        };
        self.underlay.map_or_else(parse, Ok)
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Self::parse(&text).with_context(|| path.display().to_string())
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut config: Self = toml::from_str(text)?;
        if config.instance_domain.is_empty() {
            config.instance_domain.clone_from(&config.base_domain);
        }
        for image in &mut config.images {
            if let Some(url) = image.url.take() {
                let checksum = image.pinned_checksum.take();
                image.sources.push(SourceEntry { arch: Arch::host()?, url, checksum });
            }
        }
        if config.defaults.image.is_none() {
            config.defaults.image = config.images.first().map(|image| image.name.clone());
        }
        // The first label of the control plane's own domain is never free.
        let own = config.base_domain.strip_suffix(&format!(".{}", config.instance_domain));
        if let Some(label) = own.filter(|label| !label.contains('.')) {
            config.reserved_names.push(label.to_owned());
        }
        config.reserved_names.sort();
        config.reserved_names.dedup();
        config.check()?;
        Ok(config)
    }

    fn check(&self) -> Result<()> {
        let mut must = Vec::new();
        let mut require = |ok: bool, problem: &str| {
            if !ok {
                must.push(problem.to_owned());
            }
        };
        let domain = |text: &str| !text.is_empty() && !text.contains(['*', '/', ' ']);
        require(domain(&self.base_domain), "base_domain must be a domain");
        require(domain(&self.instance_domain), "instance_domain must be a domain");
        require(!self.dns.is_empty(), "dns must list a resolver");
        require(self.overcommit_ratio >= 1.0, "overcommit_ratio must be at least 1.0");
        require(self.restore_batch_size > 0, "restore_batch_size must be at least 1");
        require(self.private_range.bits <= 24, "private_range must be /24 or wider");
        for open in &self.vm_private_access {
            // It would open the VMs of other people.
            require(
                !open.contains(self.private_range.addr) && !self.private_range.contains(open.addr),
                &format!("vm_private_access: {open} overlaps private_range"),
            );
        }
        let defaults = &self.defaults;
        let vcpus = 1..=self.max_vcpu;
        require(vcpus.contains(&defaults.vcpu), "defaults.vcpu must be from 1 to max_vcpu");
        require(
            defaults.memory_mib > 0 && defaults.disk_gib > 0,
            "defaults.memory_mib and defaults.disk_gib must be positive",
        );
        require(
            !self.runner.listen.ip().is_unspecified(),
            "runner.listen must be one address, not a wildcard: a wildcard opens the management port to VMs",
        );
        // Older versions terminated TLS. A file that still expects it must
        // not silently get plain HTTP.
        let tls_off = self.listen.tls.as_deref().is_none_or(|tls| tls == "off");
        require(
            tls_off && (self.acme.is_none() || self.listen.tls.is_some()),
            "Bento does not terminate TLS: put a TLS proxy in front, then remove listen.tls and [acme]",
        );

        let listen = &self.listen;
        let high = listen.proxy_port_min..=listen.proxy_port_max;
        require(
            listen.proxy_port_min > 0 && !high.is_empty(),
            "listen.proxy_port_min to proxy_port_max must be a range of ports",
        );
        for (name, port) in [("http", listen.http.port()), ("https", listen.https.port())] {
            require(
                !high.contains(&port),
                &format!("listen.{name} is inside the proxy port range, which the proxy binds"),
            );
        }
        let names: Vec<&String> = self.images.iter().map(|image| &image.name).collect();
        for image in &self.images {
            let arches: Vec<Arch> = image.sources.iter().map(|source| source.arch).collect();
            require(
                names.iter().filter(|name| **name == &image.name).count() == 1
                    && !arches.is_empty()
                    && arches.iter().all(|arch| arches.iter().filter(|a| *a == arch).count() == 1),
                &format!("images: {:?} needs one entry, with one source for each arch", image.name),
            );
        }
        let known = defaults.image.as_ref().is_none_or(|image| names.contains(&image));
        require(known, "defaults.image is not the name of an [[images]] entry");
        for runner in &self.runners {
            require(
                !self.private_range.contains(runner.underlay()?),
                &format!("runner {:?}: its address is inside private_range", runner.name),
            );
        }
        if !must.is_empty() {
            bail!("{}", must.join("; "));
        }
        Ok(())
    }

    /// Keys that still load but do nothing.
    pub fn retired(&self) -> Vec<&'static str> {
        [
            (self.listen.tls.is_some(), "listen.tls"),
            (self.acme.is_some(), "[acme]"),
            (self.bootc.is_some(), "[bootc]"),
            (self.runner.max_clock_skew.is_some(), "runner.max_clock_skew"),
        ]
        .into_iter()
        .filter_map(|(set, key)| set.then_some(key))
        .collect()
    }

    pub fn image_sources(&self) -> impl Iterator<Item = (&str, Vec<ImageSource>)> {
        self.images.iter().map(|image| {
            let source = |source: &SourceEntry| ImageSource {
                arch: source.arch,
                url: source.url.clone(),
                pinned: source.checksum.clone(),
            };
            (&*image.name, image.sources.iter().map(source).collect())
        })
    }

    /// Where the other processes of this machine reach `serve`.
    pub fn control_address(&self) -> SocketAddr {
        let mut address = self.listen.http;
        if address.ip().is_unspecified() {
            address.set_ip(Ipv4Addr::LOCALHOST.into());
        }
        address
    }

    /// The name in `<name>.<instance_domain>`, for a host with or without a
    /// port. It is in lower case.
    pub fn vm_label(&self, host: &str) -> Option<String> {
        let host = host.split_once(':').map_or(host, |(host, _)| host);
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let domain = self.instance_domain.to_ascii_lowercase();
        let label = host.strip_suffix(&domain)?.strip_suffix('.')?;
        (!label.is_empty() && !label.contains('.')).then(|| label.to_owned())
    }

    /// The libvirt socket. `libvirt_uri` may name one; otherwise the first of
    /// the monolithic and modular daemons' sockets that exists.
    pub fn libvirt_socket(&self) -> PathBuf {
        if let Some((_, socket)) = self.libvirt_uri.split_once("socket=") {
            return socket.split('&').next().unwrap_or(socket).into();
        }
        let known = ["/run/libvirt/virtqemud-sock", "/run/libvirt/libvirt-sock"].map(PathBuf::from);
        known.iter().find(|path| path.exists()).unwrap_or(&known[1]).clone()
    }

    /// Every key as `(section, key, value)` text, for the operator's
    /// configuration page. The one secret is hidden.
    pub fn settings(&self) -> Vec<Setting> {
        let mut shown = self.clone();
        if !shown.oidc.client_secret.is_empty() {
            shown.oidc.client_secret = "(set, hidden)".into();
        }
        let mut settings = Vec::new();
        if let Ok(toml::Value::Table(table)) = toml::Value::try_from(&shown) {
            flatten("", &table, &mut settings);
        }
        settings
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Setting {
    pub section: String,
    pub key: String,
    pub value: String,
}

fn flatten(section: &str, table: &toml::Table, out: &mut Vec<Setting>) {
    let inside = |key: &str| {
        if section.is_empty() { key.to_owned() } else { format!("{section}.{key}") }
    };
    let plain =
        |value: &toml::Value| value.as_str().map_or_else(|| value.to_string(), str::to_owned);
    let mut nested = Vec::new();
    for (key, value) in table {
        match value {
            toml::Value::Table(inner) => nested.push((inside(key), inner)),
            toml::Value::Array(items) if items.iter().any(toml::Value::is_table) => {
                for item in items.iter().filter_map(toml::Value::as_table) {
                    let label =
                        item.get("name").or(item.get("arch")).map(plain).unwrap_or_default();
                    nested.push((format!("{}.{label}", inside(key)), item));
                }
            }
            _ => out.push(Setting {
                section: section.to_owned(),
                key: key.clone(),
                value: match value.as_array() {
                    Some(items) => items.iter().map(plain).collect::<Vec<_>>().join(", "),
                    None => plain(value),
                },
            }),
        }
    }
    for (section, table) in nested {
        flatten(&section, table, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_file_is_valid() {
        let config = Config::parse(include_str!("../bento.example.toml")).unwrap();
        assert_eq!(config.defaults.image.as_deref(), Some("debian-13"));
        assert_eq!(config.listen.ssh.to_string(), "0.0.0.0:22");
        assert_eq!(config.instance_domain, "bento.example.org");
    }

    #[test]
    fn the_control_planes_own_label_is_reserved() {
        let config =
            Config::parse("base_domain = 'panel.example.org'\ninstance_domain = 'example.org'")
                .unwrap();
        assert_eq!(config.reserved_names, ["bento", "panel", "www"]);
    }

    #[test]
    fn files_from_version_0_9_still_load() {
        let config = Config::parse(
            "base_domain = 'b.example'\n[listen]\ntls = 'off'\nssh = ':2222'\n[acme]\nemail = 'x'\n\
             [runner]\nlisten = '192.168.1.2:10443'\nmax_clock_skew = '60s'\n\
             [[runners]]\nname = 'a'\nendpoint = 'http://192.168.1.3:10443/'\n\
             [[images]]\nname = 'old'\nurl = 'https://example.org/i.qcow2'",
        )
        .unwrap();
        assert_eq!(config.retired(), ["listen.tls", "[acme]", "runner.max_clock_skew"]);
        assert_eq!(config.runners[0].underlay().unwrap().to_string(), "192.168.1.3");
        assert_eq!(config.runners[0].authority(), "192.168.1.3:10443");
        assert_eq!(config.images[0].sources.len(), 1);
    }

    #[test]
    fn mistakes_are_refused() {
        for (text, problem) in [
            ("", "base_domain"),
            ("base_domain = 'b.example'\ntypo = 1", "typo"),
            ("base_domain = 'b.example'\n[listen]\ntls = 'acme'", "TLS"),
            ("base_domain = 'b.example'\n[listen]\nhttps = '127.0.0.1:4000'", "listen.https"),
            ("base_domain = 'b.example'\n[runner]\nlisten = '0.0.0.0:10443'", "wildcard"),
            (
                "base_domain = 'b.example'\n[[runners]]\nname = 'a'\nendpoint = 'http://10.100.0.9:1'",
                "private_range",
            ),
            ("base_domain = 'b.example'\n[defaults]\nimage = 'nope'", "defaults.image"),
            ("base_domain = 'b.example'\nvm_private_access = ['10.0.0.0/8']", "private_range"),
            ("base_domain = 'b.example'\nvm_private_access = ['10.100.7.0/24']", "private_range"),
        ] {
            let error = format!("{:#}", Config::parse(text).unwrap_err());
            assert!(error.contains(problem), "{error}");
        }
    }

    #[test]
    fn local_processes_reach_a_wildcard_listener_on_loopback() {
        for (http, want) in [(":80", "127.0.0.1:80"), ("192.168.1.2:80", "192.168.1.2:80")] {
            let text = format!("base_domain = 'b.example'\n[listen]\nhttp = '{http}'");
            assert_eq!(Config::parse(&text).unwrap().control_address().to_string(), want);
        }
    }

    #[test]
    fn a_vm_label_is_one_label_before_the_instance_domain() {
        let config =
            Config::parse("base_domain = 'b.example'\ninstance_domain = 'vm.example'").unwrap();
        for host in ["web.vm.example", "Web.VM.Example.", "web.vm.example:8443"] {
            assert_eq!(config.vm_label(host).as_deref(), Some("web"), "{host}");
        }
        for host in ["vm.example", ".vm.example", "a.web.vm.example", "webvm.example", "b.example"]
        {
            assert_eq!(config.vm_label(host), None, "{host}");
        }
    }

    #[test]
    fn the_configuration_page_hides_the_secret() {
        let config = Config::parse(
            "base_domain = 'b.example'\n[oidc]\nclient_secret = 'hunter2'\n[[images]]\nname = 'd'\n\
             [[images.sources]]\narch = 'x86_64'\nurl = 'https://example.org/i'",
        )
        .unwrap();
        let settings = config.settings();
        assert!(settings.iter().all(|s| !s.value.contains("hunter2")));
        assert!(settings.iter().any(|s| s.section == "images.d.sources.x86_64" && s.key == "url"));
        assert!(settings.iter().any(|s| s.section.is_empty() && s.key == "name_cooldown"));
    }
}
