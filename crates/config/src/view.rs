//! The configuration as a flat list of keys and values, for the operator's
//! configuration page. A secret never leaves this module: its
//! value is replaced before the list is built.

use crate::Config;

/// The text shown in place of a secret that is set.
pub const REDACTED: &str = "(set, hidden)";

/// One key and its value as text. `section` is the TOML table, such as
/// `oidc` or `images.debian-13`, or empty for a top-level key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub section: String,
    pub key: String,
    pub value: String,
}

fn list<T: ToString>(items: &[T]) -> String {
    items
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

impl Config {
    /// Every key this file can hold, in file order, with the value in
    /// effect. A default shows as the value it resolves to. The OIDC client
    /// secret is redacted.
    pub fn entries(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        let mut put = |section: &str, key: &str, value: String| {
            out.push(Entry {
                section: section.to_owned(),
                key: key.to_owned(),
                value,
            });
        };
        put("", "base_domain", self.base_domain.clone());
        put("", "instance_domain", self.instance_domain.clone());
        put("", "reserved_names", list(&self.reserved_names));
        put("", "libvirt_uri", self.libvirt_uri.clone());
        put("", "image_dir", self.image_dir.clone());
        put("", "storage_dir", self.storage_dir.clone());
        put("", "db_path", self.db_path.clone());
        put("", "overcommit_ratio", self.overcommit_ratio.to_string());
        put("", "max_vcpu", self.max_vcpu.to_string());
        put("", "name_cooldown", self.name_cooldown.to_string());
        put(
            "",
            "restore_batch_size",
            self.restore_batch_size.to_string(),
        );
        put("", "private_range", self.private_range.to_string());
        put("", "key_dir", self.key_dir.clone());
        put("", "dns", list(&self.dns));
        put("", "operators", list(&self.operators));

        put("listen", "http", self.listen.http.clone());
        put("listen", "https", self.listen.https.clone());
        put("listen", "ssh", self.listen.ssh.clone());
        put(
            "listen",
            "proxy_port_min",
            self.listen.proxy_port_min.to_string(),
        );
        put(
            "listen",
            "proxy_port_max",
            self.listen.proxy_port_max.to_string(),
        );

        put(
            "defaults",
            "image",
            self.defaults.image.clone().unwrap_or_default(),
        );
        put("defaults", "vcpu", self.defaults.vcpu.to_string());
        put(
            "defaults",
            "memory_mib",
            self.defaults.memory_mib.to_string(),
        );
        put("defaults", "disk_gib", self.defaults.disk_gib.to_string());

        put(
            "oidc",
            "issuer",
            self.oidc.issuer.clone().unwrap_or_default(),
        );
        put("oidc", "client_id", self.oidc.client_id.clone());
        put(
            "oidc",
            "client_secret",
            if self.oidc.client_secret.is_empty() {
                String::new()
            } else {
                REDACTED.to_owned()
            },
        );
        put("oidc", "allow_signup", self.oidc.allow_signup.to_string());

        put("mcp", "enabled", self.mcp.enabled.to_string());

        put("runner", "listen", self.runner.listen.clone());
        put("runner", "fence_db", self.runner.fence_db.clone());
        put(
            "runner",
            "max_clock_skew",
            self.runner.max_clock_skew.to_string(),
        );

        for runner in &self.runners {
            let section = format!("runners.{}", runner.name);
            put(&section, "endpoint", runner.endpoint.clone());
            put(
                &section,
                "underlay",
                runner.underlay.map(|a| a.to_string()).unwrap_or_default(),
            );
        }
        for image in &self.images {
            for source in &image.sources {
                let section = format!("images.{}.{}", image.name, source.arch);
                put(&section, "url", source.url.clone());
                put(
                    &section,
                    "pinned",
                    source
                        .pinned
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                );
            }
        }
        for key in &self.retired_keys {
            put("retired", key, "still loads; remove it".to_owned());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value<'a>(entries: &'a [Entry], section: &str, key: &str) -> &'a str {
        &entries
            .iter()
            .find(|e| e.section == section && e.key == key)
            .unwrap_or_else(|| panic!("no {section}.{key}"))
            .value
    }

    #[test]
    fn a_set_client_secret_never_appears() {
        let cfg = Config::parse(
            r#"
base_domain = "bento.example.org"
operators = ["abby", "zack"]
[oidc]
issuer = "https://id.example.org"
client_id = "bento"
client_secret = "hunter2"
"#,
        )
        .unwrap();
        let entries = cfg.entries();
        assert!(entries.iter().all(|e| !e.value.contains("hunter2")));
        assert_eq!(value(&entries, "oidc", "client_secret"), REDACTED);
        assert_eq!(value(&entries, "oidc", "client_id"), "bento");
        assert_eq!(value(&entries, "", "operators"), "abby, zack");
    }

    #[test]
    fn defaults_show_the_value_in_effect() {
        let cfg = Config::parse(r#"base_domain = "bento.example.org""#).unwrap();
        let entries = cfg.entries();
        assert_eq!(value(&entries, "", "instance_domain"), "bento.example.org");
        assert_eq!(value(&entries, "", "db_path"), "/var/lib/bento/bento.db");
        assert_eq!(value(&entries, "", "name_cooldown"), "24h");
        assert_eq!(value(&entries, "listen", "ssh"), ":22");
        assert_eq!(value(&entries, "oidc", "client_secret"), "");
        assert_eq!(value(&entries, "", "dns"), "1.1.1.1, 9.9.9.9");
    }
}
