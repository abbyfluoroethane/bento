//! The dashboard development server and its demo data (`make dashboard-dev`,
//! TESTING.md). Test-only: it serves the real routers over the fakes of
//! [`crate::tests`].

use crate::tests::{fixture_with, test_uuid};

/// The host id of the simulated second node.
const SECOND_NODE: i64 = 2;

/// The placeholder machine plus a second, larger one, so the dev server
/// shows a deployment with more than one node. The second node's series are
/// the first one's reversed and scaled: different shapes, still smooth, and
/// still flagged as sample data.
struct TwoNodes;

#[async_trait::async_trait]
impl crate::Metrics for TwoNodes {
    async fn hosts(
        &self,
        window: std::time::Duration,
    ) -> Result<Vec<crate::HostMetrics>, crate::BackendError> {
        let mut hosts = crate::PlaceholderMetrics.hosts(window).await?;
        let first = hosts[0].clone();
        let reversed = |points: &[crate::Point], scale: f64| -> Vec<crate::Point> {
            points
                .iter()
                .zip(points.iter().rev())
                .map(|(at, value)| crate::Point {
                    at: at.at,
                    value: value.value * scale,
                })
                .collect()
        };
        hosts.push(crate::HostMetrics {
            host_id: bento_types::HostId(SECOND_NODE),
            host_name: "runner-b.example.org".to_string(),
            cpu_pct: reversed(&first.cpu_pct, 0.6),
            memory_used_mib: reversed(&first.memory_used_mib, 1.4),
            memory_total_mib: 32 * 1024,
            storage_used_gib: first.storage_used_gib * 2.5,
            storage_total_gib: 512,
            cpu_count: 16,
            placeholder: true,
        });
        Ok(hosts)
    }

    async fn instance(
        &self,
        uuid: bento_types::InstanceId,
        window: std::time::Duration,
    ) -> Result<crate::InstanceMetrics, crate::BackendError> {
        crate::PlaceholderMetrics.instance(uuid, window).await
    }

    async fn user(
        &self,
        user_id: bento_types::UserId,
    ) -> Result<crate::UserMetrics, crate::BackendError> {
        crate::PlaceholderMetrics.user(user_id).await
    }
}

/// Serves the JSON API, the terminal socket, and the built dashboard over
/// the fakes on `$BENTO_DEV_PORT`, for driving a browser during
/// development. `npm run dev` in `crates/dashboard/web` proxies to it.
/// Skipped unless the variable is set; runs until killed.
/// The dev server has one account, and it is always signed in.
struct DemoViewer(bento_mcp::Viewer);

#[async_trait::async_trait]
impl bento_mcp::Viewers for DemoViewer {
    async fn session(&self, _headers: &axum::http::HeaderMap) -> Option<bento_mcp::Viewer> {
        Some(self.0.clone())
    }
    async fn by_id(&self, id: i64) -> Option<bento_mcp::Viewer> {
        (id == self.0.id).then(|| self.0.clone())
    }
}

