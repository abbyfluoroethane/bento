//! The MCP connector over the real API, lifecycle, and database. The tests in
//! `bento-mcp` use a stand-in for the API, and so cannot see a tool that asks
//! the API for something it refuses.

use axum::Router;
use axum::body::Body;
use http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::*;
use crate::adapters::{ApiBackend, ApiStore, McpCaller};

const HOST: &str = "bento.example.org";
const CALLBACK: &str = "https://client.example.org/callback";
/// The verifier and challenge of RFC 7636 appendix B.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

/// The browser is always signed in as one user.
struct SignedIn(bento_types::User);

#[async_trait]
impl bento_mcp::Viewers for SignedIn {
    async fn session(&self, _headers: &HeaderMap) -> Option<bento_mcp::Viewer> {
        self.by_id(self.0.id.0).await
    }
    async fn by_id(&self, id: i64) -> Option<bento_mcp::Viewer> {
        (id == self.0.id.0).then(|| bento_mcp::Viewer {
            id,
            name: self.0.name.clone(),
        })
    }
}

struct NoConsole;

#[async_trait]
impl bento_api::Console for NoConsole {
    async fn attach(
        &self,
        _instance: bento_types::Instance,
        _terminal: bento_api::ConsoleTerminal,
    ) -> bento_api::ConsoleEnd {
        bento_api::ConsoleEnd::NotRunning
    }
}

/// A client that a user has connected.
struct Client {
    app: Router,
    token: String,
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let (parts, body) = app.clone().oneshot(request).await.unwrap().into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    (
        parts.status,
        parts.headers,
        String::from_utf8(bytes.to_vec()).unwrap(),
    )
}

fn post(path: &str, kind: &str, body: String) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::HOST, HOST)
        .header(header::CONTENT_TYPE, kind)
        .body(Body::from(body))
        .unwrap()
}

fn location(headers: &HeaderMap) -> String {
    headers[header::LOCATION].to_str().unwrap().to_owned()
}

impl Client {
    /// Registers, has the user allow it, and gets a token.
    async fn connect(env: &Env, user: &bento_types::User) -> Self {
        Self::connect_with(env, user, Arc::new(bento_api::PlaceholderMetrics)).await
    }

