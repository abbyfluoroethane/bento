use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The KVM module parameters that say whether nested virtualization is on
/// (SPEC 6.6), Intel first.
pub const NESTED_PATHS: [&str; 2] = [
    "/sys/module/kvm_intel/parameters/nested",
    "/sys/module/kvm_amd/parameters/nested",
];

/// What the first existing KVM nested parameter says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestedState {
    /// The parameter at this path is on.
    On(PathBuf),
    /// The parameter at this path is off.
    Off(PathBuf),
    /// No KVM nested parameter exists.
    Missing,
}

impl NestedState {
    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::On(_))
    }

    /// The parameter path, when one exists.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::On(path) | Self::Off(path) => Some(path),
            Self::Missing => None,
        }
    }
}

/// Reads the first existing KVM nested parameter through `read_file`. The
/// lifecycle layer rejects `nested=true` when the host cannot provide it
/// (SPEC 6.6); the host preflight reports the same state (SPEC 4.2).
pub fn nested_state(read_file: impl Fn(&Path) -> io::Result<Vec<u8>>) -> NestedState {
    for path in NESTED_PATHS.map(PathBuf::from) {
        if let Ok(raw) = read_file(&path) {
            let value = String::from_utf8_lossy(&raw);
            let value = value.trim();
            return if value == "1" || value.eq_ignore_ascii_case("Y") {
                NestedState::On(path)
            } else {
                NestedState::Off(path)
            };
        }
    }
    NestedState::Missing
}

/// [`nested_state`] on this host.
pub fn host_nested_state() -> NestedState {
    nested_state(|path| fs::read(path))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn the_first_existing_parameter_decides() {
        let cases = [
            (HashMap::from([(NESTED_PATHS[0], "Y\n")]), Some((true, 0))),
            (HashMap::from([(NESTED_PATHS[1], "1")]), Some((true, 1))),
            (HashMap::from([(NESTED_PATHS[0], "0\n")]), Some((false, 0))),
            (HashMap::from([(NESTED_PATHS[1], "N")]), Some((false, 1))),
            (
                HashMap::from([(NESTED_PATHS[0], "N"), (NESTED_PATHS[1], "Y")]),
                Some((false, 0)),
            ),
            (HashMap::new(), None),
        ];
        for (files, expected) in cases {
            let state = nested_state(|path| {
                files
                    .get(path.to_str().unwrap())
                    .map(|value| value.as_bytes().to_vec())
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
            });
            match expected {
                Some((enabled, index)) => {
                    assert_eq!(state.is_enabled(), enabled);
                    assert_eq!(state.path(), Some(Path::new(NESTED_PATHS[index])));
                }
                None => assert_eq!(state, NestedState::Missing),
            }
        }
    }
}
