//! The libvirt definition of a VM.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::types::{Arch, Vm, VmId};

/// What a machine needs to define a VM. It knows its own paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Domain {
    pub id: VmId,
    /// The VM's name. libvirt shows it as the title, because the name can
    /// change and a domain's name cannot while it runs.
    pub title: String,
    pub arch: Arch,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub nested: bool,
    pub ksm: bool,
    pub network: String,
    pub mac: String,
}

impl Domain {
    pub fn of(vm: &Vm, network: String) -> Self {
        Self {
            id: vm.uuid,
            title: vm.name.clone(),
            arch: vm.arch,
            vcpu: vm.vcpu,
            memory_mib: vm.memory_mib,
            nested: vm.nested,
            ksm: vm.ksm,
            network,
            mac: vm.mac.clone(),
        }
    }

    /// `name` is libvirt's own name for the domain. `seed` is the cloud-init
    /// CD, for a VM that has one.
    pub fn xml(&self, name: &str, disk: &Path, seed: Option<&Path>) -> String {
        let arm = self.arch == Arch::Aarch64;
        // The aarch64 machine has no SATA controller.
        let (machine, interrupts, cd_bus, cd_controller) = if arm {
            ("virt", "<gic version='3'/>", "scsi", "<controller type='scsi' model='virtio-scsi'/>")
        } else {
            ("q35", "<apic/>", "sata", "")
        };
        let cpu = if self.nested || arm { "host-passthrough" } else { "host-model" };
        let memory = if self.ksm { "" } else { "<memoryBacking><nosharepages/></memoryBacking>" };
        let cd = seed.map_or(String::new(), |seed| {
            format!(
                "<disk type='file' device='cdrom'><driver name='qemu' type='raw'/><source file='{}'/>\
                 <target dev='sda' bus='{cd_bus}'/><readonly/></disk>{cd_controller}",
                escape(&seed.to_string_lossy())
            )
        });
        format!(
            "<domain type='kvm'>
  <name>{name}</name>
  <uuid>{id}</uuid>
  <title>{title}</title>
  <memory unit='MiB'>{memory_mib}</memory>
  <vcpu placement='static'>{vcpu}</vcpu>
  <os firmware='efi'><type arch='{arch}' machine='{machine}'>hvm</type></os>
  {memory}
  <cpu mode='{cpu}'/>
  <features><acpi/>{interrupts}</features>
  <on_poweroff>destroy</on_poweroff>
  <on_reboot>restart</on_reboot>
  <on_crash>destroy</on_crash>
  <devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2' discard='unmap'/>
      <source file='{disk}'/>
      <target dev='vda' bus='virtio'/>
    </disk>
    {cd}
    <interface type='network'>
      <mac address='{mac}'/>
      <source network='{network}'/>
      <model type='virtio'/>
    </interface>
    <console type='pty'><target type='virtio' port='0'/></console>
    <channel type='unix'>
      <source mode='bind'/>
      <target type='virtio' name='org.qemu.guest_agent.0'/>
    </channel>
    <rng model='virtio'><backend model='random'>/dev/urandom</backend></rng>
    <memballoon model='virtio' freePageReporting='on'/>
  </devices>
</domain>",
            name = escape(name),
            id = self.id,
            title = escape(&self.title),
            memory_mib = self.memory_mib,
            vcpu = self.vcpu,
            arch = self.arch,
            disk = escape(&disk.to_string_lossy()),
            mac = escape(&self.mac),
            network = escape(&self.network),
        )
    }
}

/// Escapes text for HTML and for XML, in content and in quoted attributes.
pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn domain(arch: Arch) -> Domain {
        Domain {
            id: VmId::random(),
            title: "a<b".into(),
            arch,
            vcpu: 2,
            memory_mib: 2048,
            nested: false,
            ksm: false,
            network: "bento-user-0".into(),
            mac: "02:00:00:00:00:01".into(),
        }
    }

    #[test]
    fn each_architecture_gets_its_machine() {
        let seed = Some(Path::new("/s.iso"));
        let x86 = domain(Arch::X86_64).xml("n", Path::new("/d.qcow2"), seed);
        assert!(
            x86.contains("machine='q35'") && x86.contains("<apic/>") && x86.contains("bus='sata'")
        );
        assert!(
            x86.contains("host-model")
                && x86.contains("<nosharepages/>")
                && x86.contains("discard='unmap'")
        );
        let arm = domain(Arch::Aarch64).xml("n", Path::new("/d.qcow2"), seed);
        assert!(
            arm.contains("machine='virt'") && arm.contains("gic") && arm.contains("virtio-scsi")
        );
        assert!(arm.contains("host-passthrough"));
    }

    #[test]
    fn text_is_escaped_and_the_cd_is_optional() {
        let xml = domain(Arch::X86_64).xml("n", Path::new("/a&b"), None);
        assert!(xml.contains("a&lt;b") && xml.contains("/a&amp;b") && !xml.contains("cdrom"));
    }
}
