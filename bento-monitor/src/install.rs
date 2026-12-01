//! Bringing a host from nothing to running units, in the order of
//! DEPLOYING.md sections 4 and 6. Each step reports whether the host has
//! it and the commands that would do it. The monitor never does the work
//! itself; the operator reads the commands and runs them.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::role::{Role, RoleExt};
use crate::run::Cmd;
use crate::systemd::{self, UnitStatus};

pub const DEFAULT_BINARY: &str = "/usr/local/bin/bentod";
/// The monitor installs itself beside `bentod`, or it would be the one
/// binary the deployment never updates.
pub const DEFAULT_MONITOR: &str = "/usr/local/bin/bento-monitor";
pub const DEFAULT_CONFIG: &str = "/etc/bento/bento.toml";
pub const UNIT_DIR: &str = "/etc/systemd/system";

/// Why the unit and enable steps wait while the configuration exists and
/// does not parse. The role comes from that file (SPEC 3.4), so a runner
/// with a typo would read as a controller and be offered its units.
pub const CONFIG_DOES_NOT_LOAD: &str = "configuration does not load";

/// Every path the monitor installs to or reads from. The state directories
/// come from the configuration when it loads and from the defaults when it
/// does not.
#[derive(Debug, Clone)]
pub struct Paths {
    pub binary: PathBuf,
    /// Where this screen's own binary is installed.
    pub monitor: PathBuf,
    pub config: PathBuf,
    pub unit_dir: PathBuf,
    pub image_dir: PathBuf,
    pub storage_dir: PathBuf,
    pub key_dir: PathBuf,
    /// The Bento source tree, when the monitor runs inside one. Without
    /// it there is nothing to build and no example configuration to copy.
    pub source: Option<PathBuf>,
}

impl Paths {
    /// The `-config` value the unit files carry. A configuration at the
    /// path `bentod` already defaults to needs no flag.
    pub fn config_flag(&self) -> Option<&str> {
        if self.config == Path::new(DEFAULT_CONFIG) {
            None
        } else {
            self.config.to_str()
        }
    }

    pub fn built_binary(&self) -> Option<PathBuf> {
        self.built("bentod")
    }

    pub fn built_monitor(&self) -> Option<PathBuf> {
        self.built("bento-monitor")
    }

    fn built(&self, name: &str) -> Option<PathBuf> {
        self.source
            .as_ref()
            .map(|source| source.join("target/release").join(name))
    }

    /// The two binaries a release build produces, as (built, installed)
    /// pairs. Both are installed by the same step, because a deployment
    /// whose halves came from different commits is one an operator cannot
    /// reason about.
    pub fn binaries(&self) -> Vec<(Option<PathBuf>, &Path)> {
        vec![
            (self.built_binary(), self.binary.as_path()),
            (self.built_monitor(), self.monitor.as_path()),
        ]
    }

    pub fn example_config(&self) -> Option<PathBuf> {
        self.source
            .as_ref()
            .map(|source| source.join("bento.example.toml"))
    }
}

/// Walks up from `start` for the Bento source tree. The example
/// configuration is the marker, because it is the file the configuration
/// step copies and the one a source tree always carries.
pub fn find_source(start: &Path) -> Option<PathBuf> {
    let mut directory = Some(start);
    while let Some(current) = directory {
        if current.join("bento.example.toml").is_file() && current.join("bentod").is_dir() {
            return Some(current.to_path_buf());
        }
        directory = current.parent();
    }
    None
}

/// The install steps, in the order they have to happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Binary,
    Directories,
    Config,
    Units,
    Enable,
}

/// One row of the install screen.
#[derive(Debug, Clone)]
pub struct Step {
    pub kind: StepKind,
    pub title: String,
    pub detail: String,
    pub state: StepState,
}

/// Where a step stands. A done step is never blocked: what blocks a step is
/// what it still needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepState {
    Done,
    Ready,
    /// Why the step cannot run yet.
    Blocked(String),
}

impl StepState {
    fn of(done: bool, blocked: Option<String>) -> Self {
        match (done, blocked) {
            (true, _) => StepState::Done,
            (false, Some(reason)) => StepState::Blocked(reason),
            (false, None) => StepState::Ready,
        }
    }
}

