use axum::body::Body;
use axum::extract::{Extension, Path as AxumPath, State};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use bento_store::Usage;
use bento_types::{
    Access, Arch, Checksum, DesiredState, HardwareState, HostId, Instance, InstanceId, MacAddr,
    User, UserId, Visibility,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::Ipv4Addr;

use crate::{
    AppState, BAD_NAME, BackendError, CreateDefaults, CreateSpec, HandlerError, Lifecycle,
    ResizeSpec, StatusError, decode_json, error_response, json_response, optional_rfc3339, rfc3339,
    valid_name,
};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct InstanceJson {
    pub(crate) uuid: InstanceId,
    pub(crate) name: String,
    pub(crate) owner: String,
    /// The name of the machine that holds the instance, from the `hosts`
    /// table. A machine has one before its first metrics reading.
    pub(crate) node: String,
    pub(crate) state: bento_types::State,
    pub(crate) desired_state: DesiredState,
    pub(crate) hardware: HardwareState,
    pub(crate) address: Ipv4Addr,
    pub(crate) mac: MacAddr,
    pub(crate) image: String,
    pub(crate) arch: Arch,
    pub(crate) base_checksum: Checksum,
    pub(crate) vcpu: u32,
    pub(crate) memory_mib: u64,
    pub(crate) disk_gib: u64,
    pub(crate) nested: bool,
    pub(crate) ksm: bool,
    pub(crate) http_port: u16,
    pub(crate) visibility: Visibility,
    pub(crate) created_at: String,
    pub(crate) last_seen_at: String,
    pub(crate) shared_with_me: bool,
    /// What the viewer may do: `owner`, or the level a share gives. A listed instance is at least `connect`.
    pub(crate) access: String,
}

/// The account and machine names already looked up for one response, so a
/// list asks for each one time.
pub(crate) struct Names {
    owners: HashMap<UserId, String>,
    nodes: HashMap<HostId, String>,
}

impl Names {
    pub(crate) fn of(viewer: &User) -> Self {
        Self {
            owners: HashMap::from([(viewer.id, viewer.name.clone())]),
            nodes: HashMap::new(),
        }
    }

    async fn owner(&mut self, state: &AppState, id: UserId) -> String {
        if let Some(name) = self.owners.get(&id) {
            return name.clone();
        }
        let name = state
            .0
            .store
            .user_by_id(id)
            .await
            .map(|user| user.name)
            .unwrap_or_default();
        self.owners.insert(id, name.clone());
        name
    }

    async fn node(&mut self, state: &AppState, id: HostId) -> String {
        if let Some(name) = self.nodes.get(&id) {
            return name.clone();
        }
        let name = state.0.store.host_name(id).await.unwrap_or_default();
        self.nodes.insert(id, name.clone());
        name
    }
}

pub(crate) async fn instance_json(
    state: &AppState,
    instance: Instance,
    viewer: &User,
    names: &mut Names,
) -> InstanceJson {
    let access = if instance.owner_id == viewer.id {
        "owner".to_owned()
    } else {
        state
            .0
            .store
            .access_for(instance.uuid, viewer.id)
            .await
            .ok()
            .flatten()
            // A row only reaches here after a read check, so the floor is
            // connect when the lookup fails.
            .unwrap_or(Access::Connect)
            .to_string()
    };
    let owner = names.owner(state, instance.owner_id).await;
    let node = names.node(state, instance.host_id).await;
    // A stored 0 means the default port. A client that gets the 0 shows it,
    // and the settings form refuses to send it back.
    let http_port = instance.effective_http_port();
    InstanceJson {
        uuid: instance.uuid,
        name: instance.name,
        owner,
        node,
        state: instance.state,
        desired_state: instance.desired_state,
        hardware: instance.hardware,
        address: instance.address,
        mac: instance.mac,
        image: instance.image_name,
        arch: instance.arch,
        base_checksum: instance.base_checksum,
        vcpu: instance.vcpu,
        memory_mib: instance.memory_mib,
        disk_gib: instance.disk_gib,
        nested: instance.nested,
        ksm: instance.ksm,
        http_port,
        visibility: instance.visibility,
        created_at: rfc3339(instance.created_at),
        last_seen_at: optional_rfc3339(instance.last_seen_at),
        shared_with_me: instance.owner_id != viewer.id,
        access,
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct UsageJson {
    pub(crate) instances: u64,
    pub(crate) vcpu: u64,
    pub(crate) memory_mib: u64,
    pub(crate) disk_gib: u64,
}

impl From<Usage> for UsageJson {
    fn from(usage: Usage) -> Self {
        Self {
            instances: usage.instances,
            vcpu: usage.vcpu,
            memory_mib: usage.memory_mib,
            disk_gib: usage.disk_gib,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct InstanceListResponse {
    pub(crate) instances: Vec<InstanceJson>,
    pub(crate) usage: UsageJson,
}

/// Answers the primary dashboard view: owned and shared
/// instances sorted by name, plus what the viewer has provisioned. There
/// is no per-user limit to report against it.
pub(crate) async fn list_instances(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
) -> Result<Response, HandlerError> {
    let owned = state.0.store.instances_by_owner(user.id).await?;
    let shared = state.0.store.instances_shared_with(user.id).await?;
    let usage = state.0.store.usage_for(user.id).await?;
    let mut names = Names::of(&user);
    let mut instances = Vec::with_capacity(owned.len() + shared.len());
    for instance in owned.into_iter().chain(shared) {
        instances.push(instance_json(&state, instance, &user, &mut names).await);
    }
    instances.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(json_response(
        StatusCode::OK,
        &InstanceListResponse {
            instances,
            usage: usage.into(),
        },
    ))
}

/// The level the user holds on the instance through shares, or `None`.
/// A store failure reads as no share: the check fails closed.
async fn share_level(state: &AppState, instance: &Instance, user: &User) -> Option<Access> {
    state
        .0
        .store
        .access_for(instance.uuid, user.id)
        .await
        .ok()
        .flatten()
}

/// Whether the user may see the instance in the dashboard and open its
/// terminal: the owner, or `connect` and above. A `visit`
/// share opens the website only.
pub(crate) async fn can_read_instance(state: &AppState, instance: &Instance, user: &User) -> bool {
    instance.owner_id == user.id
        || share_level(state, instance, user)
            .await
            .is_some_and(|level| level >= Access::Connect)
}

pub(crate) async fn get_instance(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
) -> Result<Response, HandlerError> {
    let instance = state.0.store.instance(crate::instance_id(&uuid)?).await?;
    if !can_read_instance(&state, &instance, &user).await {
        return Err(not_found().into());
    }
    let mut names = Names::of(&user);
    Ok(json_response(
        StatusCode::OK,
        &instance_json(&state, instance, &user, &mut names).await,
    ))
}

/// The instance, for what only its owner may do: delete it and change its
/// shares. A user who can see it gets 403; anyone else gets the
/// 404 of an unknown UUID.
pub(crate) async fn owned_instance(
    state: &AppState,
    uuid: &str,
    user: &User,
) -> Result<Instance, HandlerError> {
    let instance = state.0.store.instance(crate::instance_id(uuid)?).await?;
    if instance.owner_id == user.id {
        return Ok(instance);
    }
    if can_read_instance(state, &instance, user).await {
        Err(StatusError::new(StatusCode::FORBIDDEN, "only the owner may do this").into())
    } else {
        Err(not_found().into())
    }
}

/// The instance, for a change to it: power, settings, and copy. The owner
/// and a `manage` share pass. A user who can only connect gets 403; anyone
/// else gets the 404 of an unknown UUID.
pub(crate) async fn managed_instance(
    state: &AppState,
    uuid: &str,
    user: &User,
) -> Result<Instance, HandlerError> {
    let instance = state.0.store.instance(crate::instance_id(uuid)?).await?;
    if instance.owner_id == user.id {
        return Ok(instance);
    }
    match share_level(state, &instance, user).await {
        Some(Access::Manage) => Ok(instance),
        Some(Access::Connect) => {
            Err(StatusError::new(StatusCode::FORBIDDEN, "you need manage access to do this").into())
        }
        Some(Access::Visit) | None => Err(not_found().into()),
    }
}

fn not_found() -> StatusError {
    StatusError::new(StatusCode::NOT_FOUND, "not found")
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateRequest {
    name: String,
    #[serde(default)]
    image: String,
    /// Absent lets placement choose.
    arch: Option<String>,
    #[serde(default)]
    vcpu: u32,
    #[serde(default)]
    memory_mib: u64,
    #[serde(default)]
    disk_gib: u64,
    #[serde(default)]
    nested: bool,
    ksm: Option<bool>,
}

/// Fills what a create left out, an empty image or a zero size, with the
/// operator's defaults.
fn with_defaults(spec: CreateSpec, defaults: &CreateDefaults) -> Result<CreateSpec, StatusError> {
    let image = if spec.image.is_empty() {
        defaults.image.clone().ok_or_else(|| {
            StatusError::new(
                StatusCode::BAD_REQUEST,
                "image is required: this Bento has no default image",
            )
        })?
    } else {
        spec.image
    };
    let or = |value, default| if value == 0 { default } else { value };
    Ok(CreateSpec {
        image,
        vcpu: if spec.vcpu == 0 {
            defaults.vcpu
        } else {
            spec.vcpu
        },
        memory_mib: or(spec.memory_mib, defaults.memory_mib),
        disk_gib: or(spec.disk_gib, defaults.disk_gib),
        ..spec
    })
}

pub(crate) async fn create_instance(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    request: Request<Body>,
) -> Result<Response, HandlerError> {
    let request: CreateRequest = decode_json(request).await?;
    if !valid_name(&request.name) {
        return Ok(error_response(StatusCode::BAD_REQUEST, BAD_NAME));
    }
    if bento_types::is_reserved(&request.name, &state.0.reserved_names) {
        return Ok(crate::reserved_response(&request.name));
    }
    let arch = match request.arch.as_deref().map(str::parse::<bento_types::Arch>) {
        None => None,
        Some(Ok(arch)) => Some(arch),
        Some(Err(_)) => {
            return Ok(error_response(
                StatusCode::BAD_REQUEST,
                "arch must be x86_64 or aarch64",
            ));
        }
    };
    // The request types are unsigned, so a negative or oversized number
    // already failed to decode.
    let spec = CreateSpec {
        name: request.name,
        image: request.image,
        arch,
        vcpu: request.vcpu,
        memory_mib: request.memory_mib,
        disk_gib: request.disk_gib,
        nested: request.nested,
        ksm: request.ksm.unwrap_or(true),
    };
    let spec = with_defaults(spec, &state.0.defaults)?;
    let instance = state.0.lifecycle.create(user.clone(), spec).await?;
    let mut names = Names::of(&user);
    Ok(json_response(
        StatusCode::CREATED,
        &instance_json(&state, instance, &user, &mut names).await,
    ))
}

pub(crate) async fn delete_instance(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
) -> Result<Response, HandlerError> {
    let instance = owned_instance(&state, &uuid, &user).await?;
    state.0.lifecycle.delete(instance.uuid).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// A power action on an instance. The API and the dashboard share it, so
/// neither needs a string name for the action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Action {
    Start,
    Stop,
    Restart,
}

impl Action {
    pub(crate) async fn run(
        self,
        lifecycle: &dyn Lifecycle,
        uuid: InstanceId,
    ) -> Result<(), BackendError> {
        match self {
            Self::Start => lifecycle.start(uuid).await,
            Self::Stop => lifecycle.stop(uuid).await,
            Self::Restart => lifecycle.restart(uuid).await,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ActionResponse {
    action: Action,
    uuid: InstanceId,
}

pub(crate) async fn lifecycle_action(
    state: AppState,
    user: User,
    uuid: String,
    action: Action,
) -> Result<Response, HandlerError> {
    let instance = managed_instance(&state, &uuid, &user).await?;
    action.run(&*state.0.lifecycle, instance.uuid).await?;
    Ok(json_response(
        StatusCode::ACCEPTED,
        &ActionResponse {
            action,
            uuid: instance.uuid,
        },
    ))
}

pub(crate) async fn start_instance(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
) -> Result<Response, HandlerError> {
    lifecycle_action(state, user, uuid, Action::Start).await
}

pub(crate) async fn stop_instance(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
) -> Result<Response, HandlerError> {
    lifecycle_action(state, user, uuid, Action::Stop).await
}

pub(crate) async fn restart_instance(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
) -> Result<Response, HandlerError> {
    lifecycle_action(state, user, uuid, Action::Restart).await
}

pub(crate) async fn refreshed(
    state: &AppState,
    uuid: InstanceId,
    user: &User,
) -> Result<Response, HandlerError> {
    let instance = state.0.store.instance(uuid).await?;
    let mut names = Names::of(user);
    Ok(json_response(
        StatusCode::OK,
        &instance_json(state, instance, user, &mut names).await,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RenameRequest {
    new_name: String,
}

/// The confirmation dialog (old links break and the SSH user changes) is the
/// dashboard's job; this endpoint performs only the explicit rename requested.
pub(crate) async fn rename_instance(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
    request: Request<Body>,
) -> Result<Response, HandlerError> {
    let instance = managed_instance(&state, &uuid, &user).await?;
    let request: RenameRequest = decode_json(request).await?;
    if !valid_name(&request.new_name) {
        return Ok(error_response(StatusCode::BAD_REQUEST, BAD_NAME));
    }
    if bento_types::is_reserved(&request.new_name, &state.0.reserved_names) {
        return Ok(crate::reserved_response(&request.new_name));
    }
    state
        .0
        .lifecycle
        .rename(instance.uuid, &request.new_name)
        .await?;
    refreshed(&state, instance.uuid, &user).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CopyRequest {
    name: String,
    /// A larger disk for the copy. Absent or zero keeps the source's size; a
    /// smaller one is refused.
    #[serde(default)]
    disk_gib: u64,
}

/// Clones a stopped instance. Only the owner may copy, and
/// the copy keeps the source's image, architecture, and sizes.
pub(crate) async fn copy_instance(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
    request: Request<Body>,
) -> Result<Response, HandlerError> {
    let source = managed_instance(&state, &uuid, &user).await?;
    let request: CopyRequest = decode_json(request).await?;
    if !valid_name(&request.name) {
        return Ok(error_response(StatusCode::BAD_REQUEST, BAD_NAME));
    }
    if bento_types::is_reserved(&request.name, &state.0.reserved_names) {
        return Ok(crate::reserved_response(&request.name));
    }
    let spec = CreateSpec {
        name: request.name,
        image: source.image_name.clone(),
        // The copy stays on the source's architecture.
        arch: Some(source.arch),
        vcpu: source.vcpu,
        memory_mib: source.memory_mib,
        disk_gib: if request.disk_gib == 0 {
            source.disk_gib
        } else {
            request.disk_gib
        },
        nested: source.nested,
        ksm: source.ksm,
    };
    let instance = state
        .0
        .lifecycle
        .copy(user.clone(), source.uuid, spec)
        .await?;
    let mut names = Names::of(&user);
    Ok(json_response(
        StatusCode::CREATED,
        &instance_json(&state, instance, &user, &mut names).await,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResizeRequest {
    #[serde(default)]
    vcpu: u32,
    #[serde(default)]
    memory_mib: u64,
    #[serde(default)]
    disk_gib: u64,
    nested: Option<bool>,
    /// Stops a running instance for the change and starts it again. Without
    /// it the new size waits for the next restart.
    #[serde(default)]
    restart: bool,
}

pub(crate) async fn resize_instance(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
    request: Request<Body>,
) -> Result<Response, HandlerError> {
    let instance = managed_instance(&state, &uuid, &user).await?;
    let request: ResizeRequest = decode_json(request).await?;
    let spec = ResizeSpec {
        vcpu: if request.vcpu == 0 {
            instance.vcpu
        } else {
            request.vcpu
        },
        memory_mib: if request.memory_mib == 0 {
            instance.memory_mib
        } else {
            request.memory_mib
        },
        disk_gib: if request.disk_gib == 0 {
            instance.disk_gib
        } else {
            request.disk_gib
        },
        nested: request.nested.unwrap_or(instance.nested),
        restart: request.restart,
    };
    if spec.vcpu < 1 || spec.memory_mib < 1 {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            "vcpu and memory_mib must be positive",
        ));
    }
    // A qcow2 overlay only grows; catching a shrink here gives a
    // clear message instead of a qemu-img failure.
    if spec.disk_gib < instance.disk_gib {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            "the disk can grow but never shrink",
        ));
    }
    state.0.lifecycle.resize(instance.uuid, spec).await?;
    refreshed(&state, instance.uuid, &user).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PortRequest {
    port: u16,
}

pub(crate) async fn set_port(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
    request: Request<Body>,
) -> Result<Response, HandlerError> {
    let instance = managed_instance(&state, &uuid, &user).await?;
    let request: PortRequest = decode_json(request).await?;
    let port = request.port;
    if port == 0 {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            "port must be between 1 and 65535",
        ));
    }
    state.0.lifecycle.set_http_port(instance.uuid, port).await?;
    refreshed(&state, instance.uuid, &user).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VisibilityRequest {
    visibility: String,
}

pub(crate) async fn set_visibility(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
    request: Request<Body>,
) -> Result<Response, HandlerError> {
    let instance = managed_instance(&state, &uuid, &user).await?;
    let request: VisibilityRequest = decode_json(request).await?;
    let visibility = match request.visibility.as_str() {
        "off" => Visibility::Off,
        "private" => Visibility::Private,
        "public" => Visibility::Public,
        _ => {
            return Ok(error_response(
                StatusCode::BAD_REQUEST,
                "visibility must be \"off\", \"private\", or \"public\"",
            ));
        }
    };
    // Through the lifecycle, not the store: visibility alters published
    // ports, and every change reloads the nftables table.
    state
        .0
        .lifecycle
        .set_visibility(instance.uuid, visibility)
        .await?;
    refreshed(&state, instance.uuid, &user).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(image: &str, vcpu: u32, memory_mib: u64, disk_gib: u64) -> CreateSpec {
        CreateSpec {
            name: "web".into(),
            image: image.into(),
            arch: None,
            vcpu,
            memory_mib,
            disk_gib,
            nested: false,
            ksm: true,
        }
    }

    #[test]
    fn a_create_gets_the_default_of_each_value_it_leaves_out() {
        let defaults = CreateDefaults {
            image: Some("debian-13".into()),
            vcpu: 2,
            memory_mib: 2048,
            disk_gib: 20,
        };
        for (given, filled) in [
            (asked("", 0, 0, 0), asked("debian-13", 2, 2048, 20)),
            (asked("", 4, 0, 0), asked("debian-13", 4, 2048, 20)),
            (asked("fedora-44", 1, 512, 5), asked("fedora-44", 1, 512, 5)),
        ] {
            assert_eq!(with_defaults(given, &defaults).unwrap(), filled);
        }

        let none = CreateDefaults {
            image: None,
            ..defaults
        };
        let refused = with_defaults(asked("", 0, 0, 0), &none).unwrap_err();
        assert_eq!(refused.http_status(), StatusCode::BAD_REQUEST);
        assert!(with_defaults(asked("fedora-44", 0, 0, 0), &none).is_ok());
    }
}