#[tokio::test]
async fn dev_server() {
    let Ok(port) = std::env::var("BENTO_DEV_PORT") else {
        return;
    };
    // The demo viewer is "abby", an operator, so the operator pages show.
    let fx = fixture_with(std::sync::Arc::new(TwoNodes), &["abby"]);
    seed_demo(&fx);
    // Browser checks need a real error page over the fake lifecycle.
    if std::env::var("BENTO_DEV_CREATE_ERROR").as_deref() == Ok("no-placement") {
        *fx.lifecycle.failure.lock().unwrap() = Some(crate::tests::Failure::NoPlacement);
    }
    {
        let mut data = fx.store.data.lock().unwrap();
        seed_images(&mut data);
        // The second node is an arm64 machine, so the fleet is mixed: the
        // create form offers an architecture, and each machine
        // counts only the instances it holds.
        data.fleet_arches = vec![bento_types::Arch::X86_64, bento_types::Arch::Aarch64];
        for name in ["ci-runner", "matrix"] {
            let row = data.instances.get_mut(&test_uuid(name)).unwrap();
            row.host_id = bento_types::HostId(SECOND_NODE);
            row.arch = bento_types::Arch::Aarch64;
        }
        // The seeded key takes id 1; the next one added gets 2.
        data.next_key_id = 1;
        data.keys.insert(
            fx.alice.id,
            vec![bento_types::SshKey {
                id: 1,
                user_id: fx.alice.id,
                public_key: "ssh-ed25519 AAAA".to_string(),
                fingerprint: "SHA256:Q7mZk3v9AbLp0eR2c4Xn".to_string(),
                comment: "work laptop".to_string(),
                created_at: time::OffsetDateTime::now_utc() - time::Duration::days(2),
            }],
        );
    }
    // The MCP connector, over a scratch database, so the consent
    // page and the Connected apps list can be looked at and an MCP client
    // on this machine can connect to the demo data. Everyone is the demo
    // viewer here, and the origin is plain HTTP on loopback.
    let oauth_dir = tempfile::tempdir().unwrap();
    let mcp = bento_mcp::Mcp::new(bento_mcp::Config {
        origin: format!("http://127.0.0.1:{port}"),
        base_domain: "bento.example.org".to_owned(),
        instance_domain: "bento.example.org".to_owned(),
        store: bento_store::Store::open(oauth_dir.path().join("oauth.db"))
            .await
            .unwrap(),
        viewers: std::sync::Arc::new(DemoViewer(bento_mcp::Viewer {
            id: fx.alice.id.0,
            // `seed_demo` renamed the fixture's first account.
            name: "abby".to_owned(),
        })),
        api: fx.app.clone(),
        login_path: "/dev/sign-in".to_owned(),
    })
    .unwrap();
    mcp.spawn_sweeper();

    // The sign-in page is normally served by the gate, which this server
    // has no use for; it is mounted here so it can be looked at.
    let app = fx
        .app
        .clone()
        .merge(mcp.dashboard_router())
        .merge(mcp.protocol_router())
        .merge(bento_dashboard::router())
        .route(
            "/dev/sign-in",
            axum::routing::get(|| async {
                axum::response::Html(bento_auth::sign_in_page(Some("id.example.org")))
            }),
        );
    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}"))
        .await
        .unwrap();
    eprintln!("dev server on http://127.0.0.1:{port}/");
    axum::serve(listener, app).await.unwrap();
}

