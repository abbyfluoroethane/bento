//! The connector end to end, over the real database and the real OAuth
//! library, with a small stand-in for the JSON API.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine;
use http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use super::*;

const HOST: &str = "bento.example.org";
const CALLBACK: &str = "https://client.example.org/callback";
const VERIFIER: &str = "a-verifier-that-is-long-enough-to-be-allowed-0123456789";

/// A session is the cookie `session=<name>`. Setting `alice_gone` deletes
/// Alice's account.
#[derive(Default)]
struct Accounts {
    alice_gone: std::sync::atomic::AtomicBool,
}

fn account(name: &str) -> Option<Viewer> {
    match name {
        "alice" => Some(Viewer {
            id: 1,
            name: "alice".to_owned(),
        }),
        "bob" => Some(Viewer {
            id: 2,
            name: "bob".to_owned(),
        }),
        _ => None,
    }
}

#[async_trait::async_trait]
impl Viewers for Accounts {
    async fn session(&self, headers: &HeaderMap) -> Option<Viewer> {
        let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
        account(cookie.strip_prefix("session=")?)
    }
    async fn by_id(&self, id: i64) -> Option<Viewer> {
        match id {
            1 if self.alice_gone.load(std::sync::atomic::Ordering::SeqCst) => None,
            1 => account("alice"),
            2 => account("bob"),
            _ => None,
        }
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: bento_store::Store,
    accounts: Arc<Accounts>,
    mcp: Mcp,
    app: Router,
    /// `METHOD path as <user id>` for each request the tools made.
    api_calls: Arc<Mutex<Vec<String>>>,
}

/// The JSON API as the tools see it: it answers for whoever
/// [`USER_HEADER`] names. Alice owns `blog`; Bob owns nothing.
fn fake_api(calls: Arc<Mutex<Vec<String>>>) -> Router {
    let record =
        move |calls: &Arc<Mutex<Vec<String>>>, method: &Method, path: &str, headers: &HeaderMap| {
            let user = headers
                .get(USER_HEADER)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("nobody")
                .to_owned();
            calls
                .lock()
                .unwrap()
                .push(format!("{method} {path} as {user}"));
            user
        };
    let listing = {
        let calls = calls.clone();
        move |headers: HeaderMap| {
            let user = record(&calls, &Method::GET, "/api/instances", &headers);
            async move {
                let instances = if user == "1" {
                    json!([{ "uuid": "u-blog", "name": "blog", "state": "running", "access": "owner", "visibility": "private", "node": "runner.example.org" }])
                } else {
                    json!([])
                };
                Json(json!({ "instances": instances }))
            }
        }
    };
    let remove = {
        let calls = calls.clone();
        move |headers: HeaderMap| {
            record(&calls, &Method::DELETE, "/api/instances/u-blog", &headers);
            async move { StatusCode::NO_CONTENT }
        }
    };
    let stop = {
        let calls = calls.clone();
        move |headers: HeaderMap| {
            record(
                &calls,
                &Method::POST,
                "/api/instances/u-blog/stop",
                &headers,
            );
            async move {
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "you need manage access to do this" })),
                )
            }
        }
    };
    // The API answers this one with a bare array, and a chart's worth of
    // samples for each node.
    let machines = || async {
        Json(json!([{
            "name": "runner.example.org",
            "cpu_count": 8,
            "memory_total_mib": 16384,
            "cpu_pct": { "at": [1, 2, 3], "value": [10.0, 20.0, 30.0] },
            "memory_used_mib": { "at": [1, 2, 3], "value": [100.0, 200.0, 300.0] },
        }]))
    };
    Router::new()
        .route("/api/machines", get(machines))
        .route("/api/instances", get(listing))
        .route("/api/instances/u-blog", axum::routing::delete(remove))
        .route("/api/instances/u-blog/stop", axum::routing::post(stop))
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = bento_store::Store::open(dir.path().join("bento.db"))
        .await
        .unwrap();
    let api_calls = Arc::new(Mutex::new(Vec::new()));
    let accounts = Arc::new(Accounts::default());
    let mcp = Mcp::new(Config {
        origin: format!("https://{HOST}"),
        base_domain: HOST.to_owned(),
        instance_domain: "vm.example.org".to_owned(),
        store: store.clone(),
        viewers: accounts.clone(),
        api: fake_api(api_calls.clone()),
        login_path: "/login".to_owned(),
    })
    .unwrap();
    let app = mcp.protocol_router().merge(mcp.dashboard_router());
    Fixture {
        _dir: dir,
        store,
        accounts,
        mcp,
        app,
        api_calls,
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&self.body)))
    }
    fn location(&self) -> String {
        self.headers[header::LOCATION].to_str().unwrap().to_owned()
    }
}