impl Step {
    pub fn done(&self) -> bool {
        self.state == StepState::Done
    }

    pub fn blocked(&self) -> Option<&str> {
        match &self.state {
            StepState::Blocked(reason) => Some(reason),
            _ => None,
        }
    }
}

/// What the host already has. The screen reads the filesystem through
/// this one type, so that the step table can be tested without the host
/// it describes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostFacts {
    /// The binaries of [`Paths::binaries`] that are not installed yet, by
    /// file name.
    pub missing_binaries: Vec<String>,
    /// The installed binaries that are older than the copy in the source
    /// tree's `target/release`. This is the one fact that says a host is
    /// running code the operator has already replaced.
    pub stale_binaries: Vec<String>,
    pub config_installed: bool,
    /// The state directories that do not exist yet, in screen order.
    pub missing_directories: Vec<String>,
}

impl HostFacts {
    pub fn probe(paths: &Paths) -> Self {
        let mut missing = Vec::new();
        let mut stale = Vec::new();
        for (built, installed) in paths.binaries() {
            let name = file_name(installed);
            if !installed.is_file() {
                missing.push(name);
                continue;
            }
            if let Some(built) = built
                && is_newer(&built, installed)
            {
                stale.push(name);
            }
        }
        HostFacts {
            missing_binaries: missing,
            stale_binaries: stale,
            config_installed: paths.config.is_file(),
            missing_directories: directories(paths)
                .into_iter()
                .filter(|dir| !dir.is_dir())
                .map(|dir| dir.display().to_string())
                .collect(),
        }
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Whether `built` is newer than `installed`. Modification time, not the
/// version string: every commit of one release has the same version.
fn is_newer(built: &Path, installed: &Path) -> bool {
    let time = |path: &Path| -> Option<SystemTime> { path.metadata().ok()?.modified().ok() };
    match (time(built), time(installed)) {
        (Some(built), Some(installed)) => built > installed,
        _ => false,
    }
}

/// The state directories in screen order, including the configuration
/// directory, which the example copy needs first.
fn directories(paths: &Paths) -> Vec<PathBuf> {
    let mut list = Vec::new();
    if let Some(parent) = paths.config.parent() {
        list.push(parent.to_path_buf());
    }
    list.push(paths.image_dir.clone());
    list.push(paths.storage_dir.clone());
    list.push(paths.key_dir.clone());
    list
}

/// Reports each step from the host facts. `units` is the last
/// `systemctl show` reading, which is what says whether a unit file is
/// installed and enabled. `role` says which units this machine is meant
/// to have, so a runner is not reported as a half-installed controller
/// (SPEC 3.4).
pub fn steps(
    paths: &Paths,
    facts: &HostFacts,
    units: &[UnitStatus],
    config_loaded: Option<bool>,
    role: Role,
) -> Vec<Step> {
    let wanted = role.units();
    let missing = &facts.missing_directories;
    let role_unsure = facts.config_installed && config_loaded == Some(false);
    let binaries_done = facts.missing_binaries.is_empty() && facts.stale_binaries.is_empty();
    let installed_units = units
        .iter()
        .filter(|unit| unit.wanted && unit.installed())
        .count();
    let enabled_units = units
        .iter()
        .filter(|unit| unit.wanted && unit.enabled())
        .count();

    vec![
        Step {
            kind: StepKind::Binary,
            title: "bentod and bento-monitor".to_string(),
            detail: binary_detail(paths, facts),
            state: StepState::of(
                binaries_done,
                paths.source.is_none().then(|| {
                    "no source tree found above the working directory; pass --source".to_string()
                }),
            ),
        },
        Step {
            kind: StepKind::Directories,
            title: "state directories".to_string(),
            // Bento checks that the image and storage directories exist
            // but creates neither, so a missing one refuses startup
            // (DEPLOYING.md 4).
            detail: if missing.is_empty() {
                "configuration, image, storage, and key directories exist".to_string()
            } else {
                format!("missing: {}", missing.join(", "))
            },
            state: StepState::of(missing.is_empty(), None),
        },
        Step {
            kind: StepKind::Config,
            title: "configuration file".to_string(),
            detail: match (facts.config_installed, config_loaded) {
                (false, _) => format!("{} is missing", paths.config.display()),
                (true, Some(true)) => format!("{} loads", paths.config.display()),
                (true, Some(false)) => format!(
                    "{} does not load; see the Config tab",
                    paths.config.display()
                ),
                (true, None) => paths.config.display().to_string(),
            },
            state: StepState::of(
                facts.config_installed,
                paths
                    .source
                    .is_none()
                    .then(|| "no bento.example.toml to copy; pass --source".to_string()),
            ),
        },
        Step {
            kind: StepKind::Units,
            title: "systemd unit files".to_string(),
            detail: if installed_units == wanted.len() {
                format!(
                    "{} for a {} in {}",
                    wanted.len(),
                    role.as_str(),
                    paths.unit_dir.display()
                )
            } else {
                format!("{installed_units} of {} installed", wanted.len())
            },
            state: StepState::of(
                installed_units == wanted.len(),
                if role_unsure {
                    Some(CONFIG_DOES_NOT_LOAD.to_string())
                } else {
                    (!facts.missing_binaries.is_empty())
                        .then(|| "install the binaries first".to_string())
                },
            ),
        },
        Step {
            kind: StepKind::Enable,
            title: "enabled at boot".to_string(),
            detail: format!("{enabled_units} of {} enabled", wanted.len()),
            state: StepState::of(
                enabled_units == wanted.len(),
                if role_unsure {
                    Some(CONFIG_DOES_NOT_LOAD.to_string())
                } else {
                    (installed_units != wanted.len())
                        .then(|| "install the unit files first".to_string())
                },
            ),
        },
    ]
}

/// What the binary step says about itself. A stale copy is named, so a
/// file that merely exists is not "done" (DEPLOYING.md 4).
fn binary_detail(paths: &Paths, facts: &HostFacts) -> String {
    let mut parts = Vec::new();
    if !facts.missing_binaries.is_empty() {
        parts.push(format!("missing: {}", facts.missing_binaries.join(", ")));
    }
    if !facts.stale_binaries.is_empty() {
        parts.push(format!(
            "older than the built copy: {}",
            facts.stale_binaries.join(", ")
        ));
    }
    if parts.is_empty() {
        let directory = paths
            .binary
            .parent()
            .map(|dir| dir.display().to_string())
            .unwrap_or_default();
        return format!("bentod and bento-monitor in {directory}");
    }
    parts.join("; ")
}

/// Why a step has no commands to run.
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("no source tree; pass --source")]
    NoSource,
    #[error("the install script needs bentod and bento-monitor side by side under those names")]
    BinariesNotSideBySide,
    #[error("every state directory exists already")]
    DirectoriesExist,
    #[error("no bento.example.toml; pass --source")]
    NoExampleConfig,
    #[error("{} exists already; this step never overwrites it. Edit it on the Config tab.", .0.display())]
    ConfigExists(PathBuf),
    #[error("staging {unit}: {source}")]
    Staging {
        unit: &'static str,
        #[source]
        source: io::Error,
    },
}

