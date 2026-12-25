//! The end-to-end harness.
//!
//! It builds a whole Bento deployment in a temporary directory and runs
//! the real `bentod` binary against it: real configuration parsing, a real
//! SQLite database, real `qemu-img` and `xorriso`, a real HTTP listener on
//! loopback, and real bearer-token authentication. Only these things
//! outside the binary are substituted, because a CI runner cannot supply
//! them:
//!
//! * libvirtd, replaced by [`crate::libvirtd::Libvirtd`] on a Unix socket;
//! * the image mirror, replaced by [`crate::imageserver::ImageServer`];
//! * `nft`, replaced by a stub on `PATH` that records the ruleset. Loading
//!   a real ruleset needs `CAP_NET_ADMIN` and would rewrite the runner's
//!   own firewall;
//! * `ip` and `sysctl`, replaced by stubs on `PATH` that accept every change,
//!   because routes and proxy ARP flags need `CAP_NET_ADMIN` too.
//!
//! Everything else is the shipped code path.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::imageserver::ImageServer;
use crate::libvirtd::Libvirtd;

/// The image name in the allowlist, and so the image every test creates
/// instances from.
pub const IMAGE_NAME: &str = "debian-13";
/// The seeded account. It is also the one operator.
pub const USER_NAME: &str = "tester";
/// How long readiness and state polling wait before failing.
const TIMEOUT: Duration = Duration::from_secs(60);

/// A running Bento under test.
pub struct Bento {
    dir: TempDir,
    config: PathBuf,
    base_url: String,
    token: String,
    http: reqwest::Client,
    serve: Option<std::process::Child>,
    /// The subnet the store allocated to the seeded account.
    pub user_subnet: String,
    /// The libvirt network that subnet implies, for example
    /// `bento-user-0`.
    pub user_network: String,
    pub libvirtd: Libvirtd,
    /// The second machine of a mixed deployment.
    pub runner: Option<Machine>,
    /// The `bentod runner` of the controller's own machine, which a mixed
    /// deployment lists in `[[runners]]` so the controller polls itself.
    controller_runner: Option<std::process::Child>,
    images: ImageServer,
}

/// A second machine: its own `bentod runner`, directories, and fake libvirtd.
pub struct Machine {
    dir: TempDir,
    child: Option<std::process::Child>,
    pub libvirtd: Libvirtd,
    /// The name in the controller's `[[runners]]` entry.
    pub name: String,
    pub arch: bento_types::Arch,
}

impl Machine {
    /// Where this machine keeps image versions.
    pub fn image_dir(&self) -> PathBuf {
        self.dir.path().join("images")
    }

    /// Where this machine keeps overlay disks and seed ISOs.
    pub fn storage_dir(&self) -> PathBuf {
        self.dir.path().join("storage")
    }

    /// The runner's stderr so far.
    pub fn log(&self) -> String {
        let text = std::fs::read_to_string(self.dir.path().join("runner.log")).unwrap_or_default();
        format!("---- bentod runner log ----\n{text}---------------------------")
    }

    /// The file names in the image directory, sorted.
    pub fn image_files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.image_dir())
            .expect("read the runner image directory")
            .filter_map(|entry| Some(entry.ok()?.file_name().to_string_lossy().into_owned()))
            .filter(|name| name.ends_with(".qcow2"))
            .collect();
        names.sort();
        names
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Image bodies of the mixed deployment. Each differs in size, so each
/// has its own checksum.
const CONTROLLER_PATH: &str = "/controller-arch.qcow2";
const RUNNER_PATH: &str = "/runner-arch.qcow2";
const ONLY_PATH: &str = "/runner-only.qcow2";
/// An image with a source for the runner's architecture alone.
pub const RUNNER_ONLY_IMAGE: &str = "runner-only";
/// The machine ID the second machine reports. Two `bentod` processes on one
/// host would otherwise share `/etc/machine-id`.
const RUNNER_MACHINE_ID: &str = "0123456789abcdef0123456789abcdef";