impl Fixture {
    async fn send(&self, request: Request<Body>) -> Reply {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: body.collect().await.unwrap().to_bytes().to_vec(),
        }
    }

    async fn get(&self, path: &str, session: Option<&str>) -> Reply {
        let mut request = Request::get(path).header(header::HOST, HOST);
        if let Some(name) = session {
            request = request.header(header::COOKIE, format!("session={name}"));
        }
        self.send(request.body(Body::empty()).unwrap()).await
    }

    async fn post_json(&self, path: &str, session: Option<&str>, body: Value) -> Reply {
        let mut request = Request::post(path)
            .header(header::HOST, HOST)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(name) = session {
            request = request.header(header::COOKIE, format!("session={name}"));
        }
        self.send(request.body(Body::from(body.to_string())).unwrap())
            .await
    }

    async fn post_form(&self, path: &str, pairs: &[(&str, &str)]) -> Reply {
        let body = pairs
            .iter()
            .map(|(k, v)| {
                format!(
                    "{k}={}",
                    percent_encoding::utf8_percent_encode(v, percent_encoding::NON_ALPHANUMERIC)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        self.send(
            Request::post(path)
                .header(header::HOST, HOST)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
    }

    /// Registers a client the way an MCP client does and returns its id.
    async fn register(&self, name: &str) -> String {
        let reply = self
            .post_json(
                "/oauth/register",
                None,
                json!({
                    "client_name": name,
                    "redirect_uris": [CALLBACK],
                    "grant_types": ["authorization_code", "refresh_token"],
                    "response_types": ["code"],
                    "token_endpoint_auth_method": "none",
                }),
            )
            .await;
        assert_eq!(
            reply.status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&reply.body)
        );
        reply.json()["client_id"].as_str().unwrap().to_owned()
    }

    fn authorize_url(&self, client_id: &str, state: &str) -> String {
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(VERIFIER.as_bytes()));
        let enc = |v: &str| {
            percent_encoding::utf8_percent_encode(v, percent_encoding::NON_ALPHANUMERIC).to_string()
        };
        format!(
            "/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&state={state}\
             &code_challenge={challenge}&code_challenge_method=S256&scope=bento&resource={}",
            enc(client_id),
            enc(CALLBACK),
            enc(self.mcp.url()),
        )
    }

    /// Walks a signed-in person through the consent page and returns where
    /// the browser ends up: the client's callback, with a code or an error.
    async fn consent(&self, client_id: &str, session: &str, approve: bool) -> String {
        let url = self.authorize_url(client_id, "st4te");
        let asked = self.get(&url, Some(session)).await;
        assert_eq!(
            asked.status,
            StatusCode::SEE_OTHER,
            "{:?}",
            asked.headers.get(header::LOCATION)
        );
        let page = asked.location();
        let id = page
            .strip_prefix("/authorize-app?request=")
            .expect(&page)
            .to_owned();
        let answered = self
            .post_json(
                &format!("/api/mcp/requests/{id}"),
                Some(session),
                json!({ "approve": approve }),
            )
            .await;
        assert_eq!(answered.status, StatusCode::OK);
        let back = answered.json()["redirect"].as_str().unwrap().to_owned();
        assert!(back.starts_with("/oauth/authorize?"), "{back}");
        let finished = self.get(&back, Some(session)).await;
        assert!(finished.status.is_redirection(), "{}", finished.status);
        finished.location()
    }

    /// Connects a client for `session` and returns the token response.
    async fn connect(&self, client_id: &str, session: &str) -> Value {
        let landed = self.consent(client_id, session, true).await;
        let code = query(&landed, "code").expect(&landed);
        let reply = self
            .post_form(
                "/oauth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", CALLBACK),
                    ("client_id", client_id),
                    ("code_verifier", VERIFIER),
                    ("resource", self.mcp.url()),
                ],
            )
            .await;
        assert_eq!(
            reply.status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&reply.body)
        );
        reply.json()
    }

    /// One JSON-RPC request to `/mcp`.
    async fn rpc(&self, token: Option<&str>, method: &str, params: Value) -> Reply {
        let mut request = Request::post(MCP_PATH)
            .header(header::HOST, HOST)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        self.send(request.body(Body::from(body.to_string())).unwrap())
            .await
    }

    async fn call(&self, token: &str, tool: &str, arguments: Value) -> Value {
        let reply = self
            .rpc(
                Some(token),
                "tools/call",
                json!({ "name": tool, "arguments": arguments }),
            )
            .await;
        assert_eq!(
            reply.status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&reply.body)
        );
        reply.json()["result"].clone()
    }
}

