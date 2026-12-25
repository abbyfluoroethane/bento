//! Runs the real `bentod` as a fleet of two machines, each in its own network
//! namespace, with real routes, nftables, and disks. Only libvirt and the
//! guests are simulated. `make e2e` runs it; it needs no privileges, because
//! it is root only in its own user namespace.

mod libvirtd;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use libvirtd::Libvirtd;
use reqwest::Method;
use russh::keys::{HashAlg, PrivateKey, PublicKey};
use russh::server::{self, Auth, Msg, Server as _};
use russh::{Channel, ChannelId};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Runs a shell command and returns what it printed.
pub fn sh(command: &str) -> String {
    let output = Command::new("sh").args(["-c", command]).output().unwrap();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{command}: {errors}");
    String::from_utf8(output.stdout).unwrap()
}

/// Waits until something is true.
async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    let started = Instant::now();
    while !check().await {
        assert!(started.elapsed() < Duration::from_secs(45), "still waiting: {what}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A process that ends with the test.
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Machine {
    directory: PathBuf,
    libvirt: Libvirtd,
}

impl Machine {
    /// Starts a service of this machine. `enter` puts it in a namespace.
    fn bentod(&self, enter: &str, command: &str) -> Process {
        let program = std::env::var("BENTO_E2E_BIN");
        let program = program.unwrap_or_else(|_| env!("CARGO_BIN_EXE_bentod").to_owned());
        let config = self.directory.join("bento.toml");
        let line = format!("exec {enter} {program} --config {} {command}", config.display());
        let mut child = Command::new("sh");
        child.args(["-c", &line]).env("BENTO_MACHINE_ID_FILE", self.directory.join("machine-id"));
        Process(child.stdin(Stdio::null()).spawn().unwrap())
    }

    fn files(&self) -> usize {
        std::fs::read_dir(self.directory.join("disks")).unwrap().count()
    }
}

struct Fleet {
    root: PathBuf,
    one: Machine,
    two: Machine,
    /// Puts a command into the namespace of the second machine.
    enter: String,
    http: reqwest::Client,
    key: String,
    services: Vec<Process>,
    _namespace: Process,
}

impl Fleet {
    async fn start() -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        assert!(
            sh("id -u").trim() == "0" && !sh("ip -br link").contains("UP "),
            "run this with `make e2e`: it changes the network of its namespace"
        );
        let root = tempfile::tempdir().unwrap().keep();
        sh("ip link set lo up");
        let namespace =
            Process(Command::new("unshare").args(["-n", "sleep", "1000"]).spawn().unwrap());
        let pid = namespace.0.id();
        let enter = format!("nsenter -t {pid} -n");
        eventually("the namespace", async || {
            sh(&format!("readlink /proc/{pid}/ns/net")) != sh("readlink /proc/self/ns/net")
        })
        .await;
        sh(&format!("ip link add lan type veth peer name lan netns {pid}"));
        sh("ip addr add 192.168.50.10/24 dev lan && ip link set lan up");
        sh(&format!("{enter} ip addr add 192.168.50.11/24 dev lan"));
        sh(&format!("{enter} ip link set lan up && {enter} ip link set lo up"));

        sh(&format!("qemu-img create -q -f qcow2 {}/base.qcow2 1G", root.display()));
        let image = std::fs::read(root.join("base.qcow2")).unwrap();
        let serve = axum::Router::new().route("/base.qcow2", axum::routing::get(async || image));
        let listener = tokio::net::TcpListener::bind("192.168.50.10:80").await.unwrap();
        tokio::spawn(async { axum::serve(listener, serve).await.unwrap() });

        let machine = |name: &str, id: char, address: &str, enter: &str, more: &str| {
            let directory = root.join(name);
            std::fs::create_dir(&directory).unwrap();
            std::fs::write(directory.join("machine-id"), id.to_string().repeat(32)).unwrap();
            let config = format!(
                "base_domain = 'bento.test'\noperators = ['ada']\nmax_vcpu = 4\n\
                 libvirt_uri = 'qemu+unix:///system?socket={0}/libvirt'\n\
                 db_path = '{0}/bento.db'\nkey_dir = '{0}/keys'\n\
                 image_dir = '{0}/images'\nstorage_dir = '{0}/disks'\n\
                 [defaults]\nmemory_mib = 64\ndisk_gib = 2\n\
                 [listen]\nssh = '127.0.0.1:2222'\nproxy_port_min = 3000\nproxy_port_max = 3009\n\
                 [runner]\nlisten = '{address}:10443'\nfence_db = '{0}/runner.db'\n{more}",
                directory.display()
            );
            std::fs::write(directory.join("bento.toml"), config).unwrap();
            Machine { libvirt: Libvirtd::start(&directory.join("libvirt"), enter), directory }
        };
        let two = machine("two", 'b', "192.168.50.11", &enter, "");
        let arch = std::env::consts::ARCH;
        let one = machine(
            "one",
            'a',
            "192.168.50.10",
            "",
            &format!(
                "[[runners]]\nname = 'one'\nendpoint = 'http://192.168.50.10:10443'\n\
                 [[runners]]\nname = 'two'\nendpoint = 'http://192.168.50.11:10443'\n\
                 [[images]]\nname = 'base'\n[[images.sources]]\narch = '{arch}'\n\
                 url = 'http://192.168.50.10/base.qcow2'\n"
            ),
        );
        sh(&format!("chmod -R o+x {}", root.display()));

        let mut fleet = Self {
            services: vec![two.bentod(&enter, "runner")],
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            key: String::new(),
            _namespace: namespace,
            root,
            one,
            two,
            enter,
        };
        fleet.serve().await;
        fleet
    }

    /// Starts the controller, and learns the key its own processes use.
    async fn serve(&mut self) {
        self.services.push(self.one.bentod("", "serve"));
        let http = self.http.clone();
        eventually("the control plane", async || {
            http.get("http://127.0.0.1:10080/access/x").send().await.is_ok()
        })
        .await;
        let frontend = self.frontend_key().to_bytes().unwrap();
        let secret: String = frontend.iter().map(|byte| format!("{byte:02x}")).collect();
        let digest = Sha256::digest(format!("bento-internal:{secret}"));
        self.key = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    }

    fn frontend_key(&self) -> PrivateKey {
        let path = self.one.directory.join("keys/frontend_ed25519_key");
        russh::keys::load_secret_key(path, None).unwrap()
    }

    fn command(&self, line: &str) -> String {
        let program = std::env::var("BENTO_E2E_BIN");
        let program = program.unwrap_or_else(|_| env!("CARGO_BIN_EXE_bentod").to_owned());
        let directory = self.one.directory.display();
        sh(&format!(
            "BENTO_MACHINE_ID_FILE={directory}/machine-id {program} --config {directory}/bento.toml {line}"
        ))
    }

    async fn call(&self, user: i64, method: Method, path: &str, body: Value) -> (u16, Value) {
        let mut request = self
            .http
            .request(method, format!("http://127.0.0.1:10080{path}"))
            .header("x-bento-internal", &self.key)
            .header("x-bento-user", user);
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn ok(&self, user: i64, method: Method, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(user, method, path, body).await;
        assert!(status < 300, "{path}: {status} {answer}");
        answer
    }

    async fn vm(&self, name: &str) -> Value {
        let all = self.ok(1, Method::GET, "/api/instances", Value::Null).await;
        let vms = all["instances"].as_array().unwrap();
        vms.iter().find(|vm| vm["name"] == name).cloned().unwrap_or(Value::Null)
    }

    /// The newest controller that the runner obeyed.
    fn epoch(&self) -> i64 {
        std::fs::read_to_string(self.two.directory.join("runner.epoch")).unwrap().parse().unwrap()
    }

    /// Asks the runner directly, as the controller does.
    async fn rpc(&self, epoch: i64, op: Value) -> (u16, String) {
        let body = json!({ "protocol": 5, "machine_id": null, "epoch": epoch, "op": op });
        let request = self.http.post("http://192.168.50.11:10443/rpc").json(&body);
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    }

    /// Posts to a VM of the first user, by name.
    async fn act(&self, name: &str, action: &str, body: Value) -> (u16, Value) {
        let id = self.vm(name).await["uuid"].as_str().unwrap().to_owned();
        self.call(1, Method::POST, &format!("/api/instances/{id}/{action}"), body).await
    }
}

fn add_users(fleet: &Fleet) {
    let database = rusqlite::Connection::open(fleet.one.directory.join("bento.db")).unwrap();
    let add = "INSERT INTO users (id, name, email, subnet, created_at) VALUES (?, ?, '', ?, '2026-01-01T00:00:00Z')";
    for (id, name, subnet) in [(1, "ada", "10.100.0.0/24"), (2, "bob", "10.100.1.0/24")] {
        database.execute(add, rusqlite::params![id, name, subnet]).unwrap();
    }
}

/// One story, because each step needs the state the last one left.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs its own namespace: make e2e"]
async fn a_fleet_from_first_start_to_last_delete() {
    let mut fleet = Fleet::start().await;
    add_users(&fleet);

    // Every machine reports, and gets the image and half of the addresses.
    eventually("both machines", async || fleet.command("status").matches(" ready").count() == 2)
        .await;
    eventually("the images", async || fleet.command("images").contains("two sha256-")).await;
    fleet.command("slots set-prefix 25");
    fleet.command("slots give 1 two");

    creates_spread_over_the_machines(&fleet).await;
    the_firewall_separates_people(&fleet).await;
    a_failed_create_leaves_nothing(&fleet).await;
    a_size_changes_now_or_at_the_restart(&fleet).await;
    a_copy_gets_its_own_identity(&fleet).await;
    a_removal_waits_for_the_build(&fleet).await;
    access_follows_the_shares(&fleet).await;
    people_reach_a_vm(&mut fleet).await;
    a_reboot_brings_back_what_should_run(&mut fleet).await;

    for name in ["a", "b", "c"] {
        let id = fleet.vm(name).await["uuid"].as_str().unwrap().to_owned();
        fleet.ok(1, Method::DELETE, &format!("/api/instances/{id}"), Value::Null).await;
    }
    assert_eq!(fleet.one.files() + fleet.two.files(), 0);
    assert!(fleet.one.libvirt.state.lock().unwrap().domains.is_empty());
    std::fs::remove_dir_all(&fleet.root).unwrap();
}

async fn creates_spread_over_the_machines(fleet: &Fleet) {
    let a = fleet.ok(1, Method::POST, "/api/instances", json!({ "name": "a" })).await;
    let b = fleet.ok(1, Method::POST, "/api/instances", json!({ "name": "b" })).await;
    assert_eq!((&a["state"], &a["address"]), (&json!("running"), &json!("10.100.0.2")));
    assert_eq!((&b["node"], &b["address"]), (&json!("two"), &json!("10.100.0.129")));
    assert!(fleet.one.libvirt.domain("a").unwrap().running);
    assert!(fleet.two.libvirt.domain("b").unwrap().running);

    // Each machine routes to the other's half and keeps its own bridge.
    assert!(sh("ip route").contains("10.100.0.128/25 via 192.168.50.11"));
    let there = sh(&format!("{} ip route", fleet.enter));
    assert!(there.contains("10.100.0.0/25 via 192.168.50.10"), "{there}");
    assert!(there.contains("10.100.0.0/24 dev bento0"), "{there}");
    assert!(sh(&format!("{} nft list table inet bento", fleet.enter)).contains("masquerade"));

    for (body, status) in [
        (json!({ "name": "a" }), 409),
        (json!({ "name": "www" }), 400),
        (json!({ "name": "Bad" }), 400),
        (json!({ "name": "x", "vcpu": 5 }), 400),
        (json!({ "name": "x", "image": "nope" }), 400),
        (json!({ "name": "x", "memory_mib": 1_u64 << 40 }), 409),
        (json!({ "name": "x", "typo": 1 }), 400),
    ] {
        let (got, answer) = fleet.call(1, Method::POST, "/api/instances", body.clone()).await;
        assert_eq!(got, status, "{body}: {answer}");
        assert!(answer["error"].is_string());
    }
}

/// Puts guests on the real bridges and lets them ping.
async fn the_firewall_separates_people(fleet: &Fleet) {
    let bobs = fleet.ok(2, Method::POST, "/api/instances", json!({ "name": "bobs" })).await;
    let guest = |link: &str, enter: &str, bridge: &str, address: &str| {
        let process = Command::new("unshare").args(["-n", "sleep", "100"]).spawn().unwrap();
        let pid = process.id();
        sh(&format!(
            "until [ $(readlink /proc/{pid}/ns/net) != $(readlink /proc/self/ns/net) ]; do sleep 0.05; done
             set -e
             {enter} ip link add {link} type veth peer name eth0
             {enter} ip link set eth0 netns {pid}
             {enter} ip link set {link} master {bridge} up
             nsenter -t {pid} -n ip addr add {address}/24 dev eth0
             nsenter -t {pid} -n ip link set eth0 up"
        ));
        (Process(process), format!("nsenter -t {pid} -n"))
    };
    let (_a, a) = guest("ga", "", "bento0", "10.100.0.2");
    let (_b, _) = guest("gb", &fleet.enter, "bento0", "10.100.0.129");
    let (_c, bob) = guest("gc", "", "bento1", "10.100.1.2");
    sh(&format!("{a} ip route add default via 10.100.0.1"));
    sh(&format!("{bob} ip route add default via 10.100.1.1"));
    let reaches = |from: &str, to: &str| {
        sh(&format!("{from} ping -c1 -W1 {to} >/dev/null 2>&1 && echo yes || echo no")) == "yes\n"
    };
    assert!(reaches(&a, "10.100.0.129"), "a user reaches their own VM on the other machine");
    assert!(
        !reaches(&bob, "10.100.0.129"),
        "a user reached someone else's VM on the other machine"
    );
    assert!(reaches(&bob, "10.100.1.1"), "a VM did not reach its gateway");
    assert!(!reaches(&bob, "10.100.0.2"), "a user reached someone else's VM on this machine");
    assert!(!reaches(&a, "192.168.50.11"), "a VM reached a runner");
    // This address belongs to the slot of the other machine.
    sh(&format!("{a} ip addr add 10.100.0.200/32 dev eth0"));
    assert!(!reaches(&a, "-I 10.100.0.200 10.100.0.129"), "a VM used an address it was not given");

    let path = format!("/api/instances/{}", bobs["uuid"].as_str().unwrap());
    fleet.ok(2, Method::DELETE, &path, Value::Null).await;
}

async fn a_failed_create_leaves_nothing(fleet: &Fleet) {
    for machine in [&fleet.one, &fleet.two] {
        machine.libvirt.fail(libvirtd::START, "no memory");
    }
    let files = fleet.one.files() + fleet.two.files();
    let (status, answer) =
        fleet.call(1, Method::POST, "/api/instances", json!({ "name": "x" })).await;
    assert!(status == 500 && answer["error"].as_str().unwrap().contains("no memory"), "{answer}");
    assert_eq!(fleet.one.files() + fleet.two.files(), files);
    assert_eq!(fleet.vm("x").await, Value::Null);
    for machine in [&fleet.one, &fleet.two] {
        machine.libvirt.state.lock().unwrap().fail.clear();
    }
}

async fn a_size_changes_now_or_at_the_restart(fleet: &Fleet) {
    let vcpu = |name| {
        let xml = fleet.two.libvirt.domain(name).unwrap().xml;
        xml.split("'static'>").nth(1).unwrap()[..1].to_owned()
    };
    let (_, vm) = fleet.act("b", "resize", json!({ "vcpu": 3 })).await;
    assert_eq!((&vm["hardware"], &*vcpu("b")), (&json!("restart-pending"), "3"));
    fleet.act("b", "restart", Value::Null).await;
    assert_eq!(fleet.vm("b").await["hardware"], "current");

    assert_eq!(fleet.act("b", "resize", json!({ "disk_gib": 3 })).await.0, 409);
    assert_eq!(fleet.act("b", "resize", json!({ "disk_gib": 1 })).await.0, 400);
    let (_, vm) = fleet.act("b", "resize", json!({ "disk_gib": 3, "restart": true })).await;
    assert_eq!((&vm["disk_gib"], &vm["state"]), (&json!(3), &json!("running")));
    let id = vm["uuid"].as_str().unwrap();
    let disk = fleet.two.directory.join(format!("disks/{id}.qcow2"));
    assert!(sh(&format!("qemu-img info {}", disk.display())).contains("3 GiB"));

    // When the change and the start after it both fail, nobody may think that
    // the VM still runs.
    fleet.two.libvirt.fail(libvirtd::DEFINE, "bad size");
    fleet.two.libvirt.fail(libvirtd::START, "no memory");
    let (_, answer) = fleet.act("b", "resize", json!({ "vcpu": 2, "restart": true })).await;
    let said = answer["error"].as_str().unwrap();
    for part in ["bad size", "may be down", "no memory"] {
        assert!(said.contains(part), "{said}");
    }
    let vm = fleet.vm("b").await;
    assert_eq!((&vm["vcpu"], &vm["state"]), (&json!(3), &json!("stopped")));
    assert_eq!(fleet.act("b", "start", Value::Null).await.0, 202);

    // A rename needs no stop, and libvirt does not notice.
    assert_eq!(fleet.act("b", "rename", json!({ "new_name": "bb" })).await.0, 200);
    assert_eq!(fleet.act("bb", "rename", json!({ "new_name": "b" })).await.0, 200);
}

async fn a_copy_gets_its_own_identity(fleet: &Fleet) {
    assert_eq!(fleet.act("b", "copy", json!({ "name": "c" })).await.0, 409);
    assert_eq!(fleet.act("b", "stop", Value::Null).await.1["result"], "graceful");
    let (status, copy) = fleet.act("b", "copy", json!({ "name": "c" })).await;
    assert_eq!((status, &copy["node"]), (201, &json!("two")), "{copy}");
    let source = fleet.vm("b").await;
    assert_ne!(copy["mac"], source["mac"]);
    assert_ne!(copy["address"], source["address"]);
    assert_eq!(copy["base_checksum"], source["base_checksum"]);
}

/// A controller that stops waiting for a build asks for its removal, and that
/// request can arrive while the build still runs.
async fn a_removal_waits_for_the_build(fleet: &Fleet) {
    let disturb = |by| fleet.two.libvirt.state.lock().unwrap().slow.insert(libvirtd::DEFINE, by);
    disturb(Duration::from_secs(2));
    let files = fleet.two.files();
    let create = fleet.act("b", "copy", json!({ "name": "slow" }));
    let remove = async {
        eventually("the build", async || fleet.two.files() == files + 2).await;
        let id = fleet.vm("slow").await["uuid"].clone();
        fleet.rpc(fleet.epoch(), json!({ "op": "delete", "id": id })).await
    };
    let ((created, _), (removed, _)) = tokio::join!(create, remove);
    disturb(Duration::ZERO);
    assert_eq!((created, removed), (201, 200));
    assert!(fleet.two.libvirt.domain("slow").is_none(), "the build outlived its removal");
    assert_eq!(fleet.two.files(), files);
    let path = format!("/api/instances/{}", fleet.vm("slow").await["uuid"].as_str().unwrap());
    fleet.ok(1, Method::DELETE, &path, Value::Null).await;
}

async fn access_follows_the_shares(fleet: &Fleet) {
    let a = format!("/api/instances/{}", fleet.vm("a").await["uuid"].as_str().unwrap());
    let as_bob = async |method, path: String| fleet.call(2, method, &path, Value::Null).await.0;
    assert_eq!(as_bob(Method::GET, a.clone()).await, 404);
    let share = json!({ "user": "bob", "level": "connect" });
    fleet.ok(1, Method::POST, &format!("{a}/shares"), share).await;
    assert_eq!(as_bob(Method::GET, a.clone()).await, 200);
    assert_eq!(as_bob(Method::POST, format!("{a}/stop")).await, 403);
    assert_eq!(as_bob(Method::DELETE, a.clone()).await, 403);
    assert_eq!(as_bob(Method::GET, "/api/users".into()).await, 403);
    fleet.ok(1, Method::DELETE, &format!("{a}/shares/bob"), Value::Null).await;
    assert_eq!(as_bob(Method::GET, a.clone()).await, 404);

    // Another website cannot use a browser's session to change something.
    let forged = fleet
        .http
        .post(format!("http://127.0.0.1:10080{a}/stop"))
        .header("origin", "https://evil.example")
        .header("cookie", "bento_session=x");
    assert_eq!(forged.send().await.unwrap().status(), 403);
}

/// Pretends to be the guest at `a`, and visits it over SSH and HTTP.
async fn people_reach_a_vm(fleet: &mut Fleet) {
    fleet.services.push(fleet.one.bentod("", "sshd"));
    fleet.services.push(fleet.one.bentod("", "proxy"));
    sh("ip addr add 10.100.0.2/32 dev lo");
    let known = fleet.frontend_key().public_key().clone();
    let ssh = tokio::net::TcpListener::bind("10.100.0.2:22").await.unwrap();
    tokio::spawn(async move {
        let key = PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let config = server::Config { keys: vec![key], ..server::Config::default() };
        Guest(known).run_on_socket(Arc::new(config), &ssh).await.unwrap();
    });
    let web = tokio::net::TcpListener::bind("10.100.0.2:8000").await.unwrap();
    let echo = async |headers: axum::http::HeaderMap| format!("{headers:?}");
    let site = axum::Router::new().fallback(echo);
    tokio::spawn(async { axum::serve(web, site).await.unwrap() });

    // A key nobody registered gets a link, and one that is registered works.
    let key = fleet.root.join("ada");
    sh(&format!("ssh-keygen -q -t ed25519 -N '' -f {}", key.display()));
    let ssh = |target: &str, command: &str| {
        format!(
            "ssh -F none -p 2222 -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no \
             -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR {target}@127.0.0.1 {command}",
            key.display()
        )
    };
    let try_ssh = |command: String| sh(&format!("timeout 2 {command} 2>&1 || true"));
    eventually("a link", async || try_ssh(ssh("x", "whoami")).contains("https://bento.test/link/"))
        .await;
    let public = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    fleet.ok(1, Method::POST, "/api/ssh-keys", json!({ "public_key": public })).await;
    assert!(sh(&ssh("x", "whoami")).contains("ada"));
    let list = sh(&ssh("x", "ls"));
    assert!(list.contains("10.100.0.2 ") && list.contains("stopped"), "{list}");
    assert_eq!(sh(&ssh("a", "'echo hello'")), "guest ran: echo hello");
    assert!(try_ssh(format!("{}; echo code $?", ssh("a", "exit"))).ends_with("code 7\n"));

    let visit = async |port: u16| {
        let request = fleet.http.get(format!("http://127.0.0.1:{port}/"));
        let request =
            request.header("host", "a.bento.test").header("cookie", "mine=1; bento_session=x");
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    };
    eventually("the proxy", async || {
        tokio::net::TcpStream::connect("127.0.0.1:3009").await.is_ok()
    })
    .await;
    assert_eq!(visit(10443).await.0, 404);
    assert_eq!(fleet.act("a", "port", json!({ "port": 8000 })).await.0, 200);
    fleet.act("a", "visibility", json!({ "visibility": "private" })).await;
    assert_eq!(visit(10443).await.0, 302);
    fleet.act("a", "visibility", json!({ "visibility": "public" })).await;
    let (status, seen) = visit(10443).await;
    assert!(status == 200 && seen.contains("mine=1") && !seen.contains("bento_session"), "{seen}");
    assert_eq!(visit(3000).await.0, 302);
}

/// A request can wait behind a long build. A controller that was replaced
/// meanwhile must not get its turn.
async fn a_replaced_controller_loses_its_place_in_the_queue(fleet: &Fleet) {
    let c = fleet.vm("c").await["uuid"].clone();
    let slow = |by| fleet.two.libvirt.state.lock().unwrap().slow.insert(libvirtd::REBOOT, by);
    slow(Duration::from_secs(2));
    let epoch = fleet.epoch();
    let first = fleet.rpc(epoch, json!({ "op": "reboot", "id": c }));
    let queued = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        fleet.rpc(epoch, json!({ "op": "delete", "id": c })).await
    };
    let successor = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        fleet.rpc(epoch + 1, json!({ "op": "status" })).await
    };
    let ((first, _), (queued, said), (successor, _)) = tokio::join!(first, queued, successor);
    slow(Duration::ZERO);
    assert_eq!((first, successor), (200, 200));
    assert!(queued == 500 && said.contains("newer controller"), "{queued} {said}");
    assert!(fleet.two.libvirt.domain("c").unwrap().running);
}

