//! The pages over the same fakes as the API tests.

use bento_types::{HostId, InstanceId, UserId};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use tower::ServiceExt;

use crate::tests::{TestResponse, fixture, fixture_with_metrics, test_uuid};

#[derive(Debug)]
struct TwoHostMetrics;

fn host_metrics(host_id: i64, host_name: &str, memory_total_mib: u64) -> crate::HostMetrics {
    crate::HostMetrics {
        host_id: HostId(host_id),
        host_name: host_name.to_string(),
        memory_total_mib,
        storage_total_gib: u64::try_from(host_id).unwrap(),
        cpu_count: u64::try_from(host_id).unwrap(),
        cpu_pct: Vec::new(),
        memory_used_mib: Vec::new(),
        storage_used_gib: 0.0,
        placeholder: false,
    }
}

#[async_trait::async_trait]
impl crate::Metrics for TwoHostMetrics {
    async fn hosts(
        &self,
        _window: Duration,
    ) -> Result<Vec<crate::HostMetrics>, crate::BackendError> {
        // Machine 1 is the one the fixture instances sit on. Machine 12
        // holds nothing, which is what makes the per-machine figures
        // visible.
        Ok(vec![
            host_metrics(1, "runner-a.example.org", 8 * 1024),
            host_metrics(12, "runner-b.example.org", 32 * 1024),
        ])
    }

    async fn instance(
        &self,
        _uuid: InstanceId,
        _window: Duration,
    ) -> Result<crate::InstanceMetrics, crate::BackendError> {
        Ok(crate::InstanceMetrics::default())
    }

    async fn user(&self, _user_id: UserId) -> Result<crate::UserMetrics, crate::BackendError> {
        Ok(crate::UserMetrics::default())
    }
}

async fn get(app: &Router, path: &str) -> TestResponse {
    send(app, Method::GET, path, "", false).await
}

async fn post(app: &Router, path: &str, form: &str) -> TestResponse {
    send(app, Method::POST, path, form, false).await
}