/// The commands one step runs, in order. A step stops at the first
/// command that fails.
///
/// Writing a unit file needs privilege, so the text is rendered to a
/// temporary file first and `install` moves it into place. That keeps
/// every privileged act a command the operator saw. `staging` holds the
/// rendered files as long as the prompt that shows them.
pub fn commands(
    kind: StepKind,
    paths: &Paths,
    euid: u32,
    role: Role,
    staging: &mut Staging,
) -> Result<Vec<Cmd>, InstallError> {
    match kind {
        StepKind::Binary => binary_commands(paths, euid),
        StepKind::Directories => {
            let missing: Vec<PathBuf> = directories(paths)
                .into_iter()
                .filter(|dir| !dir.is_dir())
                .collect();
            let commands = directory_commands(paths, &missing, euid);
            if commands.is_empty() {
                return Err(InstallError::DirectoriesExist);
            }
            Ok(commands)
        }
        StepKind::Config => config_commands(paths, euid),
        StepKind::Units => unit_commands(paths, euid, role, staging),
        StepKind::Enable => {
            let mut args = vec!["enable".to_string()];
            args.extend(role.units().iter().map(|unit| unit.name.to_string()));
            Ok(vec![Cmd::owned("systemctl", args).privileged(euid)])
        }
    }
}

