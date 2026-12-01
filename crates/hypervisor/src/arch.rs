use bento_types::Arch;

/// Why libvirt's capabilities do not give a supported architecture.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("libvirt reports the host architecture {reported:?}, which Bento does not support")]
pub struct UnsupportedHostArch {
    pub reported: String,
}

/// The architecture in `<capabilities><host><cpu><arch>`. `Ok(None)` when
/// the document has no such element, so the caller can fall back to the
/// binary's own architecture (SPEC 6.2).
pub fn host_arch(capabilities: &str) -> Result<Option<Arch>, UnsupportedHostArch> {
    // Guest sections spell `<arch name='...'>`, so the bare tag is the host's.
    let Some(host) = capabilities.find("<host>") else {
        return Ok(None);
    };
    let section = &capabilities[host..];
    let section = &section[..section.find("</host>").unwrap_or(section.len())];
    let Some(cpu) = section.find("<cpu>") else {
        return Ok(None);
    };
    let cpu = &section[cpu..];
    let Some(open) = cpu.find("<arch>") else {
        return Ok(None);
    };
    let text = &cpu[open + "<arch>".len()..];
    let Some(close) = text.find("</arch>") else {
        return Ok(None);
    };
    let reported = text[..close].trim();
    reported.parse().map(Some).map_err(|_| UnsupportedHostArch {
        reported: reported.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(arch: &str) -> String {
        format!(
            "<capabilities><host><uuid>u</uuid><cpu><arch>{arch}</arch><model>m</model></cpu></host>\
             <guest><os_type>hvm</os_type><arch name='x86_64'><wordsize>64</wordsize></arch></guest></capabilities>"
        )
    }

    #[test]
    fn reads_the_host_cpu_arch() {
        assert_eq!(host_arch(&caps("aarch64")), Ok(Some(Arch::Aarch64)));
        assert_eq!(host_arch(&caps("x86_64")), Ok(Some(Arch::X86_64)));
    }

    #[test]
    fn missing_arch_is_none() {
        for xml in [
            "<capabilities/>",
            "<capabilities><host><cpu></cpu></host></capabilities>",
            "<capabilities><host/><guest><arch>x86_64</arch></guest></capabilities>",
        ] {
            assert_eq!(host_arch(xml), Ok(None), "{xml}");
        }
    }

    #[test]
    fn unsupported_arch_is_refused() {
        assert_eq!(
            host_arch(&caps("riscv64")),
            Err(UnsupportedHostArch {
                reported: "riscv64".into()
            })
        );
    }
}