/// A realistic deployment for the dev server and screenshots: two
/// accounts, a handful of machines in every state, real-looking
/// addresses and ages.
fn seed_demo(fx: &crate::tests::Fixture) {
    use bento_types::{DesiredState, State as InstanceState, Visibility};
    use time::{Duration, OffsetDateTime};
    let now = OffsetDateTime::now_utc();
    let mut data = fx.store.data.lock().unwrap();
    // The viewer is "abby" (an operator); the other account is "zack".
    for user in data.users.values_mut() {
        if user.id == fx.alice.id {
            user.name = "abby".to_string();
            user.email = "abby@example.org".to_string();
        } else {
            user.name = "zack".to_string();
            user.email = "zack@example.org".to_string();
        }
    }
    let viewer = data.users[&fx.alice.id].clone();
    fx.auth.0.lock().unwrap().replace(viewer);
    data.instances.clear();
    data.shares.clear();
    let rows = [
        (
            "blog",
            fx.alice.id,
            InstanceState::Running,
            "10.100.1.2",
            "debian-13",
            (2, 2048, 20),
            Visibility::Public,
            80,
            3,
            41,
        ),
        (
            "ci-runner",
            fx.alice.id,
            InstanceState::Running,
            "10.100.1.3",
            "fedora-42",
            (4, 8192, 60),
            Visibility::Off,
            80,
            0,
            12,
        ),
        (
            "matrix",
            fx.alice.id,
            InstanceState::Starting,
            "10.100.1.4",
            "web-os",
            (2, 4096, 40),
            Visibility::Private,
            8008,
            1,
            0,
        ),
        // More vCPUs than the first node has, so the demo shows a machine
        // that is overprovisioned.
        (
            "render",
            fx.alice.id,
            InstanceState::Running,
            "10.100.1.6",
            "debian-13",
            (12, 4096, 40),
            Visibility::Off,
            80,
            0,
            2,
        ),
        (
            "scratch",
            fx.alice.id,
            InstanceState::Stopped,
            "10.100.1.5",
            "debian-13",
            (1, 1024, 10),
            Visibility::Off,
            80,
            9,
            27,
        ),
        (
            "staging",
            fx.bob.id,
            InstanceState::Running,
            "10.100.2.2",
            "web-os",
            (2, 4096, 30),
            Visibility::Private,
            3000,
            0,
            5,
        ),
        // Zack's, shared with everyone, so it is in every user's lists.
        (
            "wiki",
            fx.bob.id,
            InstanceState::Running,
            "10.100.2.3",
            "debian-13",
            (2, 2048, 20),
            Visibility::Private,
            80,
            0,
            6,
        ),
    ];
    for (name, owner, state, address, image, resources, visibility, port, days_seen, days_old) in
        rows
    {
        let mut row = crate::tests::instance(
            test_uuid(name),
            name,
            owner,
            state,
            if state == InstanceState::Stopped {
                DesiredState::Stopped
            } else {
                DesiredState::Running
            },
            resources,
        );
        row.address = address.parse().unwrap();
        row.image_name = image.to_string();
        row.visibility = visibility;
        row.http_port = port;
        row.created_at = now - Duration::days(days_old);
        row.last_seen_at = if state == InstanceState::Starting {
            None
        } else {
            Some(now - Duration::days(days_seen) - Duration::minutes(7))
        };
        data.instances.insert(row.uuid, row);
    }
    data.shares.insert(
        "00000000-0000-0000-017d-4494a146f8ee".parse().unwrap(),
        vec![bento_types::Share {
            instance_uuid: "00000000-0000-0000-017d-4494a146f8ee".parse().unwrap(),
            user_id: fx.alice.id,
            // The viewer can manage this one, so its Settings tab shows.
            level: bento_types::Access::Manage,
            created_at: now - Duration::days(4),
        }],
    );
    // The viewer reaches "wiki" only through the share with everyone.
    data.everyone
        .insert(test_uuid("wiki"), bento_types::Access::Connect);
    // More accounts, so the user picker on the sharing page has a list.
    for (id, name) in [(3, "mei"), (4, "sol"), (5, "kit"), (6, "noor")] {
        let account = crate::tests::user(id, name, &format!("{name}@example.org"), 0);
        data.users.insert(account.id, account);
    }
}

/// An image with two architectures and a retired one, for the pages that
/// list images.
fn seed_images(data: &mut crate::tests::FakeData) {
    use bento_types::{Arch, ArchStatus, Checksum, Image, ImageHolder, ImageSource, ImageStatus};
    let sources = [
        (Arch::X86_64, "https://example.org/debian-13-amd64.qcow2"),
        (Arch::Aarch64, "https://example.org/debian-13-arm64.qcow2"),
    ];
    data.images.push(Image {
        name: "debian-13".to_string(),
        sources: sources
            .iter()
            .map(|(arch, url)| ImageSource {
                arch: *arch,
                url: url.to_string(),
                pinned: None,
            })
            .collect(),
    });
    data.images.push(Image {
        name: "web-os".to_string(),
        sources: Vec::new(),
    });
    data.statuses = vec![
        ImageStatus {
            name: "debian-13".to_string(),
            arches: vec![
                ArchStatus {
                    arch: Arch::X86_64,
                    url: sources[0].1.to_string(),
                    pinned: Some(Checksum::filled(0x3b)),
                    holders: vec![ImageHolder {
                        host: "runner-a.example.org".to_string(),
                        checksum: Checksum::filled(0x3b),
                    }],
                    older_instances: 1,
                },
                ArchStatus {
                    arch: Arch::Aarch64,
                    url: sources[1].1.to_string(),
                    pinned: None,
                    holders: Vec::new(),
                    older_instances: 0,
                },
            ],
        },
        ImageStatus {
            name: "web-os".to_string(),
            arches: Vec::new(),
        },
    ];
}