async fn a_reboot_brings_back_what_should_run(fleet: &mut Fleet) {
    a_replaced_controller_loses_its_place_in_the_queue(fleet).await;
    // `b` was stopped by its owner, `c` runs.
    fleet.services.clear();
    fleet.two.libvirt.power_loss();
    fleet.services.push(fleet.two.bentod(&fleet.enter, "runner"));
    fleet.serve().await;
    eventually("c to run again", async || fleet.two.libvirt.domain("c").unwrap().running).await;
    eventually("the state of c", async || fleet.vm("c").await["state"] == "running").await;
    assert!(!fleet.two.libvirt.domain("b").unwrap().running);
    assert!(fleet.one.libvirt.domain("a").unwrap().running);

    // The controller took over from one that did not say goodbye. The runner
    // now refuses the epoch that one had.
    let (_, said) = fleet.rpc(1, json!({ "op": "status" })).await;
    assert!(said.contains("newer controller"), "{said}");
}

/// The SSH server of a guest. It says what it was asked to run.
struct Guest(PublicKey);
impl server::Server for Guest {
    type Handler = GuestLogin;
    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> GuestLogin {
        GuestLogin(self.0.fingerprint(HashAlg::Sha256).to_string())
    }
}
struct GuestLogin(String);
impl server::Handler for GuestLogin {
    type Error = russh::Error;
    async fn auth_publickey(&mut self, user: &str, key: &PublicKey) -> Result<Auth, Self::Error> {
        let known = user == "bento" && key.fingerprint(HashAlg::Sha256).to_string() == self.0;
        Ok(if known { Auth::Accept } else { Auth::reject() })
    }
    async fn channel_open_session(
        &mut self,
        _: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }
    async fn exec_request(
        &mut self,
        channel: ChannelId,
        command: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        let command = String::from_utf8_lossy(command);
        session.data(channel, format!("guest ran: {command}").into_bytes())?;
        session.exit_status_request(channel, if command == "exit" { 7 } else { 0 })?;
        session.eof(channel)?;
        session.close(channel)
    }
}