/// Build as the operator, then run the install script with privilege: a
/// root-owned `target/` would leave the tree unbuildable. The script is
/// the one `sudo make install` runs, so the old binaries and the database
/// copy stay available (DEPLOYING.md 6). It puts both binaries in one
/// directory under their own names.
fn binary_commands(paths: &Paths, euid: u32) -> Result<Vec<Cmd>, InstallError> {
    let source = paths.source.as_ref().ok_or(InstallError::NoSource)?;
    let bin_dir = paths
        .binary
        .parent()
        .filter(|dir| {
            paths.monitor.parent() == Some(*dir)
                && paths.binary.file_name() == Some("bentod".as_ref())
                && paths.monitor.file_name() == Some("bento-monitor".as_ref())
        })
        .ok_or(InstallError::BinariesNotSideBySide)?;
    let script = source.join("scripts/install.sh").display().to_string();
    let release = source.join("target/release").display().to_string();
    let install = if bin_dir == Path::new(DEFAULT_BINARY).parent().expect("absolute") {
        Cmd::owned(script, vec![release])
    } else {
        // sudo clears the environment, so env sets it after.
        Cmd::owned(
            "env",
            vec![
                format!("BENTO_BIN_DIR={}", bin_dir.display()),
                script,
                release,
            ],
        )
    };
    Ok(vec![
        Cmd::new("make", &["build"]).in_dir(source.display().to_string()),
        install.privileged(euid),
    ])
}

/// `install` overwrites, and the live file carries the secrets
/// (DEPLOYING.md 4), so a stale "not done" must never replace it with the
/// example.
fn config_commands(paths: &Paths, euid: u32) -> Result<Vec<Cmd>, InstallError> {
    let example = paths
        .example_config()
        .ok_or(InstallError::NoExampleConfig)?;
    if paths.config.symlink_metadata().is_ok() {
        return Err(InstallError::ConfigExists(paths.config.clone()));
    }
    // 0600: the file carries the OIDC secret (DEPLOYING.md 4).
    Ok(vec![
        Cmd::owned(
            "install",
            vec![
                "-m".into(),
                "0600".into(),
                example.display().to_string(),
                paths.config.display().to_string(),
            ],
        )
        .privileged(euid),
    ])
}

fn unit_commands(
    paths: &Paths,
    euid: u32,
    role: Role,
    staging: &mut Staging,
) -> Result<Vec<Cmd>, InstallError> {
    let mut commands = Vec::new();
    for unit in role.units() {
        let text = systemd::unit_file(
            unit,
            &paths.binary.display().to_string(),
            paths.config_flag(),
        );
        let staged = staging
            .stage(&format!("{}.staged", unit.name), &text)
            .map_err(|source| InstallError::Staging {
                unit: unit.name,
                source,
            })?;
        commands.push(
            Cmd::owned(
                "install",
                vec![
                    "-m".into(),
                    "0644".into(),
                    staged.display().to_string(),
                    paths.unit_dir.join(unit.name).display().to_string(),
                ],
            )
            .privileged(euid),
        );
    }
    commands.push(systemd::daemon_reload(euid));
    Ok(commands)
}

/// The commands that create the directories in `missing`, and only
/// those. `install -d -m` sets the mode of a directory that exists as
/// well, and `bentod` keeps the key directory at 0700: running the step
/// again must not widen it. The key directory is created 0700.
fn directory_commands(paths: &Paths, missing: &[PathBuf], euid: u32) -> Vec<Cmd> {
    let (keys, others): (Vec<&PathBuf>, Vec<&PathBuf>) =
        missing.iter().partition(|dir| **dir == paths.key_dir);
    let mut commands = Vec::new();
    for (mode, list) in [("0755", others), ("0700", keys)] {
        if list.is_empty() {
            continue;
        }
        let mut args = vec!["-d".to_string(), "-m".to_string(), mode.to_string()];
        args.extend(list.iter().map(|dir| dir.display().to_string()));
        commands.push(Cmd::owned("install", args).privileged(euid));
    }
    commands
}

