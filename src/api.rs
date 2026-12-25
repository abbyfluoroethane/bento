//! The HTTP API. Everything that changes Bento goes through it: the
//! dashboard, the SSH command line, and the MCP connector are its clients, so
//! a rule here holds for all of them.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::Auth;
use crate::config::Config;
use crate::error::{Refusal, Result, not_found, refuse};
use crate::fleet::Fleet;
use crate::metrics::{Metrics, Series};
use crate::ssh::guest::Guests;
use crate::store::{Store, Usage};
use crate::types::{Access, Arch, StopResult, Time, User, Visibility, Vm, VmId, random_token};
use crate::vms::{Resize, Spec, Vms};

pub struct App {
    pub config: Arc<Config>,
    pub store: Arc<Store>,
    pub fleet: Arc<Fleet>,
    pub metrics: Arc<Metrics>,
    pub vms: Arc<Vms>,
    pub auth: Arc<Auth>,
    pub guests: Guests,
}

type Shared = State<Arc<App>>;
type Answer<T = Response> = std::result::Result<T, Error>;

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/api/whoami", get(whoami))
        .route("/api/instances", get(list).post(create))
        .route("/api/instances/{vm}", get(show).delete(remove))
        .route("/api/instances/{vm}/start", post(start))
        .route("/api/instances/{vm}/stop", post(stop))
        .route("/api/instances/{vm}/restart", post(restart))
        .route("/api/instances/{vm}/wake", post(wake))
        .route("/api/instances/{vm}/rename", post(rename))
        .route("/api/instances/{vm}/copy", post(copy))
        .route("/api/instances/{vm}/resize", post(resize))
        .route("/api/instances/{vm}/port", post(set_port))
        .route("/api/instances/{vm}/visibility", post(set_visibility))
        .route("/api/instances/{vm}/metrics", get(vm_metrics))
        .route("/api/instances/{vm}/shares", get(shares).post(share))
        .route("/api/instances/{vm}/shares/{user}", delete(unshare))
        .route("/api/instances/{vm}/everyone", put(share_with_everyone))
        .route("/api/user-names", get(user_names))
        .route("/api/images", get(images))
        .route("/api/create-options", get(create_options))
        .route("/api/machines", get(machines))
        .route("/api/ssh-keys", get(ssh_keys).post(add_ssh_key))
        .route("/api/ssh-keys/{id}", delete(delete_ssh_key))
        .route("/api/users", get(users))
        .route("/api/config", get(show_config))
        .route("/api/db.sqlite", get(download_database))
        .route("/api/internal/status", get(fleet_status))
        .route("/api/internal/sync-images", post(refresh_images))
        .route("/vm/{vm}/terminal/ws", get(crate::terminal::open))
        .route("/api/{*path}", any(async || Error(not_found())))
        .with_state(app)
}

// ------------------------------------------------------------ plumbing

/// Turns an error into `{"error": "..."}`. A refusal keeps its status. A
/// fault is a 500, and the journal gets it too.
#[derive(Debug)]
pub struct Error(pub anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for Error {
    fn from(error: E) -> Self {
        Self(error.into())
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, cooldown) = match self.0.downcast_ref::<Refusal>() {
            Some(refusal) => (StatusCode::from_u16(refusal.status), refusal.cooldown_seconds),
            None => (Ok(StatusCode::INTERNAL_SERVER_ERROR), None),
        };
        let status = status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let message = format!("{:#}", self.0);
        if status.is_server_error() {
            tracing::error!("request failed: {message}");
        }
        let mut body = json!({ "error": message });
        if let Some(seconds) = cooldown {
            body["cooldown_seconds"] = seconds.into();
        }
        (status, Json(body)).into_response()
    }
}

impl FromRequestParts<Arc<App>> for User {
    type Rejection = Error;
    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Answer<Self> {
        Ok(app.auth.user(&parts.headers)?)
    }
}

/// An operator, for the pages only operators see.
struct Operator;
impl FromRequestParts<Arc<App>> for Operator {
    type Rejection = Error;
    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Answer<Self> {
        let user = app.auth.user(&parts.headers)?;
        if app.auth.is_operator(&user) {
            Ok(Self)
        } else {
            Err(refuse(403, "operator only").into())
        }
    }
}

/// A `bentod` command on this machine.
struct Internal;
impl FromRequestParts<Arc<App>> for Internal {
    type Rejection = Error;
    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Answer<Self> {
        if app.auth.is_internal(&parts.headers) { Ok(Self) } else { Err(not_found().into()) }
    }
}