impl Drop for Bento {
    fn drop(&mut self) {
        // A test that fails mid-way still leaves no stray daemon.
        if let Some(child) = self.serve.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(child) = self.controller_runner.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // The other machine's `Drop` stops it, after the controller stops
        // calling it.
    }
}

impl Bento {
    /// Brings up a deployment: fake libvirtd, image mirror, configuration,
    /// a seeded account, a real `bentod fetch-images`, and finally
    /// `bentod serve` answering on loopback.
    pub async fn start() -> Self {
        install_crypto_provider();
        let dir = tempfile::Builder::new()
            .prefix("bento-e2e-")
            .tempdir()
            .expect("create temporary directory");
        let path = dir.path().to_path_buf();
        for name in ["images", "storage", "keys", "bin"] {
            std::fs::create_dir(path.join(name)).expect("create directory");
        }
        write_stubs(&path.join("bin"));

        let socket = path.join("libvirt.sock");
        let libvirtd = Libvirtd::start(&socket).expect("start fake libvirtd");

        let image_body = build_image(&path, 64);
        let checksum = hex_digest(&image_body);
        let images = ImageServer::start(image_body)
            .await
            .expect("start image server");

        let port = free_port();
        let base_url = format!("http://127.0.0.1:{port}");
        let config = path.join("bento.toml");
        std::fs::write(
            &config,
            configuration(&path, &socket, port, images.url(), &checksum),
        )
        .expect("write configuration");

        let (token, user_subnet) = seed_account(&path.join("bento.db")).await;
        let user_network = network_name(&user_subnet);

        run_to_completion(&config, &path, &["fetch-images"]);

        let serve = spawn_serve(&config, &path);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("build HTTP client");

        let mut bento = Self {
            dir,
            config,
            base_url,
            token,
            http,
            serve: Some(serve),
            user_subnet,
            user_network,
            libvirtd,
            runner: None,
            controller_runner: None,
            images,
        };
        bento.wait_until_ready().await;
        bento
    }