fn query(url: &str, name: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| {
            percent_encoding::percent_decode_str(value)
                .decode_utf8_lossy()
                .into_owned()
        })
    })
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn an_unauthenticated_client_is_told_where_to_authorize() {
    let fx = fixture().await;
    let refused = fx.rpc(None, "tools/list", json!({})).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        refused.headers[header::WWW_AUTHENTICATE],
        "Bearer resource_metadata=\"https://bento.example.org/.well-known/oauth-protected-resource/mcp\""
    );
    // A token nobody issued is the same answer, and no tool ran.
    assert_eq!(
        fx.rpc(Some("made-up"), "tools/list", json!({}))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert!(fx.api_calls.lock().unwrap().is_empty());

    let resource = fx
        .get("/.well-known/oauth-protected-resource/mcp", None)
        .await
        .json();
    assert_eq!(resource["resource"], "https://bento.example.org/mcp");
    assert_eq!(
        resource["authorization_servers"],
        json!(["https://bento.example.org"])
    );

    // Every advertised endpoint is under /oauth, and is one this router serves.
    let server = fx
        .get("/.well-known/oauth-authorization-server", None)
        .await
        .json();
    assert_eq!(server["issuer"], "https://bento.example.org");
    assert_eq!(
        server["authorization_endpoint"],
        "https://bento.example.org/oauth/authorize"
    );
    assert_eq!(
        server["token_endpoint"],
        "https://bento.example.org/oauth/token"
    );
    assert_eq!(
        server["registration_endpoint"],
        "https://bento.example.org/oauth/register"
    );
    assert_eq!(server["code_challenge_methods_supported"], json!(["S256"]));
}

#[tokio::test]
async fn a_client_registers_only_with_a_safe_place_to_be_sent_back_to() {
    let fx = fixture().await;
    fx.register("Claude").await;
    for redirect in [
        "http://evil.example.org/cb",
        "myapp://cb",
        "https://user@evil.example.org/cb",
    ] {
        let reply = fx
            .post_json(
                "/oauth/register",
                None,
                json!({ "client_name": "x", "redirect_uris": [redirect], "token_endpoint_auth_method": "none" }),
            )
            .await;
        assert!(
            reply.status.is_client_error(),
            "{redirect}: {}",
            reply.status
        );
    }
}

