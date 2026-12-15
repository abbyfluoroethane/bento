use axum::body::Body;
use axum::extract::{Extension, Path as AxumPath, State};
use axum::http::{HeaderValue, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bento_types::{Access, SshKey, User, UserId};
use russh::keys::{HashAlg, PublicKey};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{
    AppState, HandlerError, StatusError, UsageJson, decode_json, error_response, is_not_found,
    json_response, owned_instance, rfc3339,
};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ShareJson {
    pub(crate) user: String,
    pub(crate) level: Access,
    pub(crate) created_at: String,
}

/// Who an instance is shared with (SPEC 13.6).
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SharesJson {
    /// The level every account holds, or `null` when it is not shared with
    /// everyone.
    pub(crate) everyone: Option<Access>,
    pub(crate) users: Vec<ShareJson>,
}

pub(crate) async fn list_shares(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
) -> Result<Response, HandlerError> {
    let instance = owned_instance(&state, &uuid, &user).await?;
    let shares = state.0.store.shares_for(instance.uuid).await?;
    let mut users = Vec::with_capacity(shares.len());
    for share in shares {
        let name = state
            .0
            .store
            .user_by_id(share.user_id)
            .await
            .map(|user| user.name)
            .unwrap_or_default();
        users.push(ShareJson {
            user: name,
            level: share.level,
            created_at: rfc3339(share.created_at),
        });
    }
    users.sort_by(|left, right| left.user.cmp(&right.user));
    Ok(json_response(
        StatusCode::OK,
        &SharesJson {
            everyone: state.0.store.everyone_share(instance.uuid).await?,
            users,
        },
    ))
}

/// What a share granted before levels existed, for a request that names
/// none (SPEC 13.6).
fn default_level() -> Access {
    Access::Connect
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShareRequest {
    user: String,
    #[serde(default = "default_level")]
    level: Access,
}

/// Shares an instance with a user, or changes the level of the share that
/// user has. Only the owner may (SPEC 13.6).
pub(crate) async fn add_share(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
    request: Request<Body>,
) -> Result<Response, HandlerError> {
    let instance = owned_instance(&state, &uuid, &user).await?;
    let request: ShareRequest = decode_json(request).await?;
    let target = match state.0.store.user_by_name(&request.user).await {
        Ok(target) => target,
        Err(error) if is_not_found(&error) => {
            return Err(StatusError::new(
                StatusCode::NOT_FOUND,
                format!("no user named {}", request.user),
            )
            .into());
        }
        Err(error) => return Err(error.into()),
    };
    if target.id == user.id {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            "you already own this instance",
        ));
    }
    state
        .0
        .store
        .add_share(instance.uuid, target.id, request.level)
        .await?;
    Ok(json_response(
        StatusCode::CREATED,
        &ShareJson {
            user: target.name,
            level: request.level,
            created_at: String::new(),
        },
    ))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EveryoneRequest {
    /// The level for every account, or `null` to stop sharing with
    /// everyone.
    level: Option<Access>,
}

/// Sets what every account on this deployment may do with an instance, or
/// ends that. Only the owner may (SPEC 13.6).
pub(crate) async fn set_everyone_share(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
    request: Request<Body>,
) -> Result<Response, HandlerError> {
    let instance = owned_instance(&state, &uuid, &user).await?;
    let request: EveryoneRequest = decode_json(request).await?;
    state
        .0
        .store
        .set_everyone_share(instance.uuid, request.level)
        .await?;
    Ok(json_response(
        StatusCode::OK,
        &EveryoneRequest {
            level: request.level,
        },
    ))
}

/// Every account name, sorted, for the picker on the sharing page. Any
/// signed-in user may read it: a share names a user, so a user must be
/// able to find one. It carries names only (SPEC 13.6).
pub(crate) async fn list_user_names(
    State(state): State<AppState>,
    Extension(_user): Extension<User>,
) -> Result<Response, HandlerError> {
    let names: Vec<String> = state
        .0
        .store
        .users()
        .await?
        .into_iter()
        .map(|user| user.name)
        .collect();
    Ok(json_response(StatusCode::OK, &names))
}

pub(crate) async fn remove_share(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath((uuid, target_name)): AxumPath<(String, String)>,
) -> Result<Response, HandlerError> {
    let instance = owned_instance(&state, &uuid, &user).await?;
    let target = match state.0.store.user_by_name(&target_name).await {
        Ok(target) => target,
        Err(error) if is_not_found(&error) => {
            return Err(StatusError::new(
                StatusCode::NOT_FOUND,
                format!("no user named {target_name}"),
            )
            .into());
        }
        Err(error) => return Err(error.into()),
    };
    state.0.store.remove_share(instance.uuid, target.id).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct UserJson {
    pub(crate) id: UserId,
    pub(crate) name: String,
    pub(crate) email: String,
    pub(crate) created_at: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct WhoamiResponse {
    pub(crate) user: UserJson,
    pub(crate) usage: UsageJson,
    pub(crate) operator: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) db_path: Option<String>,
    /// The control plane's domain, for the `ssh` hints a client shows.
    pub(crate) base_domain: String,
    /// The domain instances publish under, for `name.<domain>` URLs
    /// (SPEC 10.1).
    pub(crate) instance_domain: String,
}

pub(crate) fn is_operator(state: &AppState, user: &User) -> bool {
    state.0.operators.contains(&user.name)
}

pub(crate) async fn handle_whoami(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
) -> Result<Response, HandlerError> {
    let usage = state.0.store.usage_for(user.id).await?;
    let operator = is_operator(&state, &user);
    Ok(json_response(
        StatusCode::OK,
        &WhoamiResponse {
            user: UserJson {
                id: user.id,
                name: user.name,
                email: user.email,
                created_at: rfc3339(user.created_at),
            },
            usage: usage.into(),
            operator,
            db_path: operator.then(|| state.0.db_path.clone()),
            base_domain: state.0.base_domain.clone(),
            instance_domain: state.0.instance_domain.clone(),
        },
    ))
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ImageJson {
    pub(crate) name: String,
    /// An image with no source: existing instances keep working, but it
    /// cannot back a new one (SPEC 7.1).
    pub(crate) retired: bool,
    pub(crate) arches: Vec<bento_types::ArchStatus>,
}

pub(crate) async fn list_images(
    State(state): State<AppState>,
    Extension(_user): Extension<User>,
) -> Result<Response, HandlerError> {
    let response: Vec<ImageJson> = state
        .0
        .store
        .image_status()
        .await?
        .into_iter()
        .map(|status| ImageJson {
            retired: status.arches.is_empty(),
            name: status.name,
            arches: status.arches,
        })
        .collect();
    Ok(json_response(StatusCode::OK, &response))
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SshKeyJson {
    pub(crate) id: i64,
    pub(crate) fingerprint: String,
    pub(crate) comment: String,
    pub(crate) public_key: String,
    pub(crate) created_at: String,
}

impl From<SshKey> for SshKeyJson {
    fn from(key: SshKey) -> Self {
        Self {
            id: key.id,
            fingerprint: key.fingerprint,
            comment: key.comment,
            public_key: key.public_key,
            created_at: rfc3339(key.created_at),
        }
    }
}

pub(crate) async fn list_ssh_keys(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
) -> Result<Response, HandlerError> {
    let keys = state.0.store.ssh_keys_for_user(user.id).await?;
    Ok(json_response(
        StatusCode::OK,
        &keys.into_iter().map(SshKeyJson::from).collect::<Vec<_>>(),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AddSshKeyRequest {
    public_key: String,
    #[serde(default)]
    comment: String,
}

pub(crate) async fn add_ssh_key(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    request: Request<Body>,
) -> Result<Response, HandlerError> {
    let request: AddSshKeyRequest = decode_json(request).await?;
    let Ok(public_key) = PublicKey::from_openssh(&request.public_key) else {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            "not a valid SSH public key",
        ));
    };
    let comment = if request.comment.is_empty() {
        public_key.comment().to_string()
    } else {
        request.comment
    };
    let fingerprint = public_key.fingerprint(HashAlg::Sha256).to_string();
    let id = state
        .0
        .store
        .add_ssh_key(user.id, &request.public_key, &fingerprint, &comment)
        .await?;
    Ok(json_response(
        StatusCode::CREATED,
        &SshKeyJson {
            id,
            fingerprint,
            comment,
            public_key: request.public_key,
            created_at: String::new(),
        },
    ))
}

pub(crate) async fn delete_ssh_key(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, HandlerError> {
    let Ok(id) = id.parse::<i64>() else {
        return Ok(error_response(StatusCode::BAD_REQUEST, "bad key id"));
    };
    state.0.store.delete_ssh_key(user.id, id).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Serves a consistent database snapshot (SPEC 16.3). The store writes it
/// through SQLite's backup mechanism — never a file copy, which is unsafe
/// under WAL — into a temporary directory removed after the response is built.
pub(crate) async fn dump_db(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
) -> Result<Response, HandlerError> {
    if !is_operator(&state, &user) {
        return Ok(error_response(StatusCode::FORBIDDEN, "operator only"));
    }
    let directory = tempfile::Builder::new()
        .prefix("bento-dump-")
        .tempdir()
        .map_err(|error| HandlerError::from(crate::BackendError::other(error)))?;
    let destination = directory.path().join("bento.db");
    state.0.store.dump_db(&destination).await?;
    let bytes = tokio::fs::read(&destination)
        .await
        .map_err(|error| HandlerError::from(crate::BackendError::other(error)))?;
    let content_length = bytes.len();
    let timestamp = OffsetDateTime::now_utc()
        .format(time::macros::format_description!(
            "[year][month][day]T[hour][minute][second]Z"
        ))
        .expect("current UTC time formats");
    let disposition = format!("attachment; filename=\"bento-{timestamp}.db\"");
    let mut response = bytes.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.sqlite3"),
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&content_length.to_string()).expect("body length is a valid header"),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition).expect("generated disposition is valid"),
    );
    Ok(response)
}
