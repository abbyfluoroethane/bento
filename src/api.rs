//! The HTTP API. Everything that changes Bento goes through it: the
//! dashboard, the SSH command line, and the MCP connector are its clients, so
//! a rule here holds for all of them.

use std::collections::HashMap;
use std::hash::Hash;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Extension, Json, Router};
use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::Auth;
use crate::config::Config;
use crate::error::{Refusal, Result, not_found, refuse, status_of};
use crate::fleet::Fleet;
use crate::metrics::{Metrics, Series};
use crate::node;
use crate::ssh::guest::Guests;
use crate::store::{Store, Usage};
use crate::types::{
    Access, Arch, Host, StopResult, Time, User, UserId, Visibility, Vm, VmId, random_token,
};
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
type Cache = Extension<Arc<JsonCache>>;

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
        .layer(Extension(Arc::<JsonCache>::default()))
        .with_state(app)
}

// ------------------------------------------------------- response cache

/// JSON answers, serialized once and served until the store or the metrics
/// change. The versions are read before the data, so a write that happens
/// during a rebuild only causes one more.
#[derive(Default)]
struct JsonCache {
    whoami: Slots<UserId>,
    instances: Slots<UserId>,
    images: Slots<()>,
    machines: Slots<u64>,
}

type Slots<K> = RwLock<HashMap<K, ((u64, u64), Instant, Bytes)>>;

const CACHE_TTL: Duration = Duration::from_secs(30);

