//! What a signed-out visitor to the base domain gets (SPEC 13, 17).
//!
//! The dashboard bundle assumes a session, so a request that would reach it is
//! intercepted here. A visitor already signed in to the identity provider gets
//! one silent `prompt=none` probe: the provider answers with a code, or with
//! `login_required` and the splash follows. Two short-lived cookies hold the
//! outcome so a signed-out visitor is sent to the provider once, not on every
//! page load.

use http::header::HeaderValue;
use http::{HeaderMap, StatusCode};

use crate::session::host_cookie;
use crate::{Service, append_cookie, cookie_value, html_response, redirect_response};

/// Set while a silent probe is out, so the callback treats a refusal as the
/// expected answer.
pub(crate) const SILENT_COOKIE_NAME: &str = "bento_sso_silent";

/// Set once a probe came back empty-handed.
pub(crate) const PROBED_COOKIE_NAME: &str = "bento_sso_probed";

/// How long a fruitless probe is remembered: long enough that a reload does not
/// bounce off the provider again, short enough that signing in elsewhere is
/// noticed on the next visit.
const PROBE_INTERVAL_SECONDS: i64 = 10 * 60;

/// Where a signed-out visitor stands with the silent probe. The two cookies
/// carry it between requests.
///
/// | state | cookies | next |
/// | --- | --- | --- |
/// | `Untried` | none | `InFlight` on a browser page request |
/// | `InFlight` | silent | `Declined` when the provider refuses; a session when it agrees |
/// | `Declined` | probed | `Untried` after a login; stays on logout |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Probe {
    Untried,
    InFlight,
    Declined,
}

impl Probe {
    pub(crate) fn from_headers(headers: &HeaderMap) -> Self {
        if cookie_value(headers, SILENT_COOKIE_NAME).is_some_and(|value| value == "1") {
            Self::InFlight
        } else if cookie_value(headers, PROBED_COOKIE_NAME).is_some() {
            Self::Declined
        } else {
            Self::Untried
        }
    }

    /// The state after a landing request that starts a probe, or `None` when
    /// the visitor gets the splash instead.
    fn start(self, probe_possible: bool) -> Option<Self> {
        (self == Self::Untried && probe_possible).then_some(Self::InFlight)
    }

    /// The state after the provider says nobody is signed in.
    pub(crate) fn refused(self) -> Self {
        Self::Declined
    }

    /// Adds the cookies that hold this state.
    pub(crate) fn write(self, response: &mut crate::HttpResponse) {
        let (silent, probed) = match self {
            Self::Untried => (false, false),
            Self::InFlight => (true, false),
            Self::Declined => (false, true),
        };
        append_cookie(response, flag_cookie(SILENT_COOKIE_NAME, silent));
        append_cookie(response, flag_cookie(PROBED_COOKIE_NAME, probed));
    }
}

impl Service {
    /// Decides whether a request may reach the dashboard bundle. `Some` is the
    /// response to send instead; `None` serves the dashboard.
    pub async fn dashboard_gate(&self, headers: &HeaderMap) -> Option<crate::HttpResponse> {
        if self.session_from_headers(headers).await.is_some() {
            return None;
        }
        // A crawler or `curl` gains nothing from the provider and would never
        // keep the cookie that stops the next probe.
        let probe_possible = self.oidc().is_some() && accepts_html(headers);
        if let Some(state) = Probe::from_headers(headers).start(probe_possible) {
            return Some(self.silent_login_response(state));
        }
        Some(html_response(StatusCode::OK, self.splash_page()))
    }

    /// Starts a `prompt=none` request on the normal flow's state and nonce
    /// cookies, so the callback validates it like a login the visitor asked for.
    fn silent_login_response(&self, state: Probe) -> crate::HttpResponse {
        let Some(oidc) = self.oidc() else {
            return html_response(StatusCode::OK, self.splash_page());
        };
        let oauth = &oidc.exchanger;
        let flow_state = crate::random_token();
        let nonce = crate::random_token();
        let mut response = redirect_response(&oauth.auth_code_url_silent(&flow_state, &nonce));
        crate::oidc::attach_flow_cookies(&mut response, &flow_state, &nonce, "/");
        state.write(&mut response);
        response
    }

    /// The sign-in page. It carries its own styling because it is served
    /// without a session.
    pub(crate) fn splash_page(&self) -> String {
        crate::page::sign_in_page(self.provider_name.as_deref(), &self.base_domain)
    }

    /// The splash for a refused probe, with the cookies that stop a repeat.
    pub(crate) fn probe_failed_response(&self) -> crate::HttpResponse {
        let mut response = html_response(StatusCode::OK, self.splash_page());
        Probe::InFlight.refused().write(&mut response);
        response
    }
}

fn flag_cookie(name: &str, set: bool) -> HeaderValue {
    if set {
        host_cookie(name, "1", PROBE_INTERVAL_SECONDS)
    } else {
        host_cookie(name, "", -1)
    }
}