async fn send(app: &Router, method: Method, path: &str, form: &str, hx: bool) -> TestResponse {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if hx {
        builder = builder.header("hx-request", "true");
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(form.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    TestResponse {
        status,
        headers,
        body,
    }
}

fn text(response: &TestResponse) -> String {
    String::from_utf8_lossy(&response.body).into_owned()
}

fn location(response: &TestResponse) -> String {
    response
        .headers
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default()
}

#[tokio::test]
async fn home_lists_machines_and_host_figures() {
    let fx = fixture();
    let response = get(&fx.pages, "/").await;
    assert_eq!(response.status, StatusCode::OK);
    let body = text(&response);
    assert!(body.contains("<title>Virtual Machines · Bento</title>"));
    // Alice's own machine and the one shared with her, sorted by name.
    let db = body
        .find("/vm/00000000-0000-0000-0000-0000000166c7")
        .unwrap();
    let web = body
        .find("/vm/00000000-0000-0000-0000-0000017b573f")
        .unwrap();
    assert!(db < web, "sorted by name");
    assert!(body.contains("shared by bob"));
    // Host figures say they are generated.
    assert!(body.contains("sample data"));
    // Provisioned memory is real: 2048 + 1024 MiB.
    assert!(body.contains("3 GiB"));
    // The viewer's tiles compare against the host, never a quota.
    assert!(body.contains("Your VMs"));
    assert!(!body.contains("quota"));
    assert!(
        body.contains("<small>/ 8</small>"),
        "vCPU out of host cores"
    );
}

#[tokio::test]
async fn home_draws_every_machine_and_counts_each_ones_own_guests() {
    let fx = fixture_with_metrics(Arc::new(TwoHostMetrics));
    let response = get(&fx.pages, "/").await;
    assert_eq!(response.status, StatusCode::OK);
    let body = text(&response);
    assert!(body.contains("runner-a.example.org CPU usage"));
    assert!(body.contains("runner-b.example.org CPU usage"));
    // The ampersand is escaped in the attribute, as HTML needs. The
    // browser hands the decoded URL to fetch.
    assert!(body.contains("/metrics/host.json?host=1&amp;window=3600"));
    assert!(body.contains("/metrics/host.json?host=12&amp;window=3600"));
    // Every machine gets its own card, not only the first
    // (SPEC 8.1).
    assert!(body.contains("runner-a.example.org memory provisioning"));
    assert!(body.contains("runner-b.example.org memory provisioning"));
    // Capacity belongs to a machine. The two fixture guests are on
    // machine 1, so machine 12 must read as empty rather than inherit
    // the deployment total (SPEC 8.1).
    assert!(
        body.contains("3 GiB of 8 GiB"),
        "machine 1 holds both guests"
    );
    assert!(body.contains("0 MiB of 32 GiB"), "machine 12 holds none");
    // A ceiling names one machine, so two machines get none: adding
    // them would name a machine that does not exist (SPEC 17.7).
    assert!(!body.contains("<small>/"), "no deployment total");
    assert!(body.contains("provisioned, across every machine"));
}

#[tokio::test]
async fn fragments_render_without_the_shell() {
    let fx = fixture();
    let response = get(&fx.pages, "/fragments/instances").await;
    assert_eq!(response.status, StatusCode::OK);
    let body = text(&response);
    assert!(body.starts_with("<section id=\"instances\""));
    assert!(!body.contains("<html"));
    let response = get(&fx.pages, "/fragments/sidebar").await;
    assert!(text(&response).contains("id=\"vm-list\""));
    let response = get(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/fragments/state",
    )
    .await;
    assert!(text(&response).contains("data-state=\"running\""));
}

#[tokio::test]
async fn metrics_json_is_column_oriented_and_flagged() {
    let fx = fixture();
    let response = get(&fx.pages, "/metrics/host.json?window=600").await;
    assert_eq!(response.status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(json["placeholder"], true);
    assert_eq!(
        json["cpu_pct"]["at"].as_array().unwrap().len(),
        json["cpu_pct"]["value"].as_array().unwrap().len()
    );
    assert!(json["cpu_pct"]["at"].as_array().unwrap().len() >= 20);
    let response = get(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/metrics.json",
    )
    .await;
    let json: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(json["memory_total_mib"], 2048);
    // A stranger's machine is not found, not forbidden.
    fx.auth.0.lock().unwrap().replace(fx.bob.clone());
    assert_eq!(
        get(
            &fx.pages,
            "/vm/00000000-0000-0000-0000-0000017b573f/metrics.json"
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn host_metrics_selects_a_runner_and_maps_unknown_ids() {
    let fx = fixture_with_metrics(Arc::new(TwoHostMetrics));

    let response = get(&fx.pages, "/metrics/host.json?window=600").await;
    assert_eq!(response.status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(json["memory_total_mib"], 8 * 1024);

    let response = get(&fx.pages, "/metrics/host.json?host=12&window=600").await;
    assert_eq!(response.status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(json["memory_total_mib"], 32 * 1024);

    assert_eq!(
        get(&fx.pages, "/metrics/host.json?host=99&window=600")
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn new_form_and_creation() {
    let fx = fixture();
    let response = get(&fx.pages, "/new").await;
    assert_eq!(response.status, StatusCode::OK);
    let body = text(&response);
    assert!(body.contains(".bento.example"));
    assert!(body.contains("value=\"2\"")); // default vCPU
    assert!(body.contains("value=\"2\"") && body.contains("value=\"20\""));

    let response = post(
        &fx.pages,
        "/new",
        "name=Bad_Name&image=debian-13&vcpu=1&memory_gib=1&disk_gib=10",
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(text(&response).contains("DNS label"));

    let response = post(
        &fx.pages,
        "/new",
        "name=fresh&image=debian-13&vcpu=1&memory_gib=1.5&disk_gib=10&public=on&ksm=on",
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SEE_OTHER,
        "{}",
        text(&response)
    );
    assert!(location(&response).starts_with("/vm/"));
    assert!(location(&response).contains("toast=Created+fresh"));
    let calls = fx.lifecycle.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![
            "create fresh",
            "visibility 00000000-0000-0000-0000-016d182d3219 public"
        ],
        "the public switch is a second step"
    );
    let row = fx.store.data.lock().unwrap().instances[&test_uuid("fresh")].clone();
    assert_eq!(row.memory_mib, 1536);
    assert!(row.ksm);
}

#[tokio::test]
async fn vm_pages_and_a_toast_from_the_query() {
    let fx = fixture();
    for path in [
        "/vm/00000000-0000-0000-0000-0000017b573f",
        "/vm/00000000-0000-0000-0000-0000017b573f/terminal",
        "/vm/00000000-0000-0000-0000-0000017b573f/settings",
        "/vm/00000000-0000-0000-0000-0000017b573f/sharing",
        "/vm/00000000-0000-0000-0000-0000017b573f/danger",
    ] {
        let response = get(&fx.pages, path).await;
        assert_eq!(response.status, StatusCode::OK, "{path}");
        assert!(
            text(&response).contains("web.bento.example")
                || text(&response).contains("<span>web</span>")
        );
    }
    let response = get(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f?toast=Created+web",
    )
    .await;
    assert!(text(&response).contains("class=\"toast\""));
    assert!(text(&response).contains("Created web"));
    // Unknown UUID: a 404 inside the shell.
    let response = get(&fx.pages, "/vm/nope").await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert!(text(&response).contains("No such VM"));
    // A shared machine renders its pages read-only.
    let response = get(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000000166c7/settings",
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let body = text(&response);
    assert!(body.contains("You cannot change this VM."));
    assert!(!body.contains("Save changes"));
}

#[tokio::test]
async fn a_placement_refusal_returns_the_form_with_values_and_runner_reasons() {
    let fx = fixture();
    *fx.lifecycle.failure.lock().unwrap() = Some(crate::tests::Failure::NoPlacement);
    let response = post(
        &fx.pages,
        "/new",
        "name=fresh&image=debian-13&vcpu=3&memory_gib=2.5&disk_gib=17&public=on&ksm=on&nested=on",
    )
    .await;
    assert_eq!(response.status, StatusCode::CONFLICT);
    let body = text(&response);
    for expected in [
        "Not created",
        "runner-a.example.org: has 0 MiB left",
        "runner-b.example.org: last seen unreachable",
        "value=\"fresh\"",
        "value=\"debian-13\"",
        "value=\"3\"",
        "value=\"2.5\"",
        "value=\"17\"",
        "data-form-errors",
    ] {
        assert!(body.contains(expected), "missing {expected}: {body}");
    }
    for name in ["public", "ksm", "nested"] {
        assert!(body.contains(&format!("name=\"{name}\" checked")), "{body}");
    }
    assert!(
        !fx.store
            .data
            .lock()
            .unwrap()
            .instances
            .contains_key(&test_uuid("fresh"))
    );
}

#[tokio::test]
async fn settings_lock_the_name_until_the_vm_stops() {
    // Rename needs a stopped domain (SPEC 10.3). A read-only field still
    // posts the current name, so the other settings save as before.
    let fx = fixture();
    let body = text(
        &get(
            &fx.pages,
            "/vm/00000000-0000-0000-0000-0000017b573f/settings",
        )
        .await,
    );
    assert!(
        body.contains("readonly aria-describedby=\"name-locked\""),
        "{body}"
    );
    assert!(body.contains("Stop the VM to rename it."), "{body}");

    fx.store
        .data
        .lock()
        .unwrap()
        .instances
        .get_mut(&test_uuid("web"))
        .unwrap()
        .state = bento_types::State::Stopped;
    let body = text(
        &get(
            &fx.pages,
            "/vm/00000000-0000-0000-0000-0000017b573f/settings",
        )
        .await,
    );
    assert!(!body.contains("name-locked"), "{body}");
}

#[tokio::test]
async fn settings_apply_only_what_changed_and_rename_last() {
    let fx = fixture();
    // Nothing changed.
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/settings",
        "name=web&vcpu=2&memory_gib=2&disk_gib=20&http_port=80",
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SEE_OTHER,
        "{}",
        text(&response)
    );
    assert!(location(&response).contains("Nothing+changed"));
    assert!(fx.lifecycle.calls.lock().unwrap().is_empty());

    // Resize, port, visibility, and a rename.
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/settings",
        "name=web2&vcpu=4&memory_gib=4&disk_gib=40&nested=on&public=on&http_port=8080",
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SEE_OTHER,
        "{}",
        text(&response)
    );
    assert!(location(&response).contains("Saved+resources%2C+port%2C+visibility%2C+name"));
    let calls = fx.lifecycle.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert!(
        calls[0].starts_with("resize 00000000-0000-0000-0000-0000017b573f"),
        "{calls:?}"
    );
    assert_eq!(calls[1], "port 00000000-0000-0000-0000-0000017b573f 8080");
    assert_eq!(
        calls[2],
        "visibility 00000000-0000-0000-0000-0000017b573f public"
    );
    assert_eq!(calls[3], "rename 00000000-0000-0000-0000-0000017b573f web2");
    let row = fx.store.data.lock().unwrap().instances[&test_uuid("web")].clone();
    assert_eq!(
        (row.vcpu, row.memory_mib, row.disk_gib, row.nested),
        (4, 4096, 40, true)
    );

    // Switching the public VM off makes it private; leaving an off VM
    // unchecked does not touch its visibility.
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/settings",
        "name=web2&vcpu=4&memory_gib=4&disk_gib=40&nested=on&http_port=8080",
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SEE_OTHER,
        "{}",
        text(&response)
    );
    assert_eq!(
        fx.lifecycle.calls.lock().unwrap().last().unwrap(),
        "visibility 00000000-0000-0000-0000-0000017b573f private"
    );
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/settings",
        "name=web2&vcpu=4&memory_gib=4&disk_gib=40&nested=on&http_port=8080",
    )
    .await;
    assert!(location(&response).contains("Nothing+changed"));

    // A shrink is refused before anything is applied.
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/settings",
        "name=web2&vcpu=4&memory_gib=4&disk_gib=10&public=on&http_port=8080",
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(text(&response).contains("never shrink"));

    // Bob cannot change Alice's machine: it is shared with nobody, so 404.
    fx.auth.0.lock().unwrap().replace(fx.bob.clone());
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/settings",
        "name=web2&vcpu=4&memory_gib=4&disk_gib=40&http_port=80",
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    // Alice on Bob's shared machine: 403.
    fx.auth.0.lock().unwrap().replace(fx.alice.clone());
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000000166c7/settings",
        "name=db&vcpu=1&memory_gib=1&disk_gib=10&http_port=80",
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn danger_zone_actions_and_typed_delete() {
    let fx = fixture();
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/stop",
        "",
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(location(&response).contains("Stopping+web"));
    assert_eq!(
        fx.lifecycle.calls.lock().unwrap().last().unwrap(),
        "stop 00000000-0000-0000-0000-0000017b573f"
    );

    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/delete",
        "confirm=wrong",
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(location(&response).contains("warn="));
    assert!(
        fx.store
            .data
            .lock()
            .unwrap()
            .instances
            .contains_key(&test_uuid("web"))
    );

    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/delete",
        "confirm=web",
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/?toast=Deleted+web");
    assert!(
        !fx.store
            .data
            .lock()
            .unwrap()
            .instances
            .contains_key(&test_uuid("web"))
    );
}

#[tokio::test]
async fn sharing_from_the_settings_page() {
    let fx = fixture();
    let body = text(
        &get(
            &fx.pages,
            "/vm/00000000-0000-0000-0000-0000017b573f/sharing",
        )
        .await,
    );
    assert!(body.contains("This VM has not been shared yet."));
    assert!(body.contains("data-value=\"bob\""), "bob is suggested");
    assert!(!body.contains("data-value=\"alice\""), "the owner is not");
    // Typed text works without a pick (and without JavaScript).
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/shares",
        "user=&user_text=bob",
    )
    .await;
    assert!(location(&response).contains("Shared+with+bob"));
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/shares/bob/remove",
        "",
    )
    .await;
    assert!(location(&response).contains("Revoked+bob"));
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/shares",
        "user=bob",
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(location(&response).contains("Shared+with+bob"));
    let body = text(
        &get(
            &fx.pages,
            "/vm/00000000-0000-0000-0000-0000017b573f/sharing",
        )
        .await,
    );
    assert!(body.contains("/vm/00000000-0000-0000-0000-0000017b573f/shares/bob/remove"));
    assert!(
        !body.contains("data-value=\"bob\""),
        "shared users drop out of the suggestions"
    );
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/shares",
        "user=nobody",
    )
    .await;
    assert!(location(&response).contains("warn=no+user+named+nobody"));
    let response = post(
        &fx.pages,
        "/vm/00000000-0000-0000-0000-0000017b573f/shares/bob/remove",
        "",
    )
    .await;
    assert!(location(&response).contains("Revoked+bob"));
}

#[tokio::test]
async fn operator_settings_pages() {
    let fx = fixture();
    let response = get(&fx.pages, "/settings").await;
    assert_eq!(response.status, StatusCode::OK);
    let body = text(&response);
    assert!(body.contains("alice") && body.contains("bob"));
    assert!(body.contains("Provisioned memory"));
    let response = get(&fx.pages, "/settings/configuration").await;
    assert_eq!(response.status, StatusCode::OK);
    let body = text(&response);
    assert!(body.contains("bento.db"), "{body}");
    assert!(!body.contains("OCI"));
    // Bob is not an operator.
    fx.auth.0.lock().unwrap().replace(fx.bob.clone());
    let response = get(&fx.pages, "/settings").await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(location(&response), "/settings/account");
    assert_eq!(
        get(&fx.pages, "/settings/configuration").await.status,
        StatusCode::FORBIDDEN
    );
    // The account tab is for everyone, and shows only its own tab to Bob.
    let body = text(&get(&fx.pages, "/settings/account").await);
    assert!(body.contains("bob@example.com"));
    assert!(!body.contains("href=\"/settings/configuration\""));
}

#[tokio::test]
async fn account_page_and_keys() {
    let fx = fixture();
    let response = get(&fx.pages, "/account").await;
    assert_eq!(response.status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(location(&response), "/settings/account");
    let response = get(&fx.pages, "/settings/account").await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(text(&response).contains("ssh bento.example ls"));
    let response = post(
        &fx.pages,
        "/settings/account/keys",
        "public_key=not+a+key&comment=",
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    let key =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGb1wnTMwbA4iywOr0SEe8k5AvVkQYCJ4Nk3E7AeHA3O laptop";
    let response = post(
        &fx.pages,
        "/settings/account/keys",
        &format!("public_key={}&comment=", key.replace(' ', "+")),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SEE_OTHER,
        "{}",
        text(&response)
    );
    // The same key again is refused, and the page says why.
    let response = post(
        &fx.pages,
        "/settings/account/keys",
        &format!("public_key={}&comment=", key.replace(' ', "+")),
    )
    .await;
    assert_eq!(response.status, StatusCode::CONFLICT);
    assert!(text(&response).contains("already registered"));
    let body = text(&get(&fx.pages, "/settings/account").await);
    assert!(body.contains("laptop"));
    assert!(body.contains("/settings/account/keys/1/remove"));
    let response = post(&fx.pages, "/settings/account/keys/1/remove", "").await;
    assert!(location(&response).contains("Key+removed"));
}

#[tokio::test]
async fn signed_out_requests_get_a_link_or_a_redirect_header() {
    let fx = fixture();
    fx.auth.0.lock().unwrap().take();
    let response = get(&fx.pages, "/").await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert!(text(&response).contains("Sign in again"));
    assert!(response.headers.get("hx-redirect").is_none());
    let response = send(&fx.pages, Method::GET, "/fragments/instances", "", true).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_eq!(response.headers["hx-redirect"], "/");
}

#[test]
fn formatting_helpers() {
    use super::{cooldown_text, gib, mib, pct, urlencode};
    assert_eq!(mib(512), "512 MiB");
    assert_eq!(mib(1024), "1 GiB");
    assert_eq!(mib(1536), "1.5 GiB");
    assert_eq!(gib(82.8), "82.8 GiB");
    assert_eq!(gib(20.0), "20 GiB");
    assert_eq!(pct(27.6), "28%");
    assert_eq!(cooldown_text(90), "2 min");
    assert_eq!(cooldown_text(7200), "2 h");
    assert_eq!(
        urlencode("Saved resources, port"),
        "Saved+resources%2C+port"
    );
}

/// Writes every page to `$BENTO_PAGE_DUMP` for a visual review outside
/// the test run. Skipped unless the variable is set.
#[tokio::test]
async fn dump_pages_for_preview() {
    let Ok(dir) = std::env::var("BENTO_PAGE_DUMP") else {
        return;
    };
    let fx = fixture();
    {
        let mut data = fx.store.data.lock().unwrap();
        seed_images(&mut data);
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
    let pages = [
        ("home.html", "/?toast=Created+web"),
        ("new.html", "/new"),
        ("vm.html", "/vm/00000000-0000-0000-0000-0000017b573f"),
        (
            "vm_settings.html",
            "/vm/00000000-0000-0000-0000-0000017b573f/settings",
        ),
        (
            "vm_sharing.html",
            "/vm/00000000-0000-0000-0000-0000017b573f/sharing",
        ),
        (
            "vm_danger.html",
            "/vm/00000000-0000-0000-0000-0000017b573f/danger",
        ),
        (
            "vm_terminal.html",
            "/vm/00000000-0000-0000-0000-0000017b573f/terminal",
        ),
        ("settings.html", "/settings"),
        ("configuration.html", "/settings/configuration"),
        ("account.html", "/settings/account"),
        ("host.json", "/metrics/host.json?window=3600"),
        (
            "vm.json",
            "/vm/00000000-0000-0000-0000-0000017b573f/metrics.json?window=3600",
        ),
    ];
    std::fs::create_dir_all(&dir).unwrap();
    for (file, path) in pages {
        let response = get(&fx.pages, path).await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "{path}: {}",
            text(&response)
        );
        std::fs::write(format!("{dir}/{file}"), &response.body).unwrap();
    }
}

/// Serves the pages and the dashboard assets over the fakes on
/// `$BENTO_DEV_PORT`, for driving a browser at the real templates during
/// development. Skipped unless the variable is set; runs until killed.
#[tokio::test]
async fn dev_server() {
    let Ok(port) = std::env::var("BENTO_DEV_PORT") else {
        return;
    };
    let fx = fixture();
    seed_demo(&fx);
    // Browser checks need a real error page over the fake lifecycle.
    if std::env::var("BENTO_DEV_CREATE_ERROR").as_deref() == Ok("no-placement") {
        *fx.lifecycle.failure.lock().unwrap() = Some(crate::tests::Failure::NoPlacement);
    }
    {
        let mut data = fx.store.data.lock().unwrap();
        seed_images(&mut data);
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
    // The sign-in page is normally served by the gate, which this server
    // has no use for; it is mounted here so it can be looked at.
    let app = fx.pages.merge(bento_dashboard::router()).route(
        "/dev/sign-in",
        axum::routing::get(|| async {
            super::html(
                StatusCode::OK,
                bento_auth::sign_in_page(Some("id.foid.space"), "bento.foid.space"),
            )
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
            created_at: now - Duration::days(4),
        }],
    );
}

/// A WebSocket handshake for the web terminal, without the upgrade: the
/// checks of SPEC 17.6 answer before it.
async fn terminal_handshake(app: &Router, path: &str, origin: Option<&str>) -> StatusCode {
    let mut builder = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==");
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    app.clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn the_terminal_socket_refuses_another_origin_and_a_stranger() {
    let fx = fixture();
    let path = "/vm/00000000-0000-0000-0000-0000017b573f/terminal/ws";
    // A page on an instance subdomain is same-site and carries the cookie,
    // so only the Origin header keeps it out (SPEC 17.6 step 2).
    for origin in [
        None,
        Some("https://web.bento.example"),
        Some("http://bento.example"),
    ] {
        assert_eq!(
            terminal_handshake(&fx.pages, path, origin).await,
            StatusCode::FORBIDDEN,
            "{origin:?}"
        );
    }
    *fx.auth.0.lock().unwrap() = Some(fx.bob.clone());
    assert_eq!(
        terminal_handshake(&fx.pages, path, Some("https://bento.example")).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        terminal_handshake(
            &fx.pages,
            "/vm/00000000-0000-0000-0000-000173c19bb1/terminal/ws",
            Some("https://bento.example")
        )
        .await,
        StatusCode::NOT_FOUND
    );
    assert!(fx.console.attached.lock().unwrap().is_empty());
}

mod terminal_socket {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    use super::*;

    type Socket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        address
    }

    async fn open(address: &str, path: &str) -> Socket {
        let mut request = format!("ws://{address}{path}")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(header::ORIGIN, "https://bento.example".parse().unwrap());
        tokio_tungstenite::connect_async(request).await.unwrap().0
    }

    /// Reads binary frames until `want` has arrived.
    async fn read_until(socket: &mut Socket, want: &str) -> String {
        let mut seen = String::new();
        while !seen.contains(want) {
            match socket.next().await {
                Some(Ok(Message::Binary(bytes))) => seen.push_str(&String::from_utf8_lossy(&bytes)),
                other => panic!("waiting for {want:?} after {seen:?}, got {other:?}"),
            }
        }
        seen
    }

    async fn close_of(socket: &mut Socket) -> (CloseCode, String) {
        loop {
            match socket.next().await {
                Some(Ok(Message::Close(Some(frame)))) => {
                    return (frame.code, frame.reason.to_string());
                }
                Some(Ok(Message::Binary(_))) => {}
                other => panic!("expected a close frame, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn keyboard_resize_and_exit_cross_the_socket() {
        let fx = fixture();
        let address = serve(fx.pages.clone()).await;
        let mut socket = open(
            &address,
            "/vm/00000000-0000-0000-0000-0000017b573f/terminal/ws?cols=5000&rows=30",
        )
        .await;

        read_until(&mut socket, "hello from web").await;
        socket.send(Message::binary(&b"ls\r"[..])).await.unwrap();
        read_until(&mut socket, "ls\r").await;
        socket
            .send(Message::text(r#"{"type":"resize","cols":120,"rows":40}"#))
            .await
            .unwrap();
        read_until(&mut socket, "size 120x40").await;
        socket.send(Message::binary(&b"exit"[..])).await.unwrap();
        assert_eq!(
            close_of(&mut socket).await,
            (CloseCode::Normal, "exit 3".to_owned())
        );

        let attached = fx.console.attached.lock().unwrap().clone();
        assert_eq!(
            attached,
            [(
                test_uuid("web"),
                crate::TerminalSize {
                    cols: 1000,
                    rows: 30
                },
                false
            )]
        );
    }

    #[tokio::test]
    async fn an_open_terminal_closes_when_the_share_is_removed() {
        // Alice reads the VM `db` through a share (SPEC 17.6).
        let fx = fixture();
        let address = serve(fx.pages.clone()).await;
        let mut socket = open(
            &address,
            "/vm/00000000-0000-0000-0000-0000000166c7/terminal/ws?start=1",
        )
        .await;
        read_until(&mut socket, "hello from db").await;

        fx.store
            .data
            .lock()
            .unwrap()
            .shares
            .remove(&test_uuid("db"));
        assert_eq!(
            close_of(&mut socket).await,
            (CloseCode::Policy, "access ended".to_owned())
        );
    }

    #[tokio::test]
    async fn an_open_terminal_closes_when_the_session_ends() {
        let fx = fixture();
        let address = serve(fx.pages.clone()).await;
        let mut socket = open(
            &address,
            "/vm/00000000-0000-0000-0000-0000017b573f/terminal/ws",
        )
        .await;
        read_until(&mut socket, "hello from web").await;

        *fx.auth.0.lock().unwrap() = None;
        assert_eq!(
            close_of(&mut socket).await,
            (CloseCode::Policy, "access ended".to_owned())
        );
    }

    #[tokio::test]
    async fn a_stopped_vm_starts_only_when_the_page_asks() {
        // Alice holds a share on the stopped VM `db`.
        let fx = fixture();
        let address = serve(fx.pages.clone()).await;

        let mut socket = open(
            &address,
            "/vm/00000000-0000-0000-0000-0000000166c7/terminal/ws",
        )
        .await;
        assert_eq!(
            close_of(&mut socket).await,
            (
                CloseCode::Library(crate::pages::terminal::CLOSE_NOT_RUNNING),
                "the VM is not running".to_owned()
            )
        );

        let mut socket = open(
            &address,
            "/vm/00000000-0000-0000-0000-0000000166c7/terminal/ws?start=1",
        )
        .await;
        read_until(&mut socket, "hello from db").await;
        let starts: Vec<bool> = fx
            .console
            .attached
            .lock()
            .unwrap()
            .iter()
            .map(|(_, _, start)| *start)
            .collect();
        assert_eq!(starts, [false, true]);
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

#[tokio::test]
async fn new_form_offers_arch_only_for_a_mixed_fleet() {
    let fx = fixture();
    seed_images(&mut fx.store.data.lock().unwrap());
    let body = text(&get(&fx.pages, "/new").await);
    assert!(!body.contains("arch-select"), "one architecture: no select");
    assert!(body.contains("debian-13"));
    assert!(!body.contains("web-os"), "retired images are not offered");

    fx.store.data.lock().unwrap().fleet_arches =
        vec![bento_types::Arch::X86_64, bento_types::Arch::Aarch64];
    let body = text(&get(&fx.pages, "/new").await);
    assert!(body.contains("arch-select"));
    assert!(body.contains("data-value=\"aarch64\""));
    assert!(body.contains("name=\"arch\""));

    let response = post(
        &fx.pages,
        "/new",
        "name=arm&image=debian-13&arch=aarch64&vcpu=1&memory_gib=1&disk_gib=10",
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SEE_OTHER,
        "{}",
        text(&response)
    );
    let response = post(
        &fx.pages,
        "/new",
        "name=anyarch&image=debian-13&arch=&vcpu=1&memory_gib=1&disk_gib=10",
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SEE_OTHER,
        "{}",
        text(&response)
    );
    let response = post(
        &fx.pages,
        "/new",
        "name=odd&image=debian-13&arch=sparc&vcpu=1&memory_gib=1&disk_gib=10",
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        *fx.lifecycle.created_arches.lock().unwrap(),
        vec![Some(bento_types::Arch::Aarch64), None]
    );
}

#[tokio::test]
async fn configuration_lists_images_per_architecture() {
    let fx = fixture();
    seed_images(&mut fx.store.data.lock().unwrap());
    let body = text(&get(&fx.pages, "/settings/configuration").await);
    assert!(body.contains("aarch64"));
    assert!(body.contains("debian-13-arm64.qcow2"));
    assert!(body.contains("runner-a.example.org"));
    assert!(body.contains("no (trust on first use)"));
    assert!(body.contains("(retired)"));
}