/// The VM in the path. An ID with a bad shape names no VM.
impl<S: Send + Sync> FromRequestParts<S> for VmId {
    type Rejection = Error;
    async fn from_request_parts(parts: &mut Parts, state: &S) -> Answer<Self> {
        let path =
            Path::<std::collections::HashMap<String, String>>::from_request_parts(parts, state)
                .await?;
        path.get("vm").and_then(|id| id.parse().ok()).ok_or_else(|| not_found().into())
    }
}

/// A JSON body. The content type is required because a form on another site
/// cannot send it.
struct Body<T>(T);
impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = Error;
    async fn from_request(request: Request, state: &S) -> Answer<Self> {
        match Json::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => {
                let status = rejection.status();
                let status =
                    if status == StatusCode::UNPROCESSABLE_ENTITY { 400 } else { status.as_u16() };
                Err(refuse(status, format!("bad request body: {}", rejection.body_text())).into())
            }
        }
    }
}

/// Runs an action to its end, even when the browser goes away.
async fn finish<T, F>(action: F) -> Result<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
{
    tokio::spawn(action).await?
}

#[derive(Serialize)]
struct VmJson {
    #[serde(flatten)]
    vm: Vm,
    access: Access,
    shared_with_me: bool,
}

impl VmJson {
    fn new(vm: Vm, access: Access) -> Self {
        Self { vm, access, shared_with_me: access != Access::Owner }
    }
}

fn vm_json(app: &App, user: &User, id: VmId) -> Answer<Json<VmJson>> {
    let (vm, access) = app.store.authorize(user.id, id, Access::Connect)?;
    Ok(Json(VmJson::new(vm, access)))
}

// ------------------------------------------------------------------ VMs

async fn list(State(app): Shared, user: User) -> Answer<Json<Value>> {
    let vms = app.store.visible_vms(user.id)?;
    let own = vms.iter().filter(|(_, access)| *access == Access::Owner).map(|(vm, _)| vm);
    let usage = Usage::of(own);
    let vms: Vec<VmJson> = vms.into_iter().map(|(vm, access)| VmJson::new(vm, access)).collect();
    Ok(Json(json!({ "instances": vms, "usage": usage })))
}

async fn show(State(app): Shared, user: User, vm: VmId) -> Answer<Json<VmJson>> {
    vm_json(&app, &user, vm)
}

async fn create(State(app): Shared, user: User, Body(spec): Body<Spec>) -> Answer {
    let (vms, owner) = (Arc::clone(&app.vms), user.clone());
    let vm = finish(async move { vms.create(&owner, spec).await }).await?;
    Ok((StatusCode::CREATED, vm_json(&app, &user, vm.uuid)?).into_response())
}