    async fn connect_with(
        env: &Env,
        user: &bento_types::User,
        metrics: Arc<dyn bento_api::Metrics>,
    ) -> Self {
        let api = bento_api::router(Arc::new(bento_api::Config {
            store: Arc::new(ApiStore(env.store.clone())),
            lifecycle: Arc::new(ApiBackend(env.backend("").0)),
            auth: Arc::new(McpCaller {
                store: env.store.clone(),
            }),
            operators: Default::default(),
            db_path: String::new(),
            metrics,
            console: Arc::new(NoConsole),
            base_domain: HOST.into(),
            instance_domain: "vm.example.org".into(),
            reserved_names: vec!["www".into()],
            defaults: bento_api::CreateDefaults {
                image: Some("debian-13".into()),
                vcpu: 1,
                memory_mib: 512,
                disk_gib: 10,
            },
            settings: Vec::new(),
        }));
        let mcp = bento_mcp::Mcp::new(bento_mcp::Config {
            origin: format!("https://{HOST}"),
            base_domain: HOST.into(),
            instance_domain: "vm.example.org".into(),
            store: env.store.clone(),
            viewers: Arc::new(SignedIn(user.clone())),
            api,
            login_path: "/login".into(),
        })
        .unwrap();
        let app = mcp.protocol_router().merge(mcp.dashboard_router());

        let (status, _, body) = send(
            &app,
            post(
                "/oauth/register",
                "application/json",
                json!({
                    "client_name": "test",
                    "redirect_uris": [CALLBACK],
                    "token_endpoint_auth_method": "none",
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let registered: Value = serde_json::from_str(&body).unwrap();
        let client_id = registered["client_id"].as_str().unwrap();

        let get = |uri: String| {
            Request::get(uri)
                .header(header::HOST, HOST)
                .body(Body::empty())
                .unwrap()
        };
        let form = |pairs: &[(&str, &str)]| {
            url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(pairs)
                .finish()
        };
        let ask = form(&[
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", CALLBACK),
            ("code_challenge", CHALLENGE),
            ("code_challenge_method", "S256"),
            ("state", "s"),
        ]);
        let (_, headers, _) = send(&app, get(format!("/oauth/authorize?{ask}"))).await;
        let page = location(&headers);
        let request = page.strip_prefix("/authorize-app?request=").expect(&page);
        let (_, _, body) = send(
            &app,
            post(
                &format!("/api/mcp/requests/{request}"),
                "application/json",
                json!({ "approve": true }).to_string(),
            ),
        )
        .await;
        let answered: Value = serde_json::from_str(&body).unwrap();
        let back = answered["redirect"].as_str().unwrap().to_owned();
        let (_, headers, _) = send(&app, get(back)).await;
        let landed: url::Url = location(&headers).parse().unwrap();
        let code = landed
            .query_pairs()
            .find(|(name, _)| name == "code")
            .expect("a code")
            .1
            .into_owned();
        let (status, _, body) = send(
            &app,
            post(
                "/oauth/token",
                "application/x-www-form-urlencoded",
                form(&[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", CALLBACK),
                    ("client_id", client_id),
                    ("code_verifier", VERIFIER),
                ]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let issued: Value = serde_json::from_str(&body).unwrap();
        Self {
            app,
            token: issued["access_token"].as_str().unwrap().to_owned(),
        }
    }

    /// Calls a tool: what it returned, or the text of its refusal.
    async fn call(&self, tool: &str, arguments: Value) -> Result<Value, String> {
        let mut request = post(
            "/mcp",
            "application/json",
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": tool, "arguments": arguments },
            })
            .to_string(),
        );
        for (name, value) in [
            ("authorization", format!("Bearer {}", self.token)),
            ("accept", "application/json, text/event-stream".to_owned()),
            ("mcp-protocol-version", "2025-11-25".to_owned()),
        ] {
            request.headers_mut().insert(name, value.parse().unwrap());
        }
        let (status, _, body) = send(&self.app, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let reply: Value = serde_json::from_str(&body).unwrap();
        let result = &reply["result"];
        let text = result["content"][0]["text"].as_str().expect(&body);
        if result["isError"] == true {
            return Err(text.to_owned());
        }
        Ok(serde_json::from_str(text).unwrap())
    }
}

async fn connected() -> (Env, Client) {
    let env = Env::new().await;
    let user = env.add_user("amber").await;
    env.add_image().await;
    let client = Client::connect(&env, &user).await;
    (env, client)
}

fn power_calls(env: &Env) -> Vec<String> {
    let mut calls = env.hypervisor.calls();
    calls.retain(|call| call.starts_with("stop ") || call.starts_with("start "));
    calls
}

#[tokio::test]
async fn a_vm_can_be_created_from_its_name_alone() {
    let (_env, client) = connected().await;
    let vm = client
        .call("create_vm", json!({ "name": "web" }))
        .await
        .unwrap();
    assert_eq!(
        (
            &vm["image"],
            &vm["vcpu"],
            &vm["memory_mib"],
            &vm["disk_gib"]
        ),
        (&json!("debian-13"), &json!(1), &json!(512), &json!(10))
    );
    // A new VM has no website, so no address is offered for one.
    assert_eq!(vm["visibility"], "off");
    assert!(vm.get("url").is_none(), "{vm}");
    let vm = client
        .call(
            "update_vm",
            json!({ "name": "web", "visibility": "public" }),
        )
        .await
        .unwrap();
    assert_eq!(vm["url"], "https://web.vm.example.org");

    let vm = client
        .call("create_vm", json!({ "name": "big", "vcpu": 4 }))
        .await
        .unwrap();
    assert_eq!((&vm["vcpu"], &vm["memory_mib"]), (&json!(4), &json!(512)));
}

#[tokio::test]
async fn an_update_restarts_the_vm_once_and_brings_it_back() {
    let (env, client) = connected().await;
    client
        .call("create_vm", json!({ "name": "web" }))
        .await
        .unwrap();
    let vm = client
        .call(
            "update_vm",
            json!({ "name": "web", "memory_mib": 1024, "disk_gib": 12, "http_port": 8080 }),
        )
        .await
        .unwrap();
    assert_eq!(
        (&vm["memory_mib"], &vm["disk_gib"], &vm["http_port"]),
        (&json!(1024), &json!(12), &json!(8080))
    );
    assert_eq!(
        (&vm["state"], &vm["hardware"]),
        (&json!("running"), &json!("current"))
    );
    assert_eq!(power_calls(&env), ["stop web", "start web"]);

    let vm = client
        .call(
            "update_vm",
            json!({ "name": "web", "new_name": "api", "memory_mib": 2048 }),
        )
        .await
        .unwrap();
    assert_eq!(
        (&vm["name"], &vm["memory_mib"], &vm["state"]),
        (&json!("api"), &json!(2048), &json!("running"))
    );
    // The fake defines a renamed domain by a create and a stop.
    assert_eq!(
        power_calls(&env)[2..],
        ["stop web", "stop api", "start api"]
    );
}

#[tokio::test]
async fn a_refused_update_says_what_changed_and_does_not_stop_the_vm_for_nothing() {
    let (env, client) = connected().await;
    for name in ["web", "taken"] {
        client
            .call("create_vm", json!({ "name": name }))
            .await
            .unwrap();
    }
    for bad in ["NOT VALID", "www"] {
        let refusal = client
            .call(
                "update_vm",
                json!({ "name": "web", "new_name": bad, "http_port": 8080 }),
            )
            .await
            .unwrap_err();
        assert!(refusal.contains("name"), "{refusal}");
    }
    assert!(power_calls(&env).is_empty(), "stopped for a bad name");
    let vm = client
        .call("get_vm", json!({ "name": "web" }))
        .await
        .unwrap();
    assert_eq!(vm["http_port"], 80, "changed before the refusal");

    let refusal = client
        .call(
            "update_vm",
            json!({ "name": "web", "new_name": "taken", "memory_mib": 1024 }),
        )
        .await
        .unwrap_err();
    assert!(!refusal.contains("Already changed"), "{refusal}");
    let refusal = client
        .call(
            "update_vm",
            json!({ "name": "web", "memory_mib": 1024, "http_port": 0 }),
        )
        .await
        .unwrap_err();
    assert!(refusal.contains("Already changed: size."), "{refusal}");
    let vm = client
        .call("get_vm", json!({ "name": "web" }))
        .await
        .unwrap();
    assert_eq!(
        (&vm["state"], &vm["memory_mib"]),
        (&json!("running"), &json!(1024))
    );
}

/// A reading of every machine in the `hosts` table, or none before the first
/// reading.
struct NodeReadings {
    store: Store,
    read: bool,
}

#[async_trait]
impl bento_api::Metrics for NodeReadings {
    async fn hosts(
        &self,
        window: Duration,
    ) -> Result<Vec<bento_api::HostMetrics>, bento_api::BackendError> {
        if !self.read {
            return Ok(Vec::new());
        }
        let sample = bento_api::PlaceholderMetrics.hosts(window).await?.remove(0);
        Ok(self
            .store
            .hosts()
            .await
            .unwrap()
            .into_iter()
            .map(|host| bento_api::HostMetrics {
                host_id: host.id,
                host_name: host.name,
                ..sample.clone()
            })
            .collect())
    }
    async fn instance(
        &self,
        uuid: InstanceId,
        window: Duration,
    ) -> Result<bento_api::InstanceMetrics, bento_api::BackendError> {
        bento_api::PlaceholderMetrics.instance(uuid, window).await
    }
    async fn user(&self, id: UserId) -> Result<bento_api::UserMetrics, bento_api::BackendError> {
        bento_api::PlaceholderMetrics.user(id).await
    }
}

/// Amber has `web` on the controller and `far` on a second node. Bob has
/// `secret` on the controller, which amber cannot see.
async fn two_nodes(read: bool) -> (Env, Client) {
    let env = Env::new().await;
    let amber = env.add_user("amber").await;
    env.add_image().await;
    let backend = env.backend("");
    let web = env.create(&backend, &amber, "web").await;
    let bob = env
        .store
        .register_user(
            "bob",
            "bob@example.org",
            Some("oidc-bob".into()),
            env.plan.range(),
        )
        .await
        .unwrap();
    env.create(&backend, &bob, "secret").await;
    let other = env
        .store
        .ensure_host(
            "00000000000000000000000000000002",
            "runner-b.example.org",
            "qemu:///system",
        )
        .await
        .unwrap();
    let uuid = crate::test_fixtures::test_uuid("far");
    let far = bento_types::Instance {
        uuid,
        name: "far".into(),
        host_id: other.id,
        address: std::net::Ipv4Addr::from(u32::from(web.address) + 100),
        mac: bento_network::mac(uuid),
        slot: None,
        ..web
    };
    env.store
        .create_instance(far, Duration::ZERO, bento_types::Capacity::unbounded())
        .await
        .unwrap();
    let metrics = NodeReadings {
        store: env.store.clone(),
        read,
    };
    let client = Client::connect_with(&env, &amber, Arc::new(metrics)).await;
    (env, client)
}

fn named<'a>(all: &'a Value, name: &str) -> &'a Value {
    all.as_array()
        .unwrap()
        .iter()
        .find(|one| one["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {all}"))
}

#[tokio::test]
async fn every_vm_names_its_node_as_list_nodes_does() {
    let (_env, client) = two_nodes(true).await;
    let listed = client.call("list_vms", json!({})).await.unwrap();
    let nodes = client.call("list_nodes", json!({})).await.unwrap();
    for (vm, node) in [("web", "testhost"), ("far", "runner-b.example.org")] {
        assert_eq!(named(&listed["vms"], vm)["node"], node);
        let shown = client.call("get_vm", json!({ "name": vm })).await.unwrap();
        assert_eq!(shown["node"], node);
        named(&nodes, node);
    }
}

#[tokio::test]
async fn a_vm_names_its_node_before_the_first_metrics_reading() {
    let (_env, client) = two_nodes(false).await;
    let nodes = client.call("list_nodes", json!({})).await.unwrap();
    assert_eq!(nodes, json!([]));
    let vm = client
        .call("get_vm", json!({ "name": "far" }))
        .await
        .unwrap();
    assert_eq!(vm["node"], "runner-b.example.org");
}

#[tokio::test]
async fn a_node_counts_every_vm_and_the_ones_the_caller_sees_apart() {
    let (_env, client) = two_nodes(true).await;
    let nodes = client.call("list_nodes", json!({})).await.unwrap();
    let here = named(&nodes, "testhost");
    assert_eq!(here["provisioned"]["instances"], 2);
    assert_eq!(here["visible_to_you"], 1);
    let there = named(&nodes, "runner-b.example.org");
    assert_eq!(there["provisioned"]["instances"], 1);
    assert_eq!(there["visible_to_you"], 1);
    let text = nodes.to_string();
    assert!(!text.contains("bob") && !text.contains("secret"), "{text}");
}

#[tokio::test]
async fn a_list_is_shorter_than_one_vm_and_still_shows_a_pending_restart() {
    let (env, client) = two_nodes(true).await;
    env.store
        .set_hardware_state(
            crate::test_fixtures::test_uuid("far"),
            bento_types::HardwareState::RestartPending,
        )
        .await
        .unwrap();
    let listed = client.call("list_vms", json!({})).await.unwrap();
    for name in ["web", "far"] {
        let brief = named(&listed["vms"], name);
        let full = client
            .call("get_vm", json!({ "name": name }))
            .await
            .unwrap();
        for field in ["mac", "uuid", "base_checksum"] {
            assert!(brief.get(field).is_none(), "{field} in {brief}");
            assert!(full[field].is_string(), "no {field} in {full}");
        }
    }
    assert!(named(&listed["vms"], "web").get("hardware").is_none());
    assert_eq!(named(&listed["vms"], "far")["hardware"], "restart-pending");
}

#[tokio::test]
async fn shell_says_how_to_connect_and_changes_nothing() {
    let (env, client) = two_nodes(true).await;
    client
        .call("power_vm", json!({ "name": "web", "action": "stop" }))
        .await
        .unwrap();
    let calls = env.hypervisor.calls().len();

    let shell = client
        .call("shell", json!({ "name": "web" }))
        .await
        .unwrap();

    let vm = client
        .call("get_vm", json!({ "name": "web" }))
        .await
        .unwrap();
    assert_eq!(shell["ssh"], vm["ssh"]);
    assert_eq!(shell["note"], "you have sudo, glhf");
    assert_eq!(
        shell["check"],
        "ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new bento.example.org whoami"
    );
    assert!(
        shell["setup"]
            .as_str()
            .unwrap()
            .contains("ssh-keygen -t ed25519")
    );
    assert_eq!(shell["state"], "stopped");
    assert_eq!(vm["state"], "stopped");
    assert_eq!(
        env.hypervisor.calls().len(),
        calls,
        "the hypervisor was used"
    );

    let hidden = json!({ "name": "secret" });
    assert_eq!(
        client.call("shell", hidden.clone()).await.unwrap_err(),
        client.call("get_vm", hidden).await.unwrap_err()
    );
}

#[tokio::test]
async fn a_clone_that_fails_says_so_when_its_source_stays_down() {
    let (env, client) = connected().await;
    client
        .call("create_vm", json!({ "name": "web" }))
        .await
        .unwrap();
    env.hypervisor
        .set_hook(|operation, name| match (operation, name) {
            ("create", "copy") => Err(bento_hypervisor::Error::Remote("no room".into())),
            ("start", "web") => Err(bento_hypervisor::Error::Remote("no memory".into())),
            _ => Ok(()),
        });

    let refusal = client
        .call("clone_vm", json!({ "name": "web", "new_name": "copy" }))
        .await
        .unwrap_err();

    assert!(refusal.contains("no room"), "{refusal}");
    assert!(refusal.contains("The VM is down"), "{refusal}");
    assert!(refusal.contains("no memory"), "{refusal}");
    let vm = client
        .call("get_vm", json!({ "name": "web" }))
        .await
        .unwrap();
    assert_eq!(vm["state"], "stopped");
}
