//! A controller and a runner of different architectures.
//!
//! The controller runs on this machine's architecture, the runner reports
//! the other one through its fake libvirtd. Both are real `bentod`
//! processes with their own directories and databases.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::harness::{Bento, IMAGE_NAME, RUNNER_ONLY_IMAGE};

const TIMEOUT: Duration = Duration::from_secs(120);

/// The checksum a machine of `arch` holds for `image`, as `/api/images`
/// reports it.
fn held_checksum(images: &Value, image: &str, arch: &str) -> Option<String> {
    images
        .as_array()?
        .iter()
        .find(|entry| entry["name"] == image)?["arches"]
        .as_array()?
        .iter()
        .find(|entry| entry["arch"] == arch)?["holders"]
        .as_array()?
        .first()?["checksum"]
        .as_str()
        .map(str::to_owned)
}

/// Waits until the controller has recorded what the runner fetched.
async fn wait_for_runner_image(bento: &Bento, image: &str, arch: &str) -> Value {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let images = bento.get("/api/images").await.expect_status(200).json();
        if held_checksum(&images, image, arch).is_some() {
            return images;
        }
        assert!(
            Instant::now() < deadline,
            "no machine reported a {arch} version of {image}: {images}\n{}\n{}",
            bento.log(),
            bento.runner.as_ref().map(|r| r.log()).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn create(name: &str, image: &str, arch: Option<&str>) -> Value {
    let mut body = json!({
        "name": name,
        "image": image,
        "vcpu": 1,
        "memory_mib": 512,
        "disk_gib": 1,
    });
    if let Some(arch) = arch {
        body["arch"] = json!(arch);
    }
    body
}

/// Waits until both machines pass every placement check but room, by asking
/// for more memory than any machine has; the refusal names each machine's
/// reason.
async fn wait_until_both_can_take_instances(bento: &Bento) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let response = bento
            .post("/api/instances", create_sized("probe", 1_000_000_000))
            .await;
        if response.body.matches("MiB left").count() >= 2 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "machines never became placeable: {}\n{}\n{}",
            response.body,
            bento.log(),
            bento.runner.as_ref().map(|r| r.log()).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn create_sized(name: &str, memory_mib: u64) -> Value {
    let mut body = create(name, IMAGE_NAME, None);
    body["memory_mib"] = json!(memory_mib);
    body
}

/// Creates until a placement succeeds. The runner owns no slot until the
/// controller's next poll has applied it, so the first tries are refused.
async fn create_when_placeable(bento: &Bento, body: Value) -> Value {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let response = bento.post("/api/instances", body.clone()).await;
        if response.status == 201 {
            return response.json();
        }
        assert!(
            response.status == 409 && Instant::now() < deadline,
            "create was refused with {}: {}\n{}\n{}",
            response.status,
            response.body,
            bento.log(),
            bento.runner.as_ref().map(|r| r.log()).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_machine_fetches_its_own_architecture_and_hosts_its_own_instances() {
    let bento = Bento::start_mixed().await;
    let (controller_arch, runner_arch) = Bento::arches();
    let (controller_arch, runner_arch) = (controller_arch.to_string(), runner_arch.to_string());
    let runner = bento.runner.as_ref().expect("a mixed deployment");

    // --- images -----------------------------------------------------------
    wait_for_runner_image(&bento, IMAGE_NAME, &runner_arch).await;
    let images = wait_for_runner_image(&bento, RUNNER_ONLY_IMAGE, &runner_arch).await;
    let controller_sum = held_checksum(&images, IMAGE_NAME, &controller_arch)
        .unwrap_or_else(|| panic!("the controller holds no version: {images}"));
    let runner_sum = held_checksum(&images, IMAGE_NAME, &runner_arch).unwrap();
    assert_ne!(controller_sum, runner_sum, "the sources differ by arch");
    let debian = images
        .as_array()
        .unwrap()
        .iter()
        .find(|image| image["name"] == IMAGE_NAME)
        .unwrap();
    for arch in debian["arches"].as_array().unwrap() {
        assert_eq!(arch["holders"].as_array().unwrap().len(), 1, "{images}");
    }

    // The runner holds its own sources and nothing else; so does the
    // controller. No machine downloaded a foreign architecture.
    let file = |sum: &str| format!("{sum}.qcow2");
    let mut runner_files = vec![
        file(&runner_sum),
        file(&held_checksum(&images, RUNNER_ONLY_IMAGE, &runner_arch).unwrap()),
    ];
    runner_files.sort();
    assert_eq!(runner.image_files(), runner_files);
    assert_eq!(
        std::fs::read_dir(bento.image_dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".qcow2"))
            .collect::<Vec<_>>(),
        vec![file(&controller_sum)]
    );
    let requests = bento.image_requests();
    for path in Bento::source_paths() {
        assert_eq!(
            requests.iter().filter(|seen| *seen == path).count(),
            1,
            "{path} should be fetched once, by the machine that runs it: {requests:?}"
        );
    }

    // --- placement ----------------------------------------------------------
    bento.give_runner_a_slot();

    // No architecture asked: both machines could take it, and a tie goes to
    // the lowest machine, the controller.
    wait_until_both_can_take_instances(&bento).await;
    bento
        .post("/api/instances", create("plain", IMAGE_NAME, None))
        .await
        .expect_status(201);
    let plain = bento.wait_for_state("plain", "running").await;
    assert_eq!(plain["arch"], controller_arch.as_str());
    assert!(bento.libvirtd.domain("plain").is_some());
    assert!(runner.libvirtd.domain("plain").is_none());

    // An architecture asked: only the runner can take it.
    create_when_placeable(&bento, create("far", IMAGE_NAME, Some(&runner_arch))).await;
    let far = bento.wait_for_state("far", "running").await;
    assert_eq!(far["arch"], runner_arch.as_str());
    let domain = runner
        .libvirtd
        .domain("far")
        .unwrap_or_else(|| panic!("the runner defined no domain: {}", runner.log()));
    assert!(
        domain.xml.contains(&format!("<type arch='{runner_arch}'")),
        "{}",
        domain.xml
    );
    assert!(bento.libvirtd.domain("far").is_none());

    // The overlay is backed by the runner's own version.
    let overlay = std::fs::read_dir(runner.storage_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "qcow2"))
        .expect("an overlay on the runner");
    let info = std::process::Command::new("qemu-img")
        .arg("info")
        .arg(&overlay)
        .output()
        .expect("run qemu-img info");
    let info = String::from_utf8_lossy(&info.stdout);
    let backing = runner.image_dir().join(file(&runner_sum));
    assert!(
        info.contains(&backing.display().to_string()),
        "backing is not {}: {info}",
        backing.display()
    );

    // --- clone --------------------------------------------------------------
    clone_on_the_runner(&bento, &far, &overlay).await;

    // An image only the runner can run goes to the runner.
    bento
        .post("/api/instances", create("only", RUNNER_ONLY_IMAGE, None))
        .await
        .expect_status(201);
    let only = bento.wait_for_state("only", "running").await;
    assert_eq!(only["arch"], runner_arch.as_str());

    // Nobody holds that image for the controller's architecture.
    let refused = bento
        .post(
            "/api/instances",
            create("nowhere", RUNNER_ONLY_IMAGE, Some(&controller_arch)),
        )
        .await
        .expect_status(409);
    assert!(
        refused.body.contains(&format!(
            "holds no {controller_arch} version of {RUNNER_ONLY_IMAGE}"
        )),
        "the refusal does not say why: {}",
        refused.body
    );
}

/// Clones `far`, which runs on the runner and has its disk at `overlay`. The
/// clone gets the disk of its source, not a fresh one from the image.
async fn clone_on_the_runner(bento: &Bento, far: &Value, overlay: &std::path::Path) {
    let runner = bento.runner.as_ref().expect("a mixed deployment");
    let qemu_io = |path: &std::path::Path, command: &str| {
        let output = std::process::Command::new("qemu-io")
            .args(["-f", "qcow2", "-c", command])
            .arg(path)
            .output()
            .expect("run qemu-io");
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success() && !text.contains("failed"),
            "{command}: {text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let uuid = far["uuid"].as_str().unwrap();
    let copy = format!("/api/instances/{uuid}/copy");
    bento
        .post(&copy, json!({ "name": "early" }))
        .await
        .expect_status(409);
    bento
        .post_empty(&format!("/api/instances/{uuid}/stop"))
        .await
        .expect_status(202);
    bento.wait_for_state("far", "stopped").await;
    qemu_io(overlay, "write -P 0x5a 1M 64k");
    let source_before = std::fs::read(overlay).unwrap();
    let controller_files = bento.storage_files();

    let clone = bento
        .post(&copy, json!({ "name": "far-clone", "disk_gib": 2 }))
        .await
        .expect_status(201)
        .json();

    for same in ["arch", "base_checksum", "node"] {
        assert_eq!(clone[same], far[same], "{same}");
    }
    for own in ["uuid", "mac", "address"] {
        assert_ne!(clone[own], far[own], "{own}");
    }
    let clone_uuid = clone["uuid"].as_str().unwrap();
    let copied = runner.storage_dir().join(format!("{clone_uuid}.qcow2"));
    qemu_io(&copied, "read -P 0x5a 1M 64k");
    assert_eq!(std::fs::read(overlay).unwrap(), source_before);
    assert_eq!(bento.storage_files(), controller_files);
    assert!(runner.libvirtd.domain("far-clone").is_some());
    assert!(bento.libvirtd.domain("far-clone").is_none());
}
