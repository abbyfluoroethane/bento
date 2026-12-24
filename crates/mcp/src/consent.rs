//! The consent step of an authorization request.
//!
//! The OAuth library asks, for each request at the authorization endpoint,
//! whether the signed-in person approved this client. It cannot ask the
//! person itself. So the first time a request arrives it is parked here
//! and the browser is sent to the dashboard's consent page. The page shows
//! the request and posts the decision back. The browser then returns to
//! the same authorization URL, and this time the answer is waiting.
//!
//! A decision is spent by the one request it was made for: it is found by
//! the account and the exact URL, and removed as it is read. Requests are
//! kept in memory. A restart of `serve` in the minute between the page and
//! the click loses them, and the person starts the connection again.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use http::{StatusCode, header};
use oauth_as::http::{ApprovalDecision, ApprovalRequest, Body, Response};
use sha2::{Digest, Sha256};

/// How long a person has to decide.
const LIFETIME: Duration = Duration::from_secs(600);
/// How long an answer waits for the browser to come back for it.
const ANSWER_LIFETIME: Duration = Duration::from_secs(60);
/// The most requests held at once. A signed-in account can open requests
/// in a loop; past this, the oldest is dropped.
const CAPACITY: usize = 1024;

/// The dashboard route that asks the person.
pub(crate) const PAGE: &str = "/authorize-app";

#[derive(Debug, Clone)]
pub(crate) struct Pending {
    fingerprint: [u8; 32],
    /// The account that was signed in when the request arrived.
    pub(crate) subject: String,
    pub(crate) client_id: String,
    pub(crate) redirect_uri: String,
    /// The authorization URL to return to once decided.
    pub(crate) return_to: String,
    created: Instant,
    /// When the request, or its answer, stops being usable.
    expires: Instant,
    decision: Option<bool>,
}

#[derive(Default)]
pub(crate) struct Consents {
    pending: Mutex<HashMap<String, Pending>>,
}

fn fingerprint(subject: &str, uri: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update((subject.len() as u64).to_be_bytes());
    hasher.update(subject.as_bytes());
    hasher.update(uri.as_bytes());
    hasher.finalize().into()
}

fn see_other(location: &str) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::SEE_OTHER;
    if let Ok(value) = header::HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

impl Consents {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The library's question. Approves or denies if the person has
    /// answered this request, and otherwise sends them to be asked.
    pub(crate) fn decide(&self, request: &ApprovalRequest<'_>) -> ApprovalDecision {
        let return_to = request.uri.to_string();
        let print = fingerprint(request.subject, &return_to);
        let mut pending = self.lock();
        let now = Instant::now();
        pending.retain(|_, entry| now < entry.expires);

        let found = pending
            .iter()
            .find(|(_, entry)| entry.fingerprint == print)
            .map(|(id, entry)| (id.clone(), entry.decision));
        match found {
            Some((id, Some(approved))) => {
                pending.remove(&id);
                if approved {
                    ApprovalDecision::Approve
                } else {
                    ApprovalDecision::Deny
                }
            }
            Some((id, None)) => ApprovalDecision::Respond(Box::new(see_other(&page(&id)))),
            None => {
                if pending.len() >= CAPACITY {
                    let oldest = pending
                        .iter()
                        .min_by_key(|(_, entry)| entry.created)
                        .map(|(id, _)| id.clone());
                    if let Some(oldest) = oldest {
                        pending.remove(&oldest);
                    }
                }
                let id = uuid::Uuid::new_v4().simple().to_string();
                pending.insert(
                    id.clone(),
                    Pending {
                        fingerprint: print,
                        subject: request.subject.to_owned(),
                        client_id: request.client_id.as_str().to_owned(),
                        redirect_uri: request.redirect_uri.to_owned(),
                        return_to,
                        created: now,
                        expires: now + LIFETIME,
                        decision: None,
                    },
                );
                ApprovalDecision::Respond(Box::new(see_other(&page(&id))))
            }
        }
    }

    /// The request the page is asking about, for the account that made it.
    /// Another account is told there is no such request.
    pub(crate) fn get(&self, id: &str, subject: &str) -> Option<Pending> {
        let pending = self.lock();
        pending
            .get(id)
            .filter(|entry| entry.subject == subject && Instant::now() < entry.expires)
            .filter(|entry| entry.decision.is_none())
            .cloned()
    }

    /// Records the person's answer and returns the URL to go back to.
    pub(crate) fn answer(&self, id: &str, subject: &str, approve: bool) -> Option<String> {
        let mut pending = self.lock();
        let entry = pending
            .get_mut(id)
            .filter(|entry| entry.subject == subject && Instant::now() < entry.expires)
            .filter(|entry| entry.decision.is_none())?;
        entry.decision = Some(approve);
        // The answer waits only as long as a redirect takes.
        entry.expires = Instant::now() + ANSWER_LIFETIME;
        Some(entry.return_to.clone())
    }
}

fn page(id: &str) -> String {
    format!("{PAGE}?request={id}")
}