/// The directory that holds rendered unit files between the moment a
/// prompt opens and the moment the operator answers it.
///
/// The privileged `install` runs later than the write, so the path must
/// not be one a local user can predict or prepare (DEPLOYING.md 6). The
/// directory has a random name and mode 0700, and this process creates
/// it. It is removed when this value is dropped or cleared.
#[derive(Debug, Default)]
pub struct Staging {
    dir: Option<tempfile::TempDir>,
}

impl Staging {
    pub fn stage(&mut self, name: &str, text: &str) -> io::Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let dir = match &self.dir {
            Some(dir) => dir,
            None => self.dir.insert(
                tempfile::Builder::new()
                    .prefix("bento-monitor-")
                    // Not left to the library's default, which a test
                    // showed to be 0755 under a usual umask.
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir()?,
            ),
        };
        stage_in(dir.path(), name, text)
    }

    /// Removes the directory and what it holds.
    pub fn clear(&mut self) {
        self.dir = None;
    }
}

/// Writes one rendered file into `base`. The file is new (`O_EXCL`, which
/// does not follow a symlink at the name) and readable by its owner only.
fn stage_in(base: &Path, name: &str, text: &str) -> io::Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let path = base.join(name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(text.as_bytes())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_done_step_is_never_blocked() {
        let reason = || Some("why".to_string());
        assert_eq!(StepState::of(true, reason()), StepState::Done);
        assert_eq!(StepState::of(true, None), StepState::Done);
        assert_eq!(
            StepState::of(false, reason()),
            StepState::Blocked("why".to_string())
        );
        assert_eq!(StepState::of(false, None), StepState::Ready);
    }
    use crate::app::merge_units;
    use crate::systemd::{RUNNER, SERVE, UNITS};

    fn paths(source: Option<PathBuf>) -> Paths {
        Paths {
            binary: PathBuf::from(DEFAULT_BINARY),
            monitor: PathBuf::from(DEFAULT_MONITOR),
            config: PathBuf::from(DEFAULT_CONFIG),
            unit_dir: PathBuf::from(UNIT_DIR),
            image_dir: PathBuf::from("/var/lib/bento/images"),
            storage_dir: PathBuf::from("/var/lib/bento/storage"),
            key_dir: PathBuf::from("/var/lib/bento/keys"),
            source,
        }
    }

    /// A step that stages nothing, so the staging directory has no use.
    fn cmds(
        kind: StepKind,
        paths: &Paths,
        euid: u32,
        role: Role,
    ) -> Result<Vec<Cmd>, InstallError> {
        commands(kind, paths, euid, role, &mut Staging::default())
    }

    fn ready() -> HostFacts {
        HostFacts {
            missing_binaries: Vec::new(),
            stale_binaries: Vec::new(),
            config_installed: true,
            missing_directories: Vec::new(),
        }
    }

    #[test]
    fn the_default_configuration_path_needs_no_flag() {
        assert_eq!(paths(None).config_flag(), None);
        let mut other = paths(None);
        other.config = PathBuf::from("/srv/bento.toml");
        assert_eq!(other.config_flag(), Some("/srv/bento.toml"));
    }

    #[test]
    fn the_source_tree_is_found_by_walking_up() {
        let root = std::env::current_dir().expect("cwd");
        let source = find_source(&root.join("crates/config/src"));
        // The test itself runs inside the source tree.
        assert_eq!(source, find_source(&root));
        assert!(source.is_some());
        assert_eq!(find_source(Path::new("/")), None);
    }

    #[test]
    fn the_directory_step_creates_the_configuration_directory_as_well() {
        let commands = directory_commands(&paths(None), &directories(&paths(None)), 0);
        let line = commands[0].display();
        assert!(line.starts_with("install -d -m 0755 "), "{line}");
        for expected in [
            "/etc/bento",
            "/var/lib/bento/images",
            "/var/lib/bento/storage",
        ] {
            assert!(line.contains(expected), "{line} misses {expected}");
        }
        // The key directory is the private one.
        assert_eq!(
            commands[1].display(),
            "install -d -m 0700 /var/lib/bento/keys"
        );
    }

    #[test]
    fn the_binary_step_builds_unprivileged_and_installs_through_the_script() {
        let commands = cmds(
            StepKind::Binary,
            &paths(Some(PathBuf::from("/srv/src"))),
            1000,
            Role::Controller,
        )
        .expect("commands");
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].program, "make");
        assert_eq!(commands[0].args, ["build"]);
        assert_eq!(commands[0].dir.as_deref(), Some("/srv/src"));
        // The same install as `sudo make install`, with its backup.
        assert_eq!(
            commands[1].display(),
            "sudo /srv/src/scripts/install.sh /srv/src/target/release"
        );
    }

    #[test]
    fn the_binary_step_carries_a_moved_binary_directory() {
        let mut paths = paths(Some(PathBuf::from("/srv/src")));
        paths.binary = PathBuf::from("/opt/bento/bentod");
        paths.monitor = PathBuf::from("/opt/bento/bento-monitor");
        let step = cmds(StepKind::Binary, &paths, 1000, Role::Controller).expect("commands");
        assert_eq!(
            step[1].display(),
            "sudo env BENTO_BIN_DIR=/opt/bento /srv/src/scripts/install.sh /srv/src/target/release"
        );

        // The script cannot put the two binaries in two places.
        paths.monitor = PathBuf::from("/usr/local/bin/bento-monitor");
        assert!(cmds(StepKind::Binary, &paths, 1000, Role::Controller).is_err());
    }

    #[test]
    fn an_installed_binary_older_than_the_built_one_is_not_done() {
        let directory = tempfile::tempdir().expect("tempdir");
        let source = directory.path().join("src");
        let release = source.join("target/release");
        std::fs::create_dir_all(&release).expect("release");
        let installed = directory.path().join("bin");
        std::fs::create_dir_all(&installed).expect("bin");

        let mut paths = paths(Some(source));
        paths.binary = installed.join("bentod");
        paths.monitor = installed.join("bento-monitor");

        // Nothing installed: both binaries are missing and the step names
        // them.
        for name in ["bentod", "bento-monitor"] {
            std::fs::write(release.join(name), b"built").expect("write");
        }
        let facts = HostFacts::probe(&paths);
        assert_eq!(facts.missing_binaries, vec!["bentod", "bento-monitor"]);
        assert!(facts.stale_binaries.is_empty());

        // Installed after the build: current.
        for name in ["bentod", "bento-monitor"] {
            std::fs::write(installed.join(name), b"installed").expect("write");
            let now = std::fs::File::open(installed.join(name)).expect("open");
            now.set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
                .expect("touch");
        }
        let facts = HostFacts::probe(&paths);
        assert!(facts.missing_binaries.is_empty(), "{facts:?}");
        assert!(facts.stale_binaries.is_empty(), "{facts:?}");

        // Rebuilt and not installed: stale, and the step says which one.
        let built = std::fs::File::options()
            .write(true)
            .open(release.join("bento-monitor"))
            .expect("open");
        built
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(600))
            .expect("touch");
        let facts = HostFacts::probe(&paths);
        assert_eq!(facts.stale_binaries, vec!["bento-monitor"]);
        let steps = steps(&paths, &facts, &[], Some(true), Role::Controller);
        assert!(!steps[0].done());
        assert!(
            steps[0].detail.contains("older than the built copy"),
            "{:?}",
            steps[0]
        );
        assert!(steps[0].detail.contains("bento-monitor"), "{:?}", steps[0]);
        // A stale binary is not a blocked step: the source tree is right
        // there and the step is what fixes it.
        assert!(steps[0].blocked().is_none());
    }

    #[test]
    fn a_step_without_a_source_tree_says_so_rather_than_running() {
        assert!(cmds(StepKind::Binary, &paths(None), 0, Role::Controller).is_err());
        assert!(cmds(StepKind::Config, &paths(None), 0, Role::Controller).is_err());
        let steps = steps(
            &paths(None),
            &HostFacts {
                missing_binaries: vec!["bentod".to_string()],
                ..ready()
            },
            &[],
            None,
            Role::Controller,
        );
        assert!(steps[0].blocked().is_some());
    }

    #[test]
    fn the_unit_step_stages_every_unit_and_reloads() {
        let mut staging = Staging::default();
        let commands = commands(
            StepKind::Units,
            &paths(None),
            0,
            Role::Controller,
            &mut staging,
        )
        .expect("commands");
        assert_eq!(commands.len(), UNITS.len() + 1);
        for (command, unit) in commands.iter().zip(UNITS) {
            let line = command.display();
            assert!(
                line.contains(&format!("/etc/systemd/system/{}", unit.name)),
                "{line}"
            );
            let staged = &command.args[command.args.len() - 2];
            let text = std::fs::read_to_string(staged).expect("staged unit");
            assert!(
                text.contains(&format!("ExecStart={DEFAULT_BINARY} {}", unit.subcommand)),
                "{text}"
            );
        }
        assert_eq!(commands[UNITS.len()].display(), "systemctl daemon-reload");
    }

    #[test]
    fn a_runner_machine_installs_and_enables_only_the_runner_unit() {
        let mut staging = Staging::default();
        let units = commands(StepKind::Units, &paths(None), 0, Role::Runner, &mut staging)
            .expect("commands");
        // One unit file, then the reload.
        assert_eq!(units.len(), 2);
        assert!(units[0].display().contains(RUNNER), "{:?}", units[0]);

        let enable = cmds(StepKind::Enable, &paths(None), 0, Role::Runner).expect("commands");
        assert_eq!(enable[0].display(), format!("systemctl enable {RUNNER}"));
    }

    fn installed_unit(name: &str, enabled: bool) -> UnitStatus {
        UnitStatus {
            name: name.to_string(),
            load_state: "loaded".to_string(),
            fragment_path: Some(format!("{UNIT_DIR}/{name}")),
            file_state: if enabled { "enabled" } else { "disabled" }.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn a_host_with_everything_reports_every_step_done() {
        let parsed: Vec<UnitStatus> = UNITS
            .iter()
            .map(|unit| installed_unit(unit.name, true))
            .collect();
        let units = merge_units(&parsed, Role::Controller);
        let steps = steps(&paths(None), &ready(), &units, Some(true), Role::Controller);
        assert!(steps.iter().all(|step| step.done()), "{steps:?}");
        assert!(steps.iter().all(|step| step.blocked().is_none()));
    }

    #[test]
    fn a_runner_with_its_one_unit_reports_every_step_done() {
        // The same machine read as a controller is three units short.
        // This is the whole reason the role exists (SPEC 3.4).
        let parsed = vec![installed_unit(RUNNER, true)];
        let runner = merge_units(&parsed, Role::Runner);
        let steps = steps(&paths(None), &ready(), &runner, Some(true), Role::Runner);
        assert!(steps.iter().all(|step| step.done()), "{steps:?}");
        assert_eq!(steps[3].detail, "1 for a runner in /etc/systemd/system");

        let controller = merge_units(&parsed, Role::Controller);
        let as_controller = super::steps(
            &paths(None),
            &ready(),
            &controller,
            Some(true),
            Role::Controller,
        );
        assert!(!as_controller[3].done());
        assert_eq!(as_controller[3].detail, "1 of 4 installed");
    }

    #[test]
    fn a_bare_host_blocks_the_steps_that_depend_on_earlier_ones() {
        let facts = HostFacts {
            missing_binaries: vec!["bentod".to_string(), "bento-monitor".to_string()],
            stale_binaries: Vec::new(),
            config_installed: false,
            missing_directories: vec!["/var/lib/bento/storage".to_string()],
        };
        let steps = steps(
            &paths(Some(PathBuf::from("/srv/bento"))),
            &facts,
            &[],
            Some(false),
            Role::Controller,
        );
        assert!(steps.iter().all(|step| !step.done()));
        assert_eq!(steps[1].detail, "missing: /var/lib/bento/storage");
        assert!(
            steps[3].blocked().is_some(),
            "no binary yet, so the units wait"
        );
        assert!(
            steps[4].blocked().is_some(),
            "no unit files yet, so enabling waits"
        );
    }

    #[test]
    fn a_half_installed_host_counts_what_it_has() {
        let units = merge_units(&[installed_unit(SERVE, false)], Role::Controller);
        let steps = steps(&paths(None), &ready(), &units, Some(true), Role::Controller);
        assert!(!steps[3].done());
        assert_eq!(steps[3].detail, "1 of 4 installed");
        assert_eq!(steps[4].detail, "0 of 4 enabled");
        assert!(steps[4].blocked().is_some());
    }

    #[test]
    fn a_configuration_that_does_not_load_is_still_installed() {
        let facts = HostFacts {
            config_installed: true,
            missing_binaries: vec!["bentod".to_string()],
            ..ready()
        };
        let steps = steps(&paths(None), &facts, &[], Some(false), Role::Controller);
        assert!(steps[2].done());
        assert!(
            steps[2].detail.contains("does not load"),
            "{}",
            steps[2].detail
        );
    }

    #[test]
    fn the_directory_commands_leave_an_existing_directory_alone() {
        // Only the storage directory is missing. The key directory exists
        // and is 0700; naming it would set it to 0755.
        let paths = paths(None);
        let missing = vec![PathBuf::from("/var/lib/bento/storage")];
        let commands = directory_commands(&paths, &missing, 0);
        assert_eq!(commands.len(), 1);
        assert_eq!(
            commands[0].display(),
            "install -d -m 0755 /var/lib/bento/storage"
        );
        assert!(!commands[0].display().contains("keys"));
        assert!(directory_commands(&paths, &[], 0).is_empty());
    }

    #[test]
    fn the_configuration_step_never_overwrites_an_existing_file() {
        let directory = tempfile::tempdir().expect("tempdir");
        let mut paths = paths(Some(PathBuf::from("/srv/bento")));
        paths.config = directory.path().join("bento.toml");

        // Absent: the copy is offered.
        let commands = cmds(StepKind::Config, &paths, 0, Role::Controller).expect("commands");
        assert!(commands[0].display().starts_with("install -m 0600 "));

        // Present, whatever the step flag says: no command at all.
        std::fs::write(&paths.config, "secret").expect("write");
        let error = cmds(StepKind::Config, &paths, 0, Role::Controller).unwrap_err();
        assert!(matches!(error, InstallError::ConfigExists(_)), "{error}");
        assert!(error.to_string().contains("never overwrites"));
    }

    #[test]
    fn a_configuration_that_does_not_load_blocks_the_unit_and_enable_steps() {
        let facts = HostFacts {
            config_installed: true,
            ..ready()
        };
        let steps = steps(&paths(None), &facts, &[], Some(false), Role::Controller);
        assert_eq!(steps[3].blocked(), Some(CONFIG_DOES_NOT_LOAD));
        assert_eq!(steps[4].blocked(), Some(CONFIG_DOES_NOT_LOAD));

        // A host with no file yet is a fresh host, not a broken one.
        let fresh = HostFacts {
            config_installed: false,
            ..ready()
        };
        let steps = super::steps(&paths(None), &fresh, &[], Some(false), Role::Controller);
        assert_ne!(steps[3].blocked(), Some(CONFIG_DOES_NOT_LOAD));
    }

    #[test]
    fn staging_uses_a_private_new_directory_and_a_private_new_file() {
        use std::os::unix::fs::PermissionsExt;
        let mut staging = Staging::default();
        let path = staging.stage("a.staged", "text").expect("stage");
        let mode = |path: &Path| path.metadata().expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        let directory = path.parent().expect("directory").to_path_buf();
        assert_eq!(mode(&directory), 0o700);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "text");

        // Another stager gets another directory.
        let mut other = Staging::default();
        let second = other.stage("a.staged", "text").expect("stage");
        assert_ne!(second.parent(), path.parent());

        // The files go with the directory.
        staging.clear();
        assert!(!directory.exists());
    }

    #[test]
    fn staging_does_not_follow_a_symlink_or_replace_a_file() {
        let base = tempfile::tempdir().expect("tempdir");
        let target = base.path().join("victim");
        std::fs::write(&target, "keep").expect("write");
        std::os::unix::fs::symlink(&target, base.path().join("a.staged")).expect("symlink");
        assert!(stage_in(base.path(), "a.staged", "evil").is_err());
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "keep");

        std::fs::write(base.path().join("b.staged"), "old").expect("write");
        assert!(stage_in(base.path(), "b.staged", "new").is_err());
    }
}
