//! The cloud-init seed: an ISO image labelled `cidata` that configures a VM
//! on its first boot (the NoCloud data source).

use std::net::{IpAddr, Ipv4Addr};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::types::VmId;

/// The account every VM has. The frontend logs in as this user.
pub const GUEST_USER: &str = "bento";

/// Gives the guest's cold page cache back to the host.
const RECLAIM_UNIT: &str = include_str!("bento-damon-reclaim.service");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seed {
    /// cloud-init runs again when this changes, so a copy gets its own keys.
    pub instance_id: VmId,
    pub hostname: String,
    pub authorized_keys: Vec<String>,
    pub mac: String,
    pub address: Ipv4Addr,
    pub gateway: Ipv4Addr,
    pub dns: Vec<IpAddr>,
}

impl Seed {
    pub fn iso(&self) -> Vec<u8> {
        // cloud-init reads YAML, and JSON is YAML that needs no quoting rules.
        let meta = json!({ "instance-id": self.instance_id, "local-hostname": self.hostname });
        let user = json!({
            "hostname": self.hostname,
            "users": [{
                "name": GUEST_USER,
                "shell": "/bin/bash",
                "lock_passwd": true,
                "sudo": "ALL=(ALL) NOPASSWD:ALL",
                "ssh_authorized_keys": self.authorized_keys,
            }],
            "package_update": true,
            "packages": ["qemu-guest-agent"],
            "write_files": [{
                "path": "/etc/systemd/system/bento-damon-reclaim.service",
                "owner": "root:root",
                "permissions": "0644",
                "content": RECLAIM_UNIT,
            }],
            "runcmd": [
                ["systemctl", "enable", "--now", "qemu-guest-agent"],
                ["systemctl", "daemon-reload"],
                ["systemctl", "enable", "--now", "bento-damon-reclaim.service"],
            ],
        });
        let network = json!({
            "version": 2,
            "ethernets": { "primary": {
                "match": { "macaddress": self.mac },
                "addresses": [format!("{}/24", self.address)],
                "routes": [{ "to": "0.0.0.0/0", "via": self.gateway }],
                "nameservers": { "addresses": self.dns },
            }},
        });
        iso9660(
            "cidata",
            // The standard wants a directory sorted by name.
            &[
                ("META-DATA", meta.to_string()),
                ("NETWORK-CONFIG", network.to_string()),
                ("USER-DATA", format!("#cloud-config\n{user}\n")),
            ],
        )
    }
}

/// Writes an ISO 9660 image with files in its root directory. Linux shows the
/// names in lower case and without the version.
fn iso9660(label: &str, files: &[(&str, String)]) -> Vec<u8> {
    const SECTOR: usize = 2048;
    const ROOT: u32 = 20;
    // Numbers are stored in both byte orders.
    let both32 = |n: u32| [n.to_le_bytes(), n.to_be_bytes()].concat();
    let both16 = |n: u16| [n.to_le_bytes(), n.to_be_bytes()].concat();
    let padded = |text: &str, length: usize| format!("{text:<length$}").into_bytes();
    let entry = |name: &[u8], sector: u32, size: usize, directory: bool| {
        let length = (33 + name.len()).next_multiple_of(2);
        let mut entry = vec![length as u8, 0];
        entry.extend(both32(sector));
        entry.extend(both32(size as u32));
        entry.extend([125, 1, 1, 0, 0, 0, 0]); // 2025-01-01, UTC
        entry.extend([if directory { 2 } else { 0 }, 0, 0]);
        entry.extend(both16(1));
        entry.push(name.len() as u8);
        entry.extend(name);
        entry.resize(length, 0);
        entry
    };

    let mut root = [entry(&[0], ROOT, SECTOR, true), entry(&[1], ROOT, SECTOR, true)].concat();
    let mut contents = Vec::new();
    for (name, text) in files {
        let sector = ROOT + 1 + (contents.len() / SECTOR) as u32;
        root.extend(entry(format!("{name};1").as_bytes(), sector, text.len(), false));
        contents.extend(text.as_bytes());
        contents.resize(contents.len().next_multiple_of(SECTOR), 0);
    }
    let sectors = ROOT + 1 + (contents.len() / SECTOR) as u32;

    let mut volume = b"\x01CD001\x01\x00".to_vec();
    volume.extend(padded("", 32));
    volume.extend(padded(label, 32));
    volume.extend([0; 8]);
    volume.extend(both32(sectors));
    volume.extend([0; 32]);
    volume.extend([both16(1), both16(1), both16(SECTOR as u16)].concat());
    volume.extend(both32(10)); // The path table: one root entry of ten bytes.
    volume.extend([18_u32.to_le_bytes(), [0; 4], 19_u32.to_be_bytes(), [0; 4]].concat());
    volume.extend(entry(&[0], ROOT, SECTOR, true));
    volume.extend(padded("", 623));
    for _ in 0..4 {
        volume.extend(b"0000000000000000\0");
    }
    volume.push(1);

    let mut image = vec![0; 16 * SECTOR];
    for part in [
        volume,
        b"\xffCD001\x01".to_vec(),
        [&[1, 0][..], &ROOT.to_le_bytes(), &1_u16.to_le_bytes(), &[0, 0]].concat(),
        [&[1, 0][..], &ROOT.to_be_bytes(), &1_u16.to_be_bytes(), &[0, 0]].concat(),
        root,
        contents,
    ] {
        image.extend(part);
        image.resize(image.len().next_multiple_of(SECTOR), 0);
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_image_holds_the_files_where_its_directory_says() {
        let seed = Seed {
            instance_id: VmId::random(),
            hostname: "web".into(),
            authorized_keys: vec!["ssh-ed25519 AAAA \"quoted\" key".into()],
            mac: "02:00:00:00:00:01".into(),
            address: "10.100.0.2".parse().unwrap(),
            gateway: "10.100.0.1".parse().unwrap(),
            dns: vec!["1.1.1.1".parse().unwrap()],
        };
        let image = seed.iso();
        assert_eq!(image.len() % 2048, 0);
        assert_eq!(&image[0x8001..0x8006], b"CD001");
        assert_eq!(&image[0x8028..0x802e], b"cidata");

        let root = &image[20 * 2048..21 * 2048];
        let name = b"USER-DATA;1";
        let at = root.windows(name.len()).position(|bytes| bytes == name).unwrap() - 33;
        let word = |at: usize| u32::from_le_bytes(root[at..at + 4].try_into().unwrap()) as usize;
        let (start, size) = (word(at + 2) * 2048, word(at + 10));
        let text = std::str::from_utf8(&image[start..start + size]).unwrap();
        let body = text.strip_prefix("#cloud-config\n").unwrap();
        let user: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(user["users"][0]["ssh_authorized_keys"][0], seed.authorized_keys[0]);
        assert!(String::from_utf8_lossy(&image).contains("10.100.0.2/24"));
    }
}
