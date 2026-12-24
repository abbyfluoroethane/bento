//! The end-to-end scenarios.
//!
//! Every test drives the shipped `bentod` binary over HTTP and then reads
//! back what reached the host: the domains and networks the control plane
//! defined, the nftables ruleset it applied, and the files it left in the
//! storage directory.
//!
//! All of them use the multi-threaded runtime. The fake libvirtd answers
//! on the test's own runtime, and the harness blocks a thread while it
//! waits for the daemon; on the single-threaded runtime the two deadlock.

use serde_json::json;

use crate::harness::{Bento, IMAGE_NAME, USER_NAME};

/// A throwaway key. `add_ssh_key` parses it, so it has to be real.
const PUBLIC_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIL3wJx6Q0Cs8Z6xUOD1sV0OJnZ8XkQ0k1J8pQzZ5nAaX tester@e2e";

#[tokio::test(flavor = "multi_thread")]
async fn an_instance_runs_through_its_whole_lifecycle() {
    let mut bento = Bento::start().await;

    // The token identifies the seeded account.
    let whoami = bento.get("/api/whoami").await.expect_status(200);
    assert_eq!(whoami.json()["user"]["name"], USER_NAME);
    assert_eq!(
        whoami.json()["operator"],
        true,
        "the account is an operator"
    );

    // `fetch-images` ran during setup, so the allowlisted image has a
    // current checksum.
    let images = bento.get("/api/images").await.expect_status(200);
    let image = images
        .json()
        .as_array()
        .and_then(|images| {
            images
                .iter()
                .find(|image| image["name"] == IMAGE_NAME)
                .cloned()
        })
        .unwrap_or_else(|| panic!("image {IMAGE_NAME} is missing: {}", images.body));
    let arches = image["arches"].as_array().expect("per-architecture rows");
    assert_eq!(arches.len(), 2, "{image}");
    let held: Vec<_> = arches
        .iter()
        .filter(|arch| !arch["holders"].as_array().unwrap().is_empty())
        .collect();
    assert_eq!(
        held.len(),
        1,
        "only this machine's architecture is fetched: {image}"
    );
    assert_eq!(held[0]["arch"], std::env::consts::ARCH);
    assert!(
        held[0]["holders"][0]["checksum"]
            .as_str()
            .unwrap_or_default()
            .starts_with("sha256-"),
        "image has no stored version: {image}"
    );

    // The owner's key rides into the guest through the seed ISO.
    bento
        .post("/api/ssh-keys", json!({ "public_key": PUBLIC_KEY }))
        .await
        .expect_status(201);

    // --- create ---------------------------------------------------------
    let created = bento
        .post(
            "/api/instances",
            json!({
                "name": "web",
                "image": IMAGE_NAME,
                "vcpu": 1,
                "memory_mib": 512,
                "disk_gib": 1,
            }),
        )
        .await
        .expect_status(201);
    let uuid = created.json()["uuid"]
        .as_str()
        .expect("created instance has a uuid")
        .to_string();
    let instance = bento.wait_for_state("web", "running").await;
    assert_eq!(instance["owner"], USER_NAME);
    assert!(
        instance["address"]
            .as_str()
            .unwrap_or_default()
            .starts_with(bento.user_subnet.trim_end_matches("0/24")),
        "instance address is outside the owner's subnet: {instance}"
    );

    // libvirt holds a domain that Bento defined, started, and left with
    // autostart off, because Bento restores state itself.
    let domain = bento
        .libvirtd
        .domain("web")
        .unwrap_or_else(|| panic!("no domain was defined: {:?}", bento.libvirtd.domain_names()));
    assert!(domain.running, "the domain was defined but never started");
    assert!(!domain.autostart, "autostart was left on");
    assert!(bento.libvirtd.saw("set-domain-autostart web 0"));
    assert!(
        domain.xml.contains("<memory unit='MiB'>512</memory>"),
        "domain XML does not carry the requested memory: {}",
        domain.xml
    );

    // The overlay disk and the seed ISO both landed.
    let files = bento.storage_files();
    assert!(
        files.iter().any(|name| name.ends_with(".qcow2")),
        "no overlay disk in the storage directory: {files:?}"
    );
    assert!(
        files.iter().any(|name| name.ends_with(".iso")),
        "no seed ISO in the storage directory: {files:?}"
    );

    // --- stop -----------------------------------------------------------
    // A lifecycle action is accepted, not completed, so the state comes
    // from the poller and not from the response.
    bento
        .post_empty(&format!("/api/instances/{uuid}/stop"))
        .await
        .expect_status(202);
    bento.wait_for_state("web", "stopped").await;
    assert!(bento.libvirtd.saw("shutdown-domain web"));
    assert!(
        !bento
            .libvirtd
            .domain("web")
            .expect("domain still defined")
            .running
    );

    // --- rename ---------------------------------------------------------
    // Renaming needs the instance stopped, which is why it
    // comes between the stop and the start.
    let renamed = bento
        .post(
            &format!("/api/instances/{uuid}/rename"),
            json!({ "new_name": "api" }),
        )
        .await
        .expect_status(200);
    assert_eq!(renamed.json()["uuid"], uuid, "rename must keep the UUID");
    assert_eq!(renamed.json()["name"], "api");

    // --- start again ----------------------------------------------------
    bento
        .post_empty(&format!("/api/instances/{uuid}/start"))
        .await
        .expect_status(202);
    bento.wait_for_state("api", "running").await;

    // --- delete ---------------------------------------------------------
    bento
        .delete(&format!("/api/instances/{uuid}"))
        .await
        .expect_status(204);
    let listed = bento.get("/api/instances").await.expect_status(200);
    assert_eq!(
        listed.json()["instances"]
            .as_array()
            .map(Vec::len)
            .unwrap_or_default(),
        0,
        "the deleted instance is still listed: {}",
        listed.body
    );
    assert!(
        bento.libvirtd.domain_names().is_empty(),
        "libvirt still holds {:?}",
        bento.libvirtd.domain_names()
    );
    assert!(
        bento.storage_files().is_empty(),
        "delete left files behind: {:?}",
        bento.storage_files()
    );

    // An orderly stop releases the controller lease.
    bento.shutdown();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_host_gets_a_network_and_a_firewall_for_every_user() {
    let bento = Bento::start().await;
    let subnet = bento.user_subnet.clone();

    // Startup defines and starts the user's libvirt network.
    let network = bento
        .libvirtd
        .network(&bento.user_network)
        .unwrap_or_else(|| {
            panic!(
                "no network {} for {USER_NAME}: {:?}",
                bento.user_network,
                bento.libvirtd.network_names()
            )
        });
    assert!(
        network.active,
        "the user network was defined but not started"
    );
    assert!(
        network.autostart,
        "the user network is not set to autostart"
    );

    // And loads one whole-table nftables ruleset.
    let ruleset = bento.nft_rulesets();
    assert!(
        ruleset.contains("table inet bento"),
        "no Bento table was applied: {ruleset}"
    );
    assert!(
        ruleset.contains(&subnet),
        "the ruleset does not mention the user subnet {subnet}: {ruleset}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_api_refuses_a_request_with_no_token() {
    let bento = Bento::start().await;
    let response = bento.get_anonymous("/api/instances").await;
    assert_eq!(response.status, 401, "body was {:?}", response.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_larger_than_the_host_is_refused() {
    let bento = Bento::start().await;

    // The ceiling is the host this suite runs on, so the request has to
    // be absurd rather than merely large for the assertion to hold on
    // every machine. A petabyte of RAM is safely absurd.
    let response = bento
        .post(
            "/api/instances",
            json!({
                "name": "huge",
                "image": IMAGE_NAME,
                "vcpu": 1,
                "memory_mib": 1_000_000_000_i64,
                "disk_gib": 1,
            }),
        )
        .await
        .expect_status(409);
    assert!(
        response.body.contains("the host has no room"),
        "the refusal does not name the reason: {}",
        response.body
    );
    // The per-limit JSON detail went with the quota it described.
    assert!(
        response.json()["quota"].is_null(),
        "the refusal still carries a quota detail: {}",
        response.body
    );
    assert!(
        bento.libvirtd.domain_names().is_empty(),
        "a refused create still reached libvirt: {:?}",
        bento.libvirtd.domain_names()
    );
}

/// Reads back what `qemu-img` says about a disk, backing chain included.
fn qemu_img_info(path: &std::path::Path) -> String {
    let output = std::process::Command::new("qemu-img")
        .arg("info")
        .arg(path)
        .output()
        .expect("run qemu-img info");
    assert!(
        output.status.success(),
        "qemu-img info {} failed: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_overlay_is_backed_by_the_fetched_image() {
    let mut bento = Bento::start().await;
    let images = bento.get("/api/images").await.expect_status(200);
    let checksum = images.json()[0]["arches"]
        .as_array()
        .and_then(|arches| {
            arches
                .iter()
                .find(|arch| arch["arch"] == std::env::consts::ARCH)
        })
        .and_then(|arch| arch["holders"][0]["checksum"].as_str())
        .expect("fetched image")
        .to_owned();
    let backing = bento.image_path(&checksum);
    assert!(backing.is_file(), "no disk at {}", backing.display());

    bento
        .post(
            "/api/instances",
            json!({
                "name": "web",
                "image": IMAGE_NAME,
                "vcpu": 1,
                "memory_mib": 512,
                "disk_gib": 1,
            }),
        )
        .await
        .expect_status(201);
    bento.wait_for_state("web", "running").await;

    let overlay = bento
        .storage_files()
        .into_iter()
        .find(|name| name.ends_with(".qcow2"))
        .unwrap_or_else(|| panic!("no overlay disk: {:?}", bento.storage_files()));
    let info = qemu_img_info(&bento.storage_dir().join(overlay));
    assert!(
        info.contains(&backing.display().to_string()),
        "the overlay is not backed by the fetched image ({}): {info}",
        backing.display()
    );

    // An orderly SIGTERM stop releases the controller lease.
    bento.shutdown();
}

#[tokio::test(flavor = "multi_thread")]
async fn reconcile_finds_nothing_to_report() {
    let mut bento = Bento::start().await;
    bento
        .post(
            "/api/instances",
            json!({
                "name": "web",
                "image": IMAGE_NAME,
                "vcpu": 1,
                "memory_mib": 512,
                "disk_gib": 1,
            }),
        )
        .await
        .expect_status(201);
    bento.wait_for_state("web", "running").await;

    // The database and libvirt agree, so the operator command reports no
    // disagreement. It runs after shutdown so that it, not the
    // control plane, holds the database.
    bento.shutdown();
    let report = bento.run_subcommand(&["reconcile"]);
    assert!(
        !report.to_lowercase().contains("missing"),
        "reconcile reported a disagreement:\n{report}"
    );
}

/// A guest page is on the same site as the dashboard, so a frame of the
/// dashboard in it would carry the person's session.
#[tokio::test(flavor = "multi_thread")]
async fn the_control_plane_cannot_be_framed() {
    let mut bento = Bento::start().await;
    for path in [
        "/",
        "/settings/account",
        "/login",
        "/api/whoami",
        // Where a person lets an app act as them.
        "/authorize-app",
        "/oauth/authorize",
    ] {
        let answer = bento.get_anonymous(path).await;
        assert_eq!(answer.headers["x-frame-options"], "DENY", "{path}");
        assert_eq!(
            answer.headers["content-security-policy"], "frame-ancestors 'none'",
            "{path}"
        );
    }
    bento.shutdown();
}

/// The connector on the shipped binary: a client finds its way to the
/// authorization server, and nothing but a token of that server opens `/mcp`.
#[tokio::test(flavor = "multi_thread")]
async fn the_mcp_endpoint_wants_a_token_of_its_own() {
    let mut bento = Bento::start().await;
    let metadata = bento
        .get_anonymous("/.well-known/oauth-protected-resource/mcp")
        .await
        .expect_status(200)
        .json();
    assert_eq!(metadata["resource"], "https://e2e.test/mcp");
    let refused = bento
        .post_anonymous("/mcp", json!({}))
        .await
        .expect_status(401);
    assert!(
        refused.headers["www-authenticate"]
            .to_str()
            .unwrap()
            .contains("oauth-protected-resource/mcp")
    );
    // An API token of the same user is not one.
    bento.post("/mcp", json!({})).await.expect_status(401);

    // The API gives a create the configured image and sizes.
    let created = bento
        .post("/api/instances", json!({ "name": "web" }))
        .await
        .expect_status(201)
        .json();
    assert_eq!(created["image"], IMAGE_NAME);
    assert_eq!(
        (
            &created["vcpu"],
            &created["memory_mib"],
            &created["disk_gib"]
        ),
        (&json!(1), &json!(512), &json!(1))
    );
    assert_eq!(created["http_port"], 80);
    bento.shutdown();
}