    /// Brings up a controller of this machine's architecture and a runner
    /// of the other one, each with its own fake libvirtd. The image has a
    /// different source (and so different bytes) for each architecture.
    /// The runner owns one slot, so it can take instances.
    ///
    /// Not covered: routes between the two machines. A stub `ip` accepts
    /// every route, so the runner never carries a packet.
    pub async fn start_mixed() -> Self {
        install_crypto_provider();
        let controller_arch = bento_types::Arch::host().expect("supported test host");
        let runner_arch = other_arch(controller_arch);
        let dir = tempfile::Builder::new()
            .prefix("bento-e2e-")
            .tempdir()
            .expect("create temporary directory");
        let path = dir.path().to_path_buf();
        for name in ["images", "storage", "keys", "bin"] {
            std::fs::create_dir(path.join(name)).expect("create directory");
        }
        write_stubs(&path.join("bin"));
        let socket = path.join("libvirt.sock");
        let libvirtd =
            Libvirtd::start_with_arch(&socket, controller_arch).expect("start fake libvirtd");

        let bodies = [
            (CONTROLLER_PATH, build_image(&path, 64)),
            (RUNNER_PATH, build_image(&path, 65)),
            (ONLY_PATH, build_image(&path, 66)),
        ];
        let sums: Vec<String> = bodies.iter().map(|(_, body)| hex_digest(body)).collect();
        let images = ImageServer::start_paths(
            bodies
                .into_iter()
                .map(|(path, body)| (path.to_owned(), body))
                .collect(),
        )
        .await
        .expect("start image server");
        let source = |arch: bento_types::Arch, path: &str, sum: &str| {
            format!(
                "[[images.sources]]\narch = \"{arch}\"\nurl = \"{}\"\nchecksum = \"sha256-{sum}\"\n",
                images.url_of(path)
            )
        };
        let images_toml = format!(
            "[[images]]\nname = \"{IMAGE_NAME}\"\n{}{}\n[[images]]\nname = \"{RUNNER_ONLY_IMAGE}\"\n{}",
            source(controller_arch, CONTROLLER_PATH, &sums[0]),
            source(runner_arch, RUNNER_PATH, &sums[1]),
            source(runner_arch, ONLY_PATH, &sums[2]),
        );

        // The runner machine.
        let runner_dir = tempfile::Builder::new()
            .prefix("bento-e2e-runner-")
            .tempdir()
            .expect("create temporary directory");
        let rpath = runner_dir.path().to_path_buf();
        for name in ["images", "storage", "keys", "bin"] {
            std::fs::create_dir(rpath.join(name)).expect("create directory");
        }
        write_stubs(&rpath.join("bin"));
        std::fs::write(rpath.join("machine-id"), format!("{RUNNER_MACHINE_ID}\n"))
            .expect("write machine id");
        let runner_socket = rpath.join("libvirt.sock");
        let runner_libvirtd = Libvirtd::start_with_arch(&runner_socket, runner_arch)
            .expect("start the runner's fake libvirtd");
        let runner_port = free_port();
        let runner_name = "runner-b.example.org".to_owned();
        let runner_config = rpath.join("bento.toml");
        std::fs::write(
            &runner_config,
            configuration_with(
                &rpath,
                &runner_socket,
                free_port(),
                &images_toml,
                &format!(
                    "[runner]\nlisten = \"127.0.0.1:{runner_port}\"\nfence_db = \"{}/fence.db\"\n",
                    rpath.display()
                ),
            ),
        )
        .expect("write the runner configuration");
        let runner_log = std::fs::File::create(rpath.join("runner.log")).expect("create log");
        let child = command(&runner_config, &rpath)
            .env("BENTO_MACHINE_ID_FILE", rpath.join("machine-id"))
            .arg("runner")
            .stdout(Stdio::null())
            .stderr(Stdio::from(runner_log))
            .spawn()
            .expect("spawn bentod runner");
        let mut machine = Machine {
            dir: runner_dir,
            child: Some(child),
            libvirtd: runner_libvirtd,
            name: runner_name.clone(),
            arch: runner_arch,
        };
        let deadline = Instant::now() + TIMEOUT;
        while !machine.log().contains("runner listening") {
            if let Some(child) = machine.child.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                panic!(
                    "bentod runner exited early with {status}\n{}",
                    machine.log()
                );
            }
            assert!(
                Instant::now() < deadline,
                "bentod runner never listened\n{}",
                machine.log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // The controller. Its own machine is listed under a name that is not
        // its hostname, with a runner of its own, because placement reads
        // each machine's health from a poll. The first poll adopts the entry
        // into the controller's row.
        let port = free_port();
        let base_url = format!("http://127.0.0.1:{port}");
        let config = path.join("bento.toml");
        let own_port = free_port();
        let own_name = "controller.example.org";
        std::fs::write(
            &config,
            configuration_with(
                &path,
                &socket,
                port,
                &images_toml,
                &format!(
                    "[runner]\nlisten = \"127.0.0.1:{own_port}\"\nfence_db = \"{}/fence.db\"\n\
                     [[runners]]\nname = \"{own_name}\"\nendpoint = \"http://127.0.0.1:{own_port}\"\nunderlay = \"127.0.0.2\"\n\
                     [[runners]]\nname = \"{runner_name}\"\nendpoint = \"http://127.0.0.1:{runner_port}\"\n",
                    path.display()
                ),
            ),
        )
        .expect("write configuration");
        let mut controller_runner = {
            let log = std::fs::File::create(path.join("runner.log")).expect("create log");
            command(&config, &path)
                .arg("runner")
                .stdout(Stdio::null())
                .stderr(Stdio::from(log))
                .spawn()
                .expect("spawn the controller machine's runner")
        };
        let deadline = Instant::now() + TIMEOUT;
        while !std::fs::read_to_string(path.join("runner.log"))
            .unwrap_or_default()
            .contains("runner listening")
        {
            if let Ok(Some(status)) = controller_runner.try_wait() {
                panic!("the controller machine's runner exited early with {status}");
            }
            assert!(
                Instant::now() < deadline,
                "the controller machine's runner never listened"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (token, user_subnet) = seed_account(&path.join("bento.db")).await;
        let user_network = network_name(&user_subnet);
        run_to_completion(&config, &path, &["fetch-images"]);
        let serve = spawn_serve(&config, &path);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("build HTTP client");
        let mut bento = Self {
            dir,
            config,
            base_url,
            token,
            http,
            serve: Some(serve),
            user_subnet,
            user_network,
            libvirtd,
            runner: Some(machine),
            controller_runner: Some(controller_runner),
            images,
        };
        bento.wait_until_ready().await;
        bento
    }

    /// The paths the image server was asked for, in order.
    pub fn image_requests(&self) -> Vec<String> {
        self.images.requests()
    }

    /// Where the source of each architecture is served, as the harness
    /// configured it: the controller's, then the runner's, then the
    /// runner-only image's.
    pub fn source_paths() -> [&'static str; 3] {
        [CONTROLLER_PATH, RUNNER_PATH, ONLY_PATH]
    }

    /// The machine's own architecture and the runner's.
    pub fn arches() -> (bento_types::Arch, bento_types::Arch) {
        let controller = bento_types::Arch::host().expect("supported test host");
        (controller, other_arch(controller))
    }

    /// The first slot goes to the runner: halve each user /24, then give it
    /// the second half.
    pub fn give_runner_a_slot(&self) {
        let name = &self.runner.as_ref().expect("a mixed deployment").name;
        self.run_subcommand(&["slots", "set-prefix", "25"]);
        self.run_subcommand(&["slots", "give", "1", name]);
    }

    // ------------------------------------------------------------ HTTP

    pub async fn get(&self, path: &str) -> Response {
        self.send(self.http.get(self.url(path))).await
    }

    pub async fn post(&self, path: &str, body: serde_json::Value) -> Response {
        self.send(self.http.post(self.url(path)).json(&body)).await
    }

    pub async fn post_empty(&self, path: &str) -> Response {
        self.send(self.http.post(self.url(path))).await
    }

    pub async fn delete(&self, path: &str) -> Response {
        self.send(self.http.delete(self.url(path))).await
    }

    /// Sends a request with no credential, for the tests that check the
    /// endpoint refuses one.
    pub async fn get_anonymous(&self, path: &str) -> Response {
        let response = self
            .http
            .get(self.url(path))
            .send()
            .await
            .unwrap_or_else(|error| self.fail(&format!("GET {path}: {error}")));
        Response::read(response).await
    }

    pub async fn post_anonymous(&self, path: &str, body: serde_json::Value) -> Response {
        let response = self
            .http
            .post(self.url(path))
            .json(&body)
            .send()
            .await
            .unwrap_or_else(|error| self.fail(&format!("POST {path}: {error}")));
        Response::read(response).await
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Response {
        let response = request
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap_or_else(|error| self.fail(&format!("request failed: {error}")));
        Response::read(response).await
    }

    // ----------------------------------------------------------- Waits

    /// Polls the instance list until `name` reports `state`, and returns
    /// the instance. Bento reaches a state through the lifecycle poller,
    /// so no single response is authoritative.
    pub async fn wait_for_state(&self, name: &str, state: &str) -> serde_json::Value {
        let deadline = Instant::now() + TIMEOUT;
        let mut last = String::from("<never listed>");
        loop {
            let response = self.get("/api/instances").await;
            if let Some(instance) = response
                .json()
                .get("instances")
                .and_then(|value| value.as_array())
                .and_then(|instances| {
                    instances
                        .iter()
                        .find(|instance| instance["name"] == name)
                        .cloned()
                })
            {
                last = instance["state"].as_str().unwrap_or_default().to_string();
                if last == state {
                    return instance;
                }
            }
            if Instant::now() >= deadline {
                self.fail(&format!(
                    "instance {name} never reached state {state}; last state was {last}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(child) = self.serve.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                self.fail(&format!("bentod serve exited early with {status}"));
            }
            if let Ok(response) = self
                .http
                .get(self.url("/api/whoami"))
                .bearer_auth(&self.token)
                .send()
                .await
                && response.status().is_success()
            {
                return;
            }
            if Instant::now() >= deadline {
                self.fail("bentod serve never answered /api/whoami");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    // ------------------------------------------------------- Assertions

    /// Every nftables ruleset `bentod` has applied, concatenated. The
    /// control plane reloads the whole table on each change.
    pub fn nft_rulesets(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("nft.log")).unwrap_or_default()
    }

    /// Where image versions land, one file per checksum.
    pub fn image_dir(&self) -> PathBuf {
        self.dir.path().join("images")
    }

    /// Where the version of this checksum belongs. The store is content
    /// addressed, so the name follows the checksum.
    pub fn image_path(&self, checksum: &str) -> PathBuf {
        self.image_dir().join(format!("{checksum}.qcow2"))
    }

    /// Where overlay disks and seed ISOs land.
    pub fn storage_dir(&self) -> PathBuf {
        self.dir.path().join("storage")
    }

    /// The files under the storage directory, sorted. Overlay disks and
    /// seed ISOs land here.
    pub fn storage_files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.path().join("storage"))
            .expect("read storage directory")
            .filter_map(|entry| Some(entry.ok()?.file_name().to_string_lossy().into_owned()))
            .collect();
        names.sort();
        names
    }

    /// Stops the daemon with SIGTERM and asserts it shut down cleanly.
    /// An orderly stop releases the controller lease, so the test
    /// checks it rather than killing the process.
    pub fn shutdown(&mut self) {
        let Some(mut child) = self.serve.take() else {
            return;
        };
        let pid = child.id().to_string();
        let signalled = Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .expect("send SIGTERM");
        assert!(signalled.success(), "kill -TERM {pid} failed");

        let deadline = Instant::now() + TIMEOUT;
        loop {
            match child.try_wait().expect("wait for bentod") {
                Some(status) => {
                    assert!(
                        status.success(),
                        "bentod serve exited with {status}\n{}",
                        self.log()
                    );
                    return;
                }
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "bentod serve ignored SIGTERM for {TIMEOUT:?}\n{}",
                        self.log()
                    );
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    /// The daemon's stderr so far. Every failure report carries it,
    /// because a failure here is usually explained by one log line.
    pub fn log(&self) -> String {
        let text = std::fs::read_to_string(self.dir.path().join("serve.log")).unwrap_or_default();
        format!("---- bentod serve log ----\n{text}--------------------------")
    }

    fn fail(&self, message: &str) -> ! {
        panic!("{message}\n{}", self.log());
    }

    /// Runs another `bentod` subcommand against the same deployment.
    pub fn run_subcommand(&self, args: &[&str]) -> String {
        run_to_completion(&self.config, self.dir.path(), args)
    }
}

/// One API response, read in full so the body is available after the
/// status has been checked.
pub struct Response {
    pub status: u16,
    pub headers: reqwest::header::HeaderMap,
    pub body: String,
}

impl Response {
    async fn read(response: reqwest::Response) -> Self {
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.text().await.unwrap_or_default();
        Self {
            status,
            headers,
            body,
        }
    }

    /// Asserts the status and returns the response, for chaining.
    pub fn expect_status(self, want: u16) -> Self {
        assert_eq!(
            self.status, want,
            "unexpected status; body was {:?}",
            self.body
        );
        self
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("body is not JSON ({error}): {:?}", self.body))
    }
}

// ------------------------------------------------------------- Setup

/// Writes the configuration. Every path points inside the temporary
/// directory, so a test can never touch a real deployment.
fn configuration(dir: &Path, socket: &Path, port: u16, image_url: &str, checksum: &str) -> String {
    let images = format!(
        r#"[[images]]
name = "{IMAGE_NAME}"

[[images.sources]]
arch = "{host_arch}"
url = "{image_url}"
checksum = "sha256-{checksum}"

# A source for the other architecture is never fetched here: this machine
# is not that architecture.
[[images.sources]]
arch = "{other_arch}"
url = "http://127.0.0.1:1/other-arch.qcow2"
"#,
        host_arch = bento_types::Arch::host().expect("supported test host"),
        other_arch = other_arch(bento_types::Arch::host().expect("supported test host")),
    );
    configuration_with(dir, socket, port, &images, "")
}

fn other_arch(arch: bento_types::Arch) -> bento_types::Arch {
    match arch {
        bento_types::Arch::Aarch64 => bento_types::Arch::X86_64,
        bento_types::Arch::X86_64 => bento_types::Arch::Aarch64,
    }
}

/// The configuration with the given `[[images]]` tables and any extra
/// top-level tables (`[runner]`, `[[runners]]`).
fn configuration_with(dir: &Path, socket: &Path, port: u16, images: &str, extra: &str) -> String {
    let dir = dir.display();
    format!(
        r#"base_domain = "e2e.test"
libvirt_uri = "qemu:///system?socket={socket}"
image_dir = "{dir}/images"
storage_dir = "{dir}/storage"
db_path = "{dir}/bento.db"
key_dir = "{dir}/keys"
private_range = "10.100.0.0/16"
dns = ["1.1.1.1"]
operators = ["{USER_NAME}"]

[listen]
http = "127.0.0.1:{port}"
# The proxy and the SSH frontend are separate processes and are not
# started here, but the ports still have to stay off the control plane's.
https = "127.0.0.1:0"
ssh = "127.0.0.1:0"

[defaults]
image = "{IMAGE_NAME}"
vcpu = 1
memory_mib = 512
disk_gib = 1

# An empty issuer leaves dashboard login off. The API tests authenticate
# with bearer tokens, which need no provider.
[oidc]
issuer = ""
client_id = ""
client_secret = ""
allow_signup = false

[mcp]
enabled = true

{images}
{extra}"#,
        socket = socket.display(),
    )
}

/// Creates the account and an API token, then closes the database so
/// `bentod` owns it alone. Returns the token plaintext and the subnet
/// the store allocated. There is no quota to seed: the only ceiling is
/// the host itself.
async fn seed_account(db_path: &Path) -> (String, String) {
    let store = bento_store::Store::open(db_path)
        .await
        .expect("open database");
    let range = "10.100.0.0/16"
        .parse::<bento_types::Ipv4Prefix>()
        .expect("parse private range");
    let user = store
        .register_user(USER_NAME, "tester@e2e.test", None, range)
        .await
        .expect("register user");
    // The store keeps only the hash, so the plaintext exists here and
    // nowhere else.
    let plaintext = format!("{}e2e-{}", bento_auth::TOKEN_PREFIX, std::process::id());
    store
        .create_token(user.id, bento_auth::hash_token(&plaintext), None)
        .await
        .expect("create token");
    store.close().await.expect("close database");
    (plaintext, user.subnet.to_string())
}

/// Builds the qcow2 that the image server hands out. It is real: the
/// overlay step runs `qemu-img create -b` against it and would reject a
/// file that is not an image.
fn build_image(dir: &Path, virtual_mib: u32) -> Vec<u8> {
    let path = dir.join("base.qcow2");
    let status = Command::new("qemu-img")
        .args(["create", "-f", "qcow2"])
        .arg(&path)
        .arg(format!("{virtual_mib}M"))
        .stdout(Stdio::null())
        .status()
        .expect("run qemu-img create");
    assert!(status.success(), "qemu-img create failed: {status}");
    let body = std::fs::read(&path).expect("read base image");
    std::fs::remove_file(&path).expect("remove base image");
    body
}

/// Writes the `nft` stub. It appends each ruleset it is given, so the
/// assertions can read what the control plane would have loaded.
fn write_stubs(bin: &Path) {
    // Routes need `CAP_NET_ADMIN` and would change the real routing table.
    write_stub(&bin.join("ip"), "#!/bin/sh\nexit 0\n");
    write_stub(&bin.join("sysctl"), "#!/bin/sh\nexit 0\n");
    // Reports that firewalld is not running, so the real one is not changed.
    write_stub(&bin.join("firewall-cmd"), "#!/bin/sh\nexit 252\n");
    write_stub(
        &bin.join("nft"),
        "#!/bin/sh\n\
         # Stands in for nft(8): records the ruleset and accepts it.\n\
         printf '===== ruleset =====\\n' >> \"$BENTO_E2E_NFT_LOG\"\n\
         cat >> \"$BENTO_E2E_NFT_LOG\"\n\
         exit 0\n",
    );
}

/// Writes one executable stub into the directory that leads `PATH`.
fn write_stub(path: &Path, script: &str) {
    let mut file = std::fs::File::create(path)
        .unwrap_or_else(|error| panic!("create stub {}: {error}", path.display()));
    file.write_all(script.as_bytes())
        .unwrap_or_else(|error| panic!("write stub {}: {error}", path.display()));
    drop(file);
    let mut permissions = std::fs::metadata(path)
        .unwrap_or_else(|error| panic!("stat stub {}: {error}", path.display()))
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    std::fs::set_permissions(path, permissions)
        .unwrap_or_else(|error| panic!("make stub {} executable: {error}", path.display()));
}

fn command(config: &Path, dir: &Path) -> Command {
    // CI points this at the packed static binary, so the suite drives the
    // file that ships and not a build of its own.
    let bentod =
        std::env::var_os("BENTO_E2E_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_bentod").into());
    let mut command = Command::new(bentod);
    command
        .arg("--config")
        .arg(config)
        // The stub directory comes first so `nft` resolves to the stub.
        // `qemu-img` and `xorriso` still resolve to the real binaries.
        .env(
            "PATH",
            format!(
                "{}:{}",
                dir.join("bin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("BENTO_E2E_NFT_LOG", dir.join("nft.log"))
        .env("RUST_LOG", "info");
    command
}

/// Runs a one-shot subcommand and returns its output. A failure here is
/// a test failure: these commands are part of what is under test.
fn run_to_completion(config: &Path, dir: &Path, args: &[&str]) -> String {
    let subcommand = args.join(" ");
    let output = command(config, dir)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("run bentod {subcommand}: {error}"));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "bentod {subcommand} failed with {}\n{combined}",
        output.status
    );
    combined
}

fn spawn_serve(config: &Path, dir: &Path) -> std::process::Child {
    let log = std::fs::File::create(dir.join("serve.log")).expect("create serve log");
    command(config, dir)
        .arg("serve")
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .expect("spawn bentod serve")
}

/// Reserves a loopback port by binding and releasing it. The control
/// plane has no way to report a port it chose itself, so the test picks
/// one.
fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback port");
    listener.local_addr().expect("read local address").port()
}

/// Names the libvirt network of a user subnet the way the control plane
/// does, through the same `bento_network` types.
fn network_name(subnet: &str) -> String {
    let plan = bento_network::Plan::new("10.100.0.0/16").expect("build the address plan");
    let prefix = subnet
        .parse::<bento_types::Ipv4Prefix>()
        .expect("parse the user subnet");
    let index = plan.index(prefix).expect("locate the subnet in the plan");
    bento_network::UserNetwork::new(plan, index)
        .expect("build the user network")
        .name
}

fn hex_digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The workspace pins rustls to the `ring` provider and builds it with no
/// default, so every process that makes an HTTPS client has to install one
/// first. `bentod` does it in `main`; the test client needs its own.
fn install_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