/// The answer for `key` at `versions`, out of `slots` or else from `build`.
fn cached<K: Eq + Hash, T: Serialize>(
    slots: &Slots<K>,
    key: K,
    versions: (u64, u64),
    capacity: usize,
    build: impl FnOnce() -> Result<T>,
) -> Answer {
    let now = Instant::now();
    let held = slots.read().unwrap_or_else(PoisonError::into_inner).get(&key).cloned();
    let body = match held {
        Some((at, since, body)) if at == versions && now.duration_since(since) < CACHE_TTL => body,
        _ => {
            let body = Bytes::from(serde_json::to_vec(&build()?)?);
            let mut slots = slots.write().unwrap_or_else(PoisonError::into_inner);
            if slots.len() >= capacity && !slots.contains_key(&key) {
                slots.clear();
            }
            slots.insert(key, (versions, now, body.clone()));
            body
        }
    };
    let json = HeaderValue::from_static("application/json");
    Ok(([(header::CONTENT_TYPE, json)], body).into_response())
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
        let status = status_of(&self.0);
        let cooldown =
            self.0.downcast_ref::<Refusal>().and_then(|refusal| refusal.cooldown_seconds);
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

/// Runs `action` on a VM to its end, for a user with at least `need` on it.
async fn act<T, F>(
    app: &App,
    user: &User,
    vm: VmId,
    need: Access,
    action: impl FnOnce(Arc<Vms>) -> F,
) -> Answer<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
{
    app.store.authorize(user.id, vm, need)?;
    Ok(finish(action(Arc::clone(&app.vms))).await?)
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

/// [`act`] by a manager, answered with the VM as it is afterwards.
async fn manage<F>(
    app: &App,
    user: &User,
    vm: VmId,
    action: impl FnOnce(Arc<Vms>) -> F,
) -> Answer<Json<VmJson>>
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    act(app, user, vm, Access::Manage, action).await?;
    vm_json(app, user, vm)
}

async fn list(State(app): Shared, Extension(cache): Cache, user: User) -> Answer {
    let versions = (app.store.version(), app.metrics.generation());
    cached(&cache.instances, user.id, versions, 64, || {
        let vms = app.store.visible_vms(user.id)?;
        let own = vms.iter().filter(|(_, access)| *access == Access::Owner);
        let usage = Usage::of(own.map(|(vm, _)| vm));
        let vms: Vec<VmJson> =
            vms.into_iter().map(|(vm, access)| VmJson::new(vm, access)).collect();
        Ok(json!({ "instances": vms, "usage": usage }))
    })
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
    act(&app, &user, vm, Access::Owner, |vms| async move { vms.delete(vm).await }).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn accepted(action: &str, vm: VmId, result: Option<StopResult>) -> Response {
    (StatusCode::ACCEPTED, Json(json!({ "action": action, "uuid": vm, "result": result })))
        .into_response()
}

async fn start(State(app): Shared, user: User, vm: VmId) -> Answer {
    act(&app, &user, vm, Access::Manage, |vms| async move { vms.start(vm).await }).await?;
    Ok(accepted("start", vm, None))
}

async fn stop(State(app): Shared, user: User, vm: VmId) -> Answer {
    let result =
        act(&app, &user, vm, Access::Manage, |vms| async move { vms.stop(vm).await }).await?;
    Ok(accepted("stop", vm, Some(result)))
}

async fn restart(State(app): Shared, user: User, vm: VmId) -> Answer {
    act(&app, &user, vm, Access::Manage, |vms| async move { vms.restart(vm).await }).await?;
    Ok(accepted("restart", vm, None))
}

/// Starts a VM for someone who may only connect to it.
async fn wake(State(app): Shared, user: User, vm: VmId) -> Answer {
    act(&app, &user, vm, Access::Connect, |vms| async move { vms.wake(vm).await }).await?;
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
    let owner = user.clone();
    let copy = act(&app, &user, vm, Access::Manage, |vms| async move {
        vms.copy(&owner, vm, &body.name, body.disk_gib).await
    })
    .await?;
    Ok((StatusCode::CREATED, vm_json(&app, &user, copy.uuid)?).into_response())
}

async fn resize(
    State(app): Shared,
    user: User,
    vm: VmId,
    Body(size): Body<Resize>,
) -> Answer<Json<VmJson>> {
    manage(&app, &user, vm, |vms| async move { vms.resize(vm, size).await }).await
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
    let port = body.port.get();
    manage(&app, &user, vm, |vms| async move { vms.set_port(vm, port).await }).await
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
    let visibility = body.visibility;
    manage(&app, &user, vm, |vms| async move { vms.set_visibility(vm, visibility).await }).await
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

async fn whoami(State(app): Shared, Extension(cache): Cache, user: User) -> Answer {
    cached(&cache.whoami, user.id, (app.store.version(), 0), 64, || {
        let usage = app.store.owned_usage(user.id)?;
        let operator = app.auth.is_operator(&user);
        Ok(json!({
            "usage": usage,
            "user": user,
            "operator": operator,
            "db_path": operator.then_some(&app.config.db_path),
            "base_domain": app.config.base_domain,
            "instance_domain": app.config.instance_domain,
        }))
    })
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
    Extension(cache): Cache,
    _: User,
    Query(window): Query<Window>,
) -> Answer {
    let window = window.duration();
    let versions = (app.store.version(), app.metrics.generation());
    cached(&cache.machines, window.as_secs(), versions, 16, || {
        let vms = app.store.vms()?;
        let machine = |host: Host| {
            let usage = app.metrics.host(host.id, window);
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
        Ok(app.fleet.managed()?.into_iter().map(machine).collect::<Vec<_>>())
    })
}

async fn images(State(app): Shared, Extension(cache): Cache, _: User) -> Answer {
    let versions = (app.store.version(), 0);
    cached(&cache.images, (), versions, 1, || app.store.image_status())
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

/// A file that goes away with this value, also when the request is dropped.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        match std::fs::remove_file(&self.0) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                tracing::warn!(path = %self.0.display(), "cannot remove the file: {error}");
            }
            _ => {}
        }
    }
}

async fn download_database(State(app): Shared, _: Operator) -> Answer {
    // Beside the database, so that its directory's permissions protect it.
    let copy = TempFile(app.config.db_path.with_extension(format!("download-{}", random_token())));
    app.store.dump(&copy.0)?;
    let bytes = tokio::fs::read(&copy.0).await?;
    let name =
        format!("attachment; filename=\"bento-{}.db\"", Time::now().to_string().replace(':', ""));
    let headers = [
        (header::CONTENT_TYPE, "application/vnd.sqlite3".to_owned()),
        (header::CONTENT_DISPOSITION, name),
    ];
    Ok((headers, bytes).into_response())
}

/// One machine, as `/api/internal/status` answers and `bentod status` reads it.
#[derive(Serialize, Deserialize)]
pub struct MachineStatus {
    pub name: String,
    pub arch: Option<Arch>,
    pub active: bool,
    pub vms: usize,
    pub memory_mib: u64,
    pub memory_provisioned_mib: u64,
    pub slots: Vec<u32>,
    pub error: Option<String>,
    /// VMs of the database that libvirt does not have.
    pub missing: Vec<String>,
    /// Domains of libvirt that the database does not have.
    pub unknown: Vec<VmId>,
}

/// Every machine, and where the database and its libvirt disagree.
async fn fleet_status(State(app): Shared, _: Internal) -> Answer<Json<Vec<MachineStatus>>> {
    let (all, slots) = (app.store.vms()?, app.store.slots()?);
    let hosts = app.store.hosts()?;
    let asked = hosts.iter().map(|host| app.fleet.call::<node::Status>(host.id, node::Op::Status));
    let answers = futures_util::future::join_all(asked).await;
    let machine = |(host, status): (Host, Result<node::Status>)| {
        let vms: Vec<&Vm> = all.iter().filter(|vm| vm.host_id == host.id).collect();
        let (error, missing, unknown) = match status {
            Err(error) => (Some(format!("{error:#}")), vec![], vec![]),
            Ok(status) => {
                let has = |id: VmId| status.vms.iter().any(|seen| seen.id == id);
                let missing =
                    vms.iter().filter(|vm| !has(vm.uuid)).map(|vm| vm.name.clone()).collect();
                let unknown = status.vms.iter().map(|seen| seen.id);
                let unknown = unknown.filter(|id| !vms.iter().any(|vm| vm.uuid == *id)).collect();
                (host.error, missing, unknown)
            }
        };
        MachineStatus {
            vms: vms.len(),
            memory_provisioned_mib: vms.iter().map(|vm| vm.memory_mib).sum(),
            slots: slots.iter().filter(|slot| slot.1 == host.id).map(|slot| slot.0).collect(),
            name: host.name,
            arch: host.arch,
            active: host.active,
            memory_mib: host.memory_mib,
            error,
            missing,
            unknown,
        }
    };
    Ok(Json(hosts.into_iter().zip(answers).map(machine).collect()))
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