async fn remove(State(app): Shared, user: User, vm: VmId) -> Answer<StatusCode> {
    app.store.authorize(user.id, vm, Access::Owner)?;
    let vms = Arc::clone(&app.vms);
    finish(async move { vms.delete(vm).await }).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn accepted(action: &str, vm: VmId, result: Option<StopResult>) -> Response {
    (StatusCode::ACCEPTED, Json(json!({ "action": action, "uuid": vm, "result": result })))
        .into_response()
}

async fn start(State(app): Shared, user: User, vm: VmId) -> Answer {
    app.store.authorize(user.id, vm, Access::Manage)?;
    let vms = Arc::clone(&app.vms);
    finish(async move { vms.start(vm).await }).await?;
    Ok(accepted("start", vm, None))
}

async fn stop(State(app): Shared, user: User, vm: VmId) -> Answer {
    app.store.authorize(user.id, vm, Access::Manage)?;
    let vms = Arc::clone(&app.vms);
    let result = finish(async move { vms.stop(vm).await }).await?;
    Ok(accepted("stop", vm, Some(result)))
}

async fn restart(State(app): Shared, user: User, vm: VmId) -> Answer {
    app.store.authorize(user.id, vm, Access::Manage)?;
    let vms = Arc::clone(&app.vms);
    finish(async move { vms.restart(vm).await }).await?;
    Ok(accepted("restart", vm, None))
}

/// Starts a VM for someone who may only connect to it.
async fn wake(State(app): Shared, user: User, vm: VmId) -> Answer {
    app.store.authorize(user.id, vm, Access::Connect)?;
    let vms = Arc::clone(&app.vms);
    finish(async move { vms.wake(vm).await }).await?;
    Ok(accepted("wake", vm, None))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    new_name: String,
}

async fn rename(
    State(app): Shared,
    user: User,
    vm: VmId,
    Body(body): Body<Rename>,
) -> Answer<Json<VmJson>> {
    app.store.authorize(user.id, vm, Access::Manage)?;
    app.vms.rename(vm, &body.new_name).await?;
    vm_json(&app, &user, vm)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Copy {
    name: String,
    #[serde(default)]
    disk_gib: u64,
}

async fn copy(State(app): Shared, user: User, vm: VmId, Body(body): Body<Copy>) -> Answer {
    app.store.authorize(user.id, vm, Access::Manage)?;
    let (vms, owner) = (Arc::clone(&app.vms), user.clone());
    let copy = finish(async move { vms.copy(&owner, vm, &body.name, body.disk_gib).await }).await?;
    Ok((StatusCode::CREATED, vm_json(&app, &user, copy.uuid)?).into_response())
}

async fn resize(
    State(app): Shared,
    user: User,
    vm: VmId,
    Body(size): Body<Resize>,
) -> Answer<Json<VmJson>> {
    app.store.authorize(user.id, vm, Access::Manage)?;
    let vms = Arc::clone(&app.vms);
    finish(async move { vms.resize(vm, size).await }).await?;
    vm_json(&app, &user, vm)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Port {
    port: std::num::NonZeroU16,
}

async fn set_port(
    State(app): Shared,
    user: User,
    vm: VmId,
    Body(body): Body<Port>,
) -> Answer<Json<VmJson>> {
    app.store.authorize(user.id, vm, Access::Manage)?;
    app.vms.set_port(vm, body.port.get()).await?;
    vm_json(&app, &user, vm)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetVisibility {
    visibility: Visibility,
}

async fn set_visibility(
    State(app): Shared,
    user: User,
    vm: VmId,
    Body(body): Body<SetVisibility>,
) -> Answer<Json<VmJson>> {
    app.store.authorize(user.id, vm, Access::Manage)?;
    app.vms.set_visibility(vm, body.visibility).await?;
    vm_json(&app, &user, vm)
}

// --------------------------------------------------------------- shares

async fn shares(State(app): Shared, user: User, vm: VmId) -> Answer<Json<Value>> {
    app.store.authorize(user.id, vm, Access::Owner)?;
    let everyone = app.store.everyone_share(vm)?;
    Ok(Json(json!({ "everyone": everyone, "users": app.store.shares(vm)? })))
}

fn check_level(level: Access) -> Result<()> {
    if level == Access::Owner {
        return Err(refuse(400, "a share grants visit, connect, or manage"));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShareWith {
    user: String,
    level: Option<Access>,
}

async fn share(State(app): Shared, user: User, vm: VmId, Body(body): Body<ShareWith>) -> Answer {
    app.store.authorize(user.id, vm, Access::Owner)?;
    let level = body.level.unwrap_or(Access::Connect);
    check_level(level)?;
    let target = app.store.user_named(&body.user)?;
    if target.id == user.id {
        return Err(refuse(400, "you already own this instance").into());
    }
    app.store.share(vm, target.id, level)?;
    let share = crate::store::Share { user: target.name, level, created_at: Time::now() };
    Ok((StatusCode::CREATED, Json(share)).into_response())
}

async fn unshare(
    State(app): Shared,
    user: User,
    vm: VmId,
    Path((_, name)): Path<(String, String)>,
) -> Answer<StatusCode> {
    app.store.authorize(user.id, vm, Access::Owner)?;
    app.store.unshare(vm, app.store.user_named(&name)?.id)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Everyone {
    level: Option<Access>,
}

async fn share_with_everyone(
    State(app): Shared,
    user: User,
    vm: VmId,
    Body(body): Body<Everyone>,
) -> Answer<Json<Everyone>> {
    app.store.authorize(user.id, vm, Access::Owner)?;
    body.level.map(check_level).transpose()?;
    app.store.share_with_everyone(vm, body.level)?;
    Ok(Json(body))
}

async fn user_names(State(app): Shared, _: User) -> Answer<Json<Vec<String>>> {
    Ok(Json(app.store.users()?.into_iter().map(|user| user.name).collect()))
}

// -------------------------------------------------------------- account

async fn whoami(State(app): Shared, user: User) -> Answer<Json<Value>> {
    let vms = app.store.visible_vms(user.id)?;
    let own = vms.iter().filter(|(_, access)| *access == Access::Owner).map(|(vm, _)| vm);
    let operator = app.auth.is_operator(&user);
    Ok(Json(json!({
        "usage": Usage::of(own),
        "user": user,
        "operator": operator,
        "db_path": operator.then_some(&app.config.db_path),
        "base_domain": app.config.base_domain,
        "instance_domain": app.config.instance_domain,
    })))
}

async fn ssh_keys(State(app): Shared, user: User) -> Answer {
    Ok(Json(app.store.ssh_keys(user.id)?).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddKey {
    public_key: String,
    #[serde(default)]
    comment: String,
}

async fn add_ssh_key(State(app): Shared, user: User, Body(body): Body<AddKey>) -> Answer {
    use russh::keys::ssh_key::authorized_keys::Entry;
    use russh::keys::{HashAlg, PublicKey};
    let line = body
        .public_key
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'));
    let key: PublicKey = line
        .and_then(|line| line.parse::<Entry>().ok())
        .ok_or_else(|| refuse(400, "not a valid SSH public key"))?
        .into();
    let comment = if body.comment.is_empty() { key.comment().to_string() } else { body.comment };
    let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
    let added = app.store.add_ssh_key(user.id, key.to_openssh()?.trim(), &fingerprint, &comment)?;
    Ok((StatusCode::CREATED, Json(added)).into_response())
}

async fn delete_ssh_key(State(app): Shared, user: User, Path(id): Path<i64>) -> Answer<StatusCode> {
    app.store.delete_ssh_key(user.id, id)?;
    Ok(StatusCode::NO_CONTENT)
}

// ------------------------------------------------ machines and metrics

#[derive(Deserialize)]
struct Window {
    window: Option<u64>,
}
impl Window {
    fn duration(&self) -> Duration {
        Duration::from_secs(self.window.unwrap_or(3600).clamp(60, 24 * 3600))
    }
}

async fn vm_metrics(
    State(app): Shared,
    user: User,
    id: VmId,
    Query(window): Query<Window>,
) -> Answer<Json<Value>> {
    let (vm, _) = app.store.authorize(user.id, id, Access::Connect)?;
    let usage = app.metrics.vm(id, window.duration());
    Ok(Json(json!({
        "cpu_pct": usage.cpu_pct,
        "memory_used_mib": usage.memory_used_mib,
        "memory_total_mib": vm.memory_mib,
        "storage_used_gib": usage.storage_used_gib,
        "placeholder": false,
    })))
}

#[derive(Serialize)]
struct Machine {
    host_id: i64,
    name: String,
    cpu_count: u64,
    memory_total_mib: u64,
    storage_total_gib: u64,
    storage_used_gib: f64,
    provisioned: Usage,
    cpu_pct: Series,
    memory_used_mib: Series,
    placeholder: bool,
}

async fn machines(
    State(app): Shared,
    _: User,
    Query(window): Query<Window>,
) -> Answer<Json<Vec<Machine>>> {
    let vms = app.store.vms()?;
    let machine = |host: crate::types::Host| {
        let usage = app.metrics.host(host.id, window.duration());
        Machine {
            host_id: host.id.0,
            provisioned: Usage::of(vms.iter().filter(|vm| vm.host_id == host.id)),
            name: host.name,
            cpu_count: host.cpu_count,
            memory_total_mib: host.memory_mib,
            storage_total_gib: host.storage_gib,
            storage_used_gib: usage.storage_used_gib,
            cpu_pct: usage.cpu_pct,
            memory_used_mib: usage.memory_used_mib,
            placeholder: false,
        }
    };
    Ok(Json(app.fleet.managed()?.into_iter().map(machine).collect()))
}

async fn images(State(app): Shared, _: User) -> Answer {
    Ok(Json(app.store.image_status()?).into_response())
}

async fn create_options(State(app): Shared, _: User) -> Answer<Json<Value>> {
    let images = app.store.image_status()?.into_iter().filter(|image| !image.retired);
    let mut arches: Vec<Arch> =
        app.fleet.managed()?.into_iter().filter_map(|host| host.arch).collect();
    arches.sort();
    arches.dedup();
    Ok(Json(json!({
        "images": images.map(|image| image.name).collect::<Vec<_>>(),
        "arches": arches,
        "defaults": app.config.defaults,
        "reserved_names": app.config.reserved_names,
    })))
}

// ------------------------------------------------------------ operators

async fn users(State(app): Shared, _: Operator) -> Answer<Json<Vec<Value>>> {
    let vms = app.store.vms()?;
    let hosts = app.store.hosts()?;
    let cores = |id| hosts.iter().find(|host| host.id == id).map_or(1, |host| host.cpu_count);
    let row = |user: User| {
        let (cpu_pct, memory_used_mib, storage_used_gib) = app.metrics.user(user.id, &vms, cores);
        json!({
            "operator": app.auth.is_operator(&user),
            "name": user.name,
            "email": user.email,
            "provisioned": Usage::of(vms.iter().filter(|vm| vm.owner_id == user.id)),
            "cpu_pct": cpu_pct,
            "memory_used_mib": memory_used_mib,
            "storage_used_gib": storage_used_gib,
            "placeholder": false,
        })
    };
    Ok(Json(app.store.users()?.into_iter().map(row).collect()))
}

async fn show_config(State(app): Shared, _: Operator) -> Json<Value> {
    let config = &app.config;
    Json(json!({
        "base_domain": config.base_domain,
        "instance_domain": config.instance_domain,
        "db_path": config.db_path,
        "defaults": config.defaults,
        "reserved_names": config.reserved_names,
        "operators": config.operators,
        "settings": config.settings(),
    }))
}

async fn download_database(State(app): Shared, _: Operator) -> Answer {
    // Beside the database, so that its directory's permissions protect it.
    let copy = app.config.db_path.with_extension(format!("download-{}", random_token()));
    app.store.dump(&copy)?;
    let bytes = tokio::fs::read(&copy).await;
    tokio::fs::remove_file(&copy).await?;
    let name =
        format!("attachment; filename=\"bento-{}.db\"", Time::now().to_string().replace(':', ""));
    let headers = [
        (header::CONTENT_TYPE, "application/vnd.sqlite3".to_owned()),
        (header::CONTENT_DISPOSITION, name),
    ];
    Ok((headers, bytes?).into_response())
}

/// Every machine, and where the database and its libvirt disagree.
async fn fleet_status(State(app): Shared, _: Internal) -> Answer<Json<Vec<Value>>> {
    let (all, slots) = (app.store.vms()?, app.store.slots()?);
    let mut machines = Vec::new();
    for host in app.store.hosts()? {
        let vms: Vec<&Vm> = all.iter().filter(|vm| vm.host_id == host.id).collect();
        let status = app.fleet.call::<crate::node::Status>(host.id, crate::node::Op::Status).await;
        let (error, missing, unknown) = match &status {
            Err(error) => (Some(format!("{error:#}")), vec![], vec![]),
            Ok(status) => {
                let has = |id: VmId| status.vms.iter().any(|seen| seen.id == id);
                let missing =
                    vms.iter().filter(|vm| !has(vm.uuid)).map(|vm| vm.name.clone()).collect();
                let unknown =
                    status.vms.iter().filter(|seen| !vms.iter().any(|vm| vm.uuid == seen.id));
                (host.error.clone(), missing, unknown.map(|seen| seen.id).collect())
            }
        };
        machines.push(json!({
            "name": host.name,
            "arch": host.arch,
            "active": host.active,
            "vms": vms.len(),
            "memory_mib": host.memory_mib,
            "memory_provisioned_mib": vms.iter().map(|vm| vm.memory_mib).sum::<u64>(),
            "slots": slots.iter().filter(|slot| slot.1 == host.id).map(|slot| slot.0).collect::<Vec<_>>(),
            "error": error,
            "missing": missing,
            "unknown": unknown,
        }));
    }
    Ok(Json(machines))
}

/// Downloads every image again on every machine.
async fn refresh_images(State(app): Shared, _: Internal) -> Answer<Json<Value>> {
    let hosts = app.fleet.managed()?;
    let syncs = hosts.iter().map(|host| app.fleet.sync_images(host.id, true));
    let results = futures_util::future::join_all(syncs).await;
    let failed = hosts
        .iter()
        .zip(results)
        .filter_map(|(host, result)| Some(format!("{}: {:#}", host.name, result.err()?)))
        .collect::<Vec<_>>();
    Ok(Json(json!({ "failed": failed })))
}