#[tokio::test]
async fn a_person_who_is_not_signed_in_signs_in_first_and_comes_back() {
    let fx = fixture().await;
    let client = fx.register("Claude").await;
    let url = fx.authorize_url(&client, "s");
    let reply = fx.get(&url, None).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    let location = reply.location();
    let next = query(&location, "next").unwrap();
    assert!(location.starts_with("/login?next="));
    assert!(
        next.starts_with("/oauth/authorize?response_type=code&client_id="),
        "{next}"
    );
    assert_eq!(query(&next, "state").as_deref(), Some("s"));

    // The header that names the account inside this crate means nothing
    // when a client sends it.
    let forged = fx
        .send(
            Request::get(&url)
                .header(header::HOST, HOST)
                .header(oauth::SUBJECT_HEADER, "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(forged.status, StatusCode::SEE_OTHER);
    assert!(forged.location().starts_with("/login?next="));
}

#[tokio::test]
async fn an_approved_client_gets_a_token_that_acts_as_that_person() {
    let fx = fixture().await;
    let client = fx.register("Claude").await;

    // The consent page is told who is asking, and only the person asked.
    let asked = fx
        .get(&fx.authorize_url(&client, "st4te"), Some("alice"))
        .await;
    let id = asked
        .location()
        .strip_prefix("/authorize-app?request=")
        .unwrap()
        .to_owned();
    let shown = fx
        .get(&format!("/api/mcp/requests/{id}"), Some("alice"))
        .await
        .json();
    assert_eq!(shown["client_name"], "Claude");
    assert_eq!(shown["redirect_host"], "client.example.org");
    assert_eq!(shown["user"], "alice");
    assert_eq!(
        fx.get(&format!("/api/mcp/requests/{id}"), Some("bob"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fx.get(&format!("/api/mcp/requests/{id}"), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    // Bob cannot answer for Alice either.
    assert_eq!(
        fx.post_json(
            &format!("/api/mcp/requests/{id}"),
            Some("bob"),
            json!({ "approve": true })
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

    let tokens = fx.connect(&client, "alice").await;
    let access = tokens["access_token"].as_str().unwrap();
    let refresh = tokens["refresh_token"].as_str().unwrap();
    assert_eq!(
        tokens["token_type"].as_str().unwrap().to_lowercase(),
        "bearer"
    );

    // A token's own row cannot be presented: it holds a hash and a blank.
    // For a minute the redeemed code's row names what it produced, so that
    // a replayed code can revoke it. Once that row is swept, neither
    // credential is anywhere in the database.
    let rows = || {
        let store = fx.store.clone();
        async move {
            store
                .oauth(|tx| {
                    let mut all = Vec::new();
                    for kind in ["client", "code", "token", "refresh", "barrier", "device"] {
                        all.extend(tx.list(kind, bento_store::OauthFilter::All)?);
                    }
                    Ok(all)
                })
                .await
                .unwrap()
        }
    };
    let holds = |row: &bento_store::OauthRecord| {
        let whole = format!("{row:?}");
        whole.contains(access) || whole.contains(refresh)
    };
    let before = rows().await;
    assert!(before.iter().any(|row| row.kind == "token"));
    assert!(before.iter().any(|row| row.kind == "refresh"));
    for row in before.iter().filter(|row| row.kind != "code") {
        assert!(!holds(row), "a credential is stored in a {} row", row.kind);
    }
    let two_minutes_on = SystemTime::now() + Duration::from_secs(120);
    fx.mcp
        .inner
        .storage
        .sweep_expired(two_minutes_on)
        .await
        .unwrap();
    let after = rows().await;
    assert!(
        after.iter().any(|row| row.kind == "token"),
        "the token outlives the sweep"
    );
    assert!(!after.iter().any(|row| row.kind == "code"));
    for row in &after {
        assert!(!holds(row), "a credential is stored in a {} row", row.kind);
    }

    // The tools are listed, and a call reaches the API as Alice.
    let listed = fx.rpc(Some(access), "tools/list", json!({})).await;
    assert_eq!(
        listed.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&listed.body)
    );
    let names: Vec<String> = listed.json()["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    for tool in [
        "list_vms",
        "get_vm",
        "shell",
        "list_images",
        "list_nodes",
        "list_users",
        "list_shares",
        "create_vm",
        "power_vm",
        "update_vm",
        "clone_vm",
        "share_vm",
        "delete_vm",
    ] {
        assert!(
            names.contains(&tool.to_owned()),
            "{tool} is missing from {names:?}"
        );
    }
    assert_eq!(names.len(), 13);

    let vms = fx.call(access, "list_vms", json!({})).await;
    assert_ne!(vms["isError"], json!(true));
    let body: Value = serde_json::from_str(&text(&vms)).unwrap();
    assert_eq!(body["vms"][0]["name"], "blog");
    assert_eq!(body["vms"][0]["ssh"], "ssh blog@bento.example.org");
    assert_eq!(body["vms"][0]["url"], "https://blog.vm.example.org");
    assert_eq!(
        fx.api_calls.lock().unwrap().last().unwrap(),
        "GET /api/instances as 1"
    );
}

#[tokio::test]
async fn a_tool_passes_on_the_apis_refusal_and_delete_needs_the_name_twice() {
    let fx = fixture().await;
    let client = fx.register("Claude").await;
    let tokens = fx.connect(&client, "alice").await;
    let access = tokens["access_token"].as_str().unwrap();

    // The API's own sentence comes back as the tool's error.
    let refused = fx
        .call(
            access,
            "power_vm",
            json!({ "name": "blog", "action": "stop" }),
        )
        .await;
    assert_eq!(refused["isError"], json!(true));
    assert_eq!(text(&refused), "you need manage access to do this");

    // A VM the account cannot see does not exist for the tool.
    let missing = fx.call(access, "get_vm", json!({ "name": "nope" })).await;
    assert_eq!(missing["isError"], json!(true));
    assert!(text(&missing).contains("no VM named"));

    // A wrong confirmation deletes nothing and asks the API nothing more.
    let unconfirmed = fx
        .call(
            access,
            "delete_vm",
            json!({ "name": "blog", "confirm_name": "blogg" }),
        )
        .await;
    assert_eq!(unconfirmed["isError"], json!(true));
    assert!(
        !fx.api_calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("DELETE"))
    );

    let deleted = fx
        .call(
            access,
            "delete_vm",
            json!({ "name": "blog", "confirm_name": "blog" }),
        )
        .await;
    assert_ne!(deleted["isError"], json!(true), "{deleted}");
    assert_eq!(
        fx.api_calls.lock().unwrap().last().unwrap(),
        "DELETE /api/instances/u-blog as 1"
    );
}

#[tokio::test]
async fn a_node_is_shown_with_its_latest_reading_and_not_its_chart() {
    let fx = fixture().await;
    let client = fx.register("Claude").await;
    let tokens = fx.connect(&client, "alice").await;
    let nodes = fx
        .call(
            tokens["access_token"].as_str().unwrap(),
            "list_nodes",
            json!({}),
        )
        .await;
    let body: Value = serde_json::from_str(&text(&nodes)).unwrap();
    assert_eq!(body[0]["name"], "runner.example.org");
    assert_eq!(body[0]["cpu_count"], 8);
    assert_eq!(body[0]["usage"]["cpu_pct"], 30.0);
    assert_eq!(body[0]["usage"]["memory_used_mib"], 300.0);
    assert_eq!(body[0]["usage"]["memory_total_mib"], 16384);
    assert!(body[0].get("cpu_pct").is_none(), "the samples were kept");
    assert!(
        body[0].get("memory_used_mib").is_none(),
        "the samples were kept"
    );
}

#[tokio::test]
async fn a_denied_request_sends_the_client_an_error_and_no_code() {
    let fx = fixture().await;
    let client = fx.register("Claude").await;
    let landed = fx.consent(&client, "alice", false).await;
    assert!(landed.starts_with(CALLBACK), "{landed}");
    assert_eq!(query(&landed, "error").as_deref(), Some("access_denied"));
    assert_eq!(query(&landed, "code"), None);
    assert_eq!(query(&landed, "state").as_deref(), Some("st4te"));
}

#[tokio::test]
async fn an_answer_is_spent_by_one_request_and_a_code_by_one_exchange() {
    let fx = fixture().await;
    let client = fx.register("Claude").await;
    let landed = fx.consent(&client, "alice", true).await;
    let code = query(&landed, "code").unwrap();

    // The same URL again asks again: the approval was used.
    let again = fx
        .get(&fx.authorize_url(&client, "st4te"), Some("alice"))
        .await;
    assert!(again.location().starts_with("/authorize-app?request="));

    let exchange = |verifier: &'static str| {
        let (fx, code, client) = (&fx, code.clone(), client.clone());
        async move {
            fx.post_form(
                "/oauth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", CALLBACK),
                    ("client_id", &client),
                    ("code_verifier", verifier),
                    ("resource", fx.mcp.url()),
                ],
            )
            .await
        }
    };
    assert_eq!(exchange(VERIFIER).await.status, StatusCode::OK);
    assert!(exchange(VERIFIER).await.status.is_client_error());
}

#[tokio::test]
async fn a_code_needs_the_verifier_it_was_asked_for_with() {
    let fx = fixture().await;
    let client = fx.register("Claude").await;
    let code = query(&fx.consent(&client, "alice", true).await, "code").unwrap();
    let reply = fx
        .post_form(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", CALLBACK),
                ("client_id", &client),
                (
                    "code_verifier",
                    "not-the-verifier-not-the-verifier-not-the-verifier",
                ),
                ("resource", fx.mcp.url()),
            ],
        )
        .await;
    assert!(reply.status.is_client_error());
    assert_eq!(reply.json()["error"], "invalid_grant");
}

#[tokio::test]
async fn disconnecting_an_app_ends_its_token_and_its_refresh_token() {
    let fx = fixture().await;
    let client = fx.register("Claude").await;
    let tokens = fx.connect(&client, "alice").await;
    let access = tokens["access_token"].as_str().unwrap();
    let refresh = tokens["refresh_token"].as_str().unwrap();

    let apps = fx.get("/api/mcp/apps", Some("alice")).await.json();
    assert_eq!(apps["apps"].as_array().unwrap().len(), 1);
    assert_eq!(apps["apps"][0]["name"], "Claude");
    assert_eq!(apps["apps"][0]["client_id"], client.as_str());
    assert_eq!(apps["apps"][0]["redirect_host"], "client.example.org");
    // Bob connected nothing, and cannot disconnect Alice's app.
    assert_eq!(
        fx.get("/api/mcp/apps", Some("bob")).await.json()["apps"],
        json!([])
    );
    let path = format!("/api/mcp/apps/{client}");
    let delete = |session: &'static str| {
        let (fx, path) = (&fx, path.clone());
        async move {
            fx.send(
                Request::delete(path)
                    .header(header::HOST, HOST)
                    .header(header::COOKIE, format!("session={session}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .status
        }
    };
    assert_eq!(delete("bob").await, StatusCode::NOT_FOUND);
    assert_eq!(
        fx.rpc(Some(access), "tools/list", json!({})).await.status,
        StatusCode::OK
    );

    assert_eq!(delete("alice").await, StatusCode::NO_CONTENT);
    assert_eq!(
        fx.rpc(Some(access), "tools/list", json!({})).await.status,
        StatusCode::UNAUTHORIZED
    );
    let renewed = fx
        .post_form(
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
                ("client_id", &client),
            ],
        )
        .await;
    assert!(renewed.status.is_client_error());
    assert_eq!(
        fx.get("/api/mcp/apps", Some("alice")).await.json()["apps"],
        json!([])
    );
    assert_eq!(delete("alice").await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_refresh_token_renews_the_access_token_and_is_replaced() {
    let fx = fixture().await;
    let client = fx.register("Claude").await;
    let tokens = fx.connect(&client, "alice").await;
    let refresh = tokens["refresh_token"].as_str().unwrap();
    let renew = |token: String| {
        let (fx, client) = (&fx, client.clone());
        async move {
            fx.post_form(
                "/oauth/token",
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &token),
                    ("client_id", &client),
                ],
            )
            .await
        }
    };
    let renewed = renew(refresh.to_owned()).await;
    assert_eq!(
        renewed.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&renewed.body)
    );
    let renewed = renewed.json();
    let access = renewed["access_token"].as_str().unwrap();
    assert_ne!(renewed["refresh_token"], tokens["refresh_token"]);
    assert_eq!(
        fx.rpc(Some(access), "tools/list", json!({})).await.status,
        StatusCode::OK
    );
    // Still one app, not two.
    assert_eq!(
        fx.get("/api/mcp/apps", Some("alice")).await.json()["apps"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_refresh_token_used_twice_ends_the_whole_connection() {
    let fx = fixture().await;
    let client = fx.register("Claude").await;
    let tokens = fx.connect(&client, "alice").await;
    let first = tokens["refresh_token"].as_str().unwrap().to_owned();
    let renew = |token: String| {
        let (fx, client) = (&fx, client.clone());
        async move {
            fx.post_form(
                "/oauth/token",
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &token),
                    ("client_id", &client),
                ],
            )
            .await
        }
    };
    let renewed = renew(first.clone()).await.json();
    let access = renewed["access_token"].as_str().unwrap();
    let second = renewed["refresh_token"].as_str().unwrap().to_owned();
    assert_eq!(
        fx.rpc(Some(access), "tools/list", json!({})).await.status,
        StatusCode::OK
    );

    // The spent token comes back: someone else holds a copy. Everything
    // that descends from that approval goes, the honest client's too.
    assert!(renew(first).await.status.is_client_error());
    assert_eq!(
        fx.rpc(Some(access), "tools/list", json!({})).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert!(renew(second).await.status.is_client_error());
    assert_eq!(
        fx.get("/api/mcp/apps", Some("alice")).await.json()["apps"],
        json!([])
    );
}

#[tokio::test]
async fn a_token_stops_working_when_its_account_is_gone() {
    let fx = fixture().await;
    let client = fx.register("Claude").await;
    let tokens = fx.connect(&client, "alice").await;
    let access = tokens["access_token"].as_str().unwrap();
    assert_eq!(
        fx.rpc(Some(access), "tools/list", json!({})).await.status,
        StatusCode::OK
    );
    fx.accounts
        .alice_gone
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        fx.rpc(Some(access), "tools/list", json!({})).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn the_status_says_whether_the_connector_is_on() {
    let fx = fixture().await;
    let on = fx.get("/api/mcp/status", None).await.json();
    assert_eq!(
        on,
        json!({ "enabled": true, "url": "https://bento.example.org/mcp" })
    );
    let off = disabled_router()
        .oneshot(Request::get("/api/mcp/status").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = off.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["enabled"],
        json!(false)
    );
}