/// Whether a browser is asking for a page. No `Accept` header means no.
fn accepts_html(headers: &HeaderMap) -> bool {
    headers
        .get(http::header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/html"))
}

/// Whether the request is for a built asset rather than a page. Assets carry
/// no session meaning and are served to anyone; gating them would put HTML in
/// front of a request for JavaScript.
pub fn is_dashboard_asset(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_some_and(|segment| segment.contains('.'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::splash;
    use crate::test_support::{
        FakeClock, TEST_EPOCH, new_oidc_service, new_oidc_service_with_signups, new_test_service,
    };
    use bento_types::UserId;
    use http::header::{ACCEPT, COOKIE, LOCATION, SET_COOKIE};

    #[test]
    fn probe_transitions() {
        assert_eq!(Probe::Untried.start(true), Some(Probe::InFlight));
        assert_eq!(Probe::Untried.start(false), None);
        assert_eq!(Probe::InFlight.start(true), None);
        assert_eq!(Probe::Declined.start(true), None);
        assert_eq!(Probe::InFlight.refused(), Probe::Declined);
    }

    #[test]
    fn probe_state_round_trips_through_its_cookies() {
        for state in [Probe::Untried, Probe::InFlight, Probe::Declined] {
            let mut response = html_response(StatusCode::OK, String::new());
            state.write(&mut response);
            let held = cookies(&response)
                .iter()
                .filter(|cookie| !cookie.contains("Max-Age=-1"))
                .filter_map(|cookie| cookie.split(';').next().map(str::to_owned))
                .collect::<Vec<_>>()
                .join("; ");
            let mut headers = HeaderMap::new();
            if !held.is_empty() {
                headers.insert(COOKIE, HeaderValue::from_str(&held).unwrap());
            }
            assert_eq!(Probe::from_headers(&headers), state);
        }
    }

    fn browser() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("text/html,*/*;q=0.8"));
        headers
    }

    fn cookies(response: &crate::HttpResponse) -> Vec<String> {
        response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok().map(str::to_owned))
            .collect()
    }

    #[tokio::test]
    async fn a_signed_in_visitor_reaches_the_dashboard() {
        let test = new_oidc_service();
        let session = test.service.new_session(UserId(42)).await.unwrap();
        let mut headers = browser();
        headers.insert(
            COOKIE,
            HeaderValue::from_str(&format!("{}={}", crate::SESSION_COOKIE_NAME, session.id))
                .unwrap(),
        );
        assert!(test.service.dashboard_gate(&headers).await.is_none());
    }

    #[tokio::test]
    async fn a_first_visit_probes_the_provider_silently() {
        let test = new_oidc_service();
        let response = test.service.dashboard_gate(&browser()).await.unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
        let location = response.headers()[LOCATION].to_str().unwrap();
        assert!(location.starts_with("https://id.example.org/authorize"));
        // Without this the provider would show its own login form inside
        // what was meant to be an invisible check.
        assert!(location.contains("prompt=none"), "{location}");
        let set = cookies(&response);
        assert!(set.iter().any(|c| c.starts_with(SILENT_COOKIE_NAME)));
    }

    #[tokio::test]
    async fn a_visitor_the_provider_did_not_recognise_gets_the_splash_once() {
        let test = new_oidc_service();
        let refused = test.service.probe_failed_response();
        assert_eq!(refused.status(), StatusCode::OK);
        assert!(refused.body().contains("Sign in"));

        // The cookie it set must stop the next visit probing again, or
        // every page load bounces off the provider.
        let mut headers = browser();
        headers.insert(
            COOKIE,
            HeaderValue::from_str(&format!("{PROBED_COOKIE_NAME}=1")).unwrap(),
        );
        let response = test.service.dashboard_gate(&headers).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.body().contains("Sign in"));
    }

    #[tokio::test]
    async fn a_non_browser_is_never_sent_to_the_provider() {
        let test = new_oidc_service();
        // No Accept header: curl, a crawler, a health check. None of them
        // would keep the cookie that stops the probe repeating.
        let response = test
            .service
            .dashboard_gate(&HeaderMap::new())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.body().contains("bento"));
    }

    #[tokio::test]
    async fn without_oidc_the_splash_is_all_there_is() {
        let clock = FakeClock::new(TEST_EPOCH);
        let (service, _, _, _) = new_test_service(&clock);
        let response = service.dashboard_gate(&browser()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.body().contains("Sign in"));
    }

    #[tokio::test]
    async fn the_splash_shows_the_wordmark_and_names_the_provider() {
        let test = new_oidc_service_with_signups();
        let body = test.service.splash_page();
        assert!(body.contains("wordmark.png"), "{body}");
        assert!(body.contains(r#"href="/login">Sign in</a>"#));
        assert!(
            splash("Sign in with id.example", "b.example").contains(">Sign in with id.example</a>")
        );
    }

    /// Signing out of Bento leaves the provider's session alone, so a
    /// probe straight afterwards would sign the visitor back in and the
    /// logout would appear to do nothing.
    #[tokio::test]
    async fn logging_out_is_not_undone_by_the_probe() {
        let test = new_oidc_service();
        let session = test.service.new_session(UserId(42)).await.unwrap();
        let mut headers = browser();
        headers.insert(
            COOKIE,
            HeaderValue::from_str(&format!("{}={}", crate::SESSION_COOKIE_NAME, session.id))
                .unwrap(),
        );

        let response = test.service.logout_response(&headers).await;
        let held = cookies(&response)
            .iter()
            .filter_map(|cookie| cookie.split(';').next().map(str::to_owned))
            .collect::<Vec<_>>()
            .join("; ");

        let mut after = browser();
        after.insert(COOKIE, HeaderValue::from_str(&held).unwrap());
        let landing = test.service.dashboard_gate(&after).await.unwrap();
        assert_eq!(landing.status(), StatusCode::OK, "logout bounced back in");
        assert!(landing.body().contains("Sign in"));
    }

    #[test]
    fn assets_are_told_apart_from_pages() {
        for path in ["/assets/index-ab12.js", "/favicon.ico", "/a/b/style.css"] {
            assert!(is_dashboard_asset(path), "{path}");
        }
        for path in ["/", "/instances", "/instances/web"] {
            assert!(!is_dashboard_asset(path), "{path}");
        }
    }
}