/// Serves the API of a simulated fleet for work on the dashboard:
/// `make dev-server`, and then `make dashboard-dev`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs until it is stopped: make dev-server"]
async fn dev_server() {
    let Ok(socket) = std::env::var("BENTO_DEV_SOCKET") else { return };
    let fleet = Fleet::start().await;
    add_users(&fleet);
    eventually("the images", async || fleet.command("images").contains("sha256-")).await;
    for name in ["web", "database"] {
        fleet.ok(1, Method::POST, "/api/instances", json!({ "name": name })).await;
    }
    // Everyone who asks is the first user.
    let (http, key) = (fleet.http.clone(), fleet.key.clone());
    let forward = async move |request: axum::extract::Request| {
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        let mut forwarded = http
            .request(parts.method, format!("http://127.0.0.1:10080{}", parts.uri))
            .header("x-bento-internal", &key)
            .header("x-bento-user", 1)
            .body(body);
        if let Some(kind) = parts.headers.get("content-type") {
            forwarded = forwarded.header("content-type", kind);
        }
        let response = forwarded.send().await.unwrap();
        let mut answer = axum::http::Response::builder().status(response.status());
        for (name, value) in response.headers() {
            answer = answer.header(name, value);
        }
        answer.body(axum::body::Body::from(response.bytes().await.unwrap())).unwrap()
    };
    let _ = std::fs::remove_file(Path::new(&socket));
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    println!("the simulated fleet answers at {socket}");
    axum::serve(listener, axum::Router::new().fallback(forward)).await.unwrap();
}
