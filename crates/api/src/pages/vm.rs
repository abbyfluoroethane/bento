//! One instance: its dashboard, terminal, settings, and danger zone.

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::{Extension, Form};
use bento_types::{Instance, User, Visibility};
use serde::{Deserialize, Serialize};

use super::home::window_from;
use super::{
    NameRefused, Page, Params, Shell, Viewer, VmView, checked, checked_name, done, error_page,
    failed, json, readable_instance, render, shell, urlencode, vm_view,
};
use crate::{Action, AppState, BackendError, HandlerError, ResizeSpec, error_parts};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Tab {
    Dashboard,
    Terminal,
    Settings,
    Sharing,
    Danger,
}

impl Tab {
    fn path(self, uuid: &str) -> String {
        match self {
            Self::Dashboard => format!("/vm/{uuid}"),
            Self::Terminal => format!("/vm/{uuid}/terminal"),
            Self::Settings => format!("/vm/{uuid}/settings"),
            Self::Sharing => format!("/vm/{uuid}/sharing"),
            Self::Danger => format!("/vm/{uuid}/danger"),
        }
    }

    fn template(self) -> &'static str {
        match self {
            Self::Dashboard => "vm_dashboard.html",
            Self::Terminal => "vm_terminal.html",
            Self::Settings => "vm_settings.html",
            Self::Sharing => "vm_sharing.html",
            Self::Danger => "vm_danger.html",
        }
    }
}

#[derive(Debug, Serialize)]
struct ShareView {
    user: String,
}

#[derive(Debug, Serialize)]
struct VmData {
    title: String,
    tab: Tab,
    vm: VmView,
    shares: Vec<ShareView>,
    /// Accounts the VM could be shared with, for the form's suggestions.
    candidates: Vec<String>,
    error: Option<String>,
    storage_used_gib: f64,
    storage: super::home::Bar,
    metrics_placeholder: bool,
}

/// Loads the instance and the shell, or answers 404 inside the shell.
async fn load(
    state: &AppState,
    user: &User,
    uuid: &str,
    path: &str,
    params: &std::collections::HashMap<String, String>,
) -> Result<(Shell, Instance), HandlerError> {
    let shell = match shell(state, user, path, params).await {
        Ok(shell) => shell,
        Err(error) => return Err(failed(state, user, path, error).await.into()),
    };
    match readable_instance(state, uuid, user).await {
        Ok(Some(instance)) => Ok((shell, instance)),
        Ok(None) => Err(error_page(shell, StatusCode::NOT_FOUND, "No such VM.").into()),
        Err(error) => Err(failed(state, user, path, error).await.into()),
    }
}

async fn page(
    state: &AppState,
    user: &User,
    uuid: &str,
    tab: Tab,
    params: &std::collections::HashMap<String, String>,
    status: StatusCode,
    error: Option<String>,
) -> Result<Response, HandlerError> {
    let path = tab.path(uuid);
    let (shell, instance) = load(state, user, uuid, &path, params).await?;
    let shares = if tab == Tab::Sharing && instance.owner_id == user.id {
        match state.0.store.shares_for(instance.uuid).await {
            Ok(shares) => {
                let mut views = Vec::with_capacity(shares.len());
                for share in shares {
                    let name = state
                        .0
                        .store
                        .user_by_id(share.user_id)
                        .await
                        .map(|user| user.name)
                        .unwrap_or_default();
                    views.push(ShareView { user: name });
                }
                views
            }
            Err(error) => return Err(failed(state, user, &path, error).await.into()),
        }
    } else {
        Vec::new()
    };
    let candidates = if tab == Tab::Sharing && instance.owner_id == user.id {
        match state.0.store.users().await {
            Ok(users) => users
                .into_iter()
                .filter(|account| account.id != user.id)
                .filter(|account| !shares.iter().any(|share| share.user == account.name))
                .map(|account| account.name)
                .collect(),
            Err(error) => return Err(failed(state, user, &path, error).await.into()),
        }
    } else {
        Vec::new()
    };
    let (storage_used_gib, metrics_placeholder) = if tab == Tab::Dashboard {
        match state
            .0
            .metrics
            .instance(instance.uuid, std::time::Duration::from_secs(60))
            .await
        {
            Ok(metrics) => (metrics.storage_used_gib, metrics.placeholder),
            Err(_) => (0.0, true),
        }
    } else {
        (0.0, false)
    };
    let vm = vm_view(state, instance, user).await;
    let data = VmData {
        title: vm.name.clone(),
        tab,
        storage: super::home::Bar::split(storage_used_gib, vm.disk_gib as f64, "used", super::gib),
        storage_used_gib,
        metrics_placeholder,
        vm,
        shares,
        candidates,
        error,
    };
    Ok(render(status, tab.template(), &Page { shell, data }))
}

pub(crate) async fn dashboard(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
    axum::extract::Query(params): Params,
) -> Result<Response, HandlerError> {
    page(
        &state,
        &user,
        &uuid,
        Tab::Dashboard,
        &params,
        StatusCode::OK,
        None,
    )
    .await
}

pub(crate) async fn terminal(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
    axum::extract::Query(params): Params,
) -> Result<Response, HandlerError> {
    page(
        &state,
        &user,
        &uuid,
        Tab::Terminal,
        &params,
        StatusCode::OK,
        None,
    )
    .await
}

pub(crate) async fn settings(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
    axum::extract::Query(params): Params,
) -> Result<Response, HandlerError> {
    page(
        &state,
        &user,
        &uuid,
        Tab::Settings,
        &params,
        StatusCode::OK,
        None,
    )
    .await
}

pub(crate) async fn sharing(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
    axum::extract::Query(params): Params,
) -> Result<Response, HandlerError> {
    page(
        &state,
        &user,
        &uuid,
        Tab::Sharing,
        &params,
        StatusCode::OK,
        None,
    )
    .await
}

pub(crate) async fn danger(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
    axum::extract::Query(params): Params,
) -> Result<Response, HandlerError> {
    page(
        &state,
        &user,
        &uuid,
        Tab::Danger,
        &params,
        StatusCode::OK,
        None,
    )
    .await
}

#[derive(Debug, Serialize)]
struct SeriesJson {
    at: Vec<i64>,
    value: Vec<f64>,
}

#[derive(Debug, Serialize)]
struct InstanceMetricsJson {
    placeholder: bool,
    cpu_pct: SeriesJson,
    memory_used_mib: SeriesJson,
    memory_total_mib: u64,
}

fn series(points: &[crate::Point]) -> SeriesJson {
    SeriesJson {
        at: points.iter().map(|p| p.at).collect(),
        value: points.iter().map(|p| p.value).collect(),
    }
}

pub(crate) async fn metrics(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
    axum::extract::Query(params): Params,
) -> Response {
    let instance = match readable_instance(&state, &uuid, &user).await {
        Ok(Some(instance)) => instance,
        Ok(None) => return crate::error_response(StatusCode::NOT_FOUND, "not found"),
        Err(error) => return crate::mapped_error(error),
    };
    match state
        .0
        .metrics
        .instance(instance.uuid, window_from(&params))
        .await
    {
        Ok(metrics) => json(&InstanceMetricsJson {
            placeholder: metrics.placeholder,
            cpu_pct: series(&metrics.cpu_pct),
            memory_used_mib: series(&metrics.memory_used_mib),
            memory_total_mib: instance.memory_mib,
        }),
        Err(error) => crate::mapped_error(error),
    }
}

/// The state badge and address, polled every 10 s from the header.
pub(crate) async fn state_fragment(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
) -> Response {
    match readable_instance(&state, &uuid, &user).await {
        Ok(Some(instance)) => {
            let vm = vm_view(&state, instance, &user).await;
            render(
                StatusCode::OK,
                "partials/state_badge.html",
                &StateData { vm },
            )
        }
        Ok(None) => super::html(StatusCode::NOT_FOUND, String::new()),
        Err(error) => crate::mapped_error(error),
    }
}

#[derive(Debug, Serialize)]
struct StateData {
    vm: VmView,
}

/// Looks up an instance the viewer owns, for the mutating routes. A
/// shared instance answers 403 like the API; a missing one 404.
async fn owned(
    state: &AppState,
    user: &User,
    uuid: &str,
    path: &str,
) -> Result<Instance, HandlerError> {
    let (status, message) = match readable_instance(state, uuid, user).await {
        Ok(Some(instance)) if instance.owner_id == user.id => return Ok(instance),
        Ok(Some(_)) => (StatusCode::FORBIDDEN, "You cannot change this VM."),
        Ok(None) => (StatusCode::NOT_FOUND, "No such VM."),
        Err(error) => return Err(failed(state, user, path, error).await.into()),
    };
    Err(match shell(state, user, path, &Default::default()).await {
        Ok(shell) => error_page(shell, status, message),
        Err(error) => failed(state, user, path, error).await,
    }
    .into())
}

#[derive(Debug, Deserialize)]
pub(crate) struct SettingsForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    vcpu: u32,
    #[serde(default)]
    memory_gib: f64,
    #[serde(default)]
    disk_gib: u64,
    #[serde(default)]
    nested: Option<String>,
    #[serde(default)]
    public: Option<String>,
    #[serde(default)]
    http_port: u16,
}

/// What the settings form changes. Each `Some` is a step to apply.
#[derive(Debug, PartialEq)]
struct SettingsPlan {
    resources: Option<ResizeSpec>,
    port: Option<u16>,
    visibility: Option<Visibility>,
    rename: Option<String>,
}

#[derive(Debug, PartialEq, thiserror::Error)]
enum SettingsRefused {
    #[error(transparent)]
    Name(#[from] NameRefused),
    #[error("vCPU and memory must be positive")]
    Resources,
    #[error("the disk can grow but never shrink")]
    DiskShrink,
    #[error("port must be between 1 and 65535")]
    Port,
}

/// Compares the form with the instance and refuses a bad field before any
/// step runs.
fn plan_settings(
    form: &SettingsForm,
    instance: &Instance,
    reserved: &[String],
) -> Result<SettingsPlan, SettingsRefused> {
    let name = checked_name(&form.name, reserved)?;
    let memory_mib = bento_types::mib_from_gib(form.memory_gib);
    if form.vcpu < 1 || memory_mib < 128 {
        return Err(SettingsRefused::Resources);
    }
    if form.disk_gib < instance.disk_gib {
        return Err(SettingsRefused::DiskShrink);
    }
    if form.http_port == 0 {
        return Err(SettingsRefused::Port);
    }
    // One switch: on means public. Off means "not public": a public VM
    // becomes private, any other visibility stays.
    let visibility = if checked(&form.public) {
        Visibility::Public
    } else if instance.visibility == Visibility::Public {
        Visibility::Private
    } else {
        instance.visibility
    };
    let wanted = ResizeSpec {
        vcpu: form.vcpu,
        memory_mib,
        disk_gib: form.disk_gib,
        nested: checked(&form.nested),
    };
    let current = ResizeSpec {
        vcpu: instance.vcpu,
        memory_mib: instance.memory_mib,
        disk_gib: instance.disk_gib,
        nested: instance.nested,
    };
    Ok(SettingsPlan {
        resources: (wanted != current).then_some(wanted),
        port: (form.http_port != instance.http_port).then_some(form.http_port),
        visibility: (visibility != instance.visibility).then_some(visibility),
        rename: (name != instance.name).then_some(name),
    })
}

/// Applies every changed field of the settings form in an order that leaves
/// the instance consistent if a step fails: resources, port, visibility, and
/// the rename last because it changes the URL.
pub(crate) async fn save_settings(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
    Form(form): Form<SettingsForm>,
) -> Result<Response, HandlerError> {
    let path = format!("/vm/{uuid}/settings");
    let instance = owned(&state, &user, &uuid, &path).await?;
    let refuse = async |status: StatusCode, message: String| {
        page(
            &state,
            &user,
            &uuid,
            Tab::Settings,
            &Default::default(),
            status,
            Some(message),
        )
        .await
    };
    let plan = match plan_settings(&form, &instance, &state.0.reserved_names) {
        Ok(plan) => plan,
        Err(error) => return refuse(StatusCode::BAD_REQUEST, error.to_string()).await,
    };
    let lifecycle = &state.0.lifecycle;
    let id = instance.uuid;
    let mut changed = Vec::new();
    let mut step = async |label: &'static str, result: Result<(), BackendError>| match result {
        Ok(()) => {
            changed.push(label);
            None
        }
        Err(error) => {
            let (status, message) = error_parts(&error);
            Some(refuse(status, message).await)
        }
    };
    if let Some(spec) = plan.resources
        && let Some(response) = step("resources", lifecycle.resize(id, spec).await).await
    {
        return response;
    }
    if let Some(port) = plan.port
        && let Some(response) = step("port", lifecycle.set_http_port(id, port).await).await
    {
        return response;
    }
    if let Some(visibility) = plan.visibility
        && let Some(response) =
            step("visibility", lifecycle.set_visibility(id, visibility).await).await
    {
        return response;
    }
    if let Some(name) = &plan.rename
        && let Some(response) = step("name", lifecycle.rename(id, name).await).await
    {
        return response;
    }
    let toast = if changed.is_empty() {
        "Nothing changed".to_string()
    } else {
        format!("Saved {}", changed.join(", "))
    };
    Ok(done(&path, &toast))
}

#[derive(Debug, Deserialize)]
pub(crate) struct ShareForm {
    /// The combobox's chosen option.
    #[serde(default)]
    user: String,
    /// What was typed, for a submit without JavaScript or before a pick.
    #[serde(default)]
    user_text: String,
}

pub(crate) async fn add_share(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
    Form(form): Form<ShareForm>,
) -> Result<Response, HandlerError> {
    let path = format!("/vm/{uuid}/sharing");
    let instance = owned(&state, &user, &uuid, &path).await?;
    let name = if form.user.trim().is_empty() {
        form.user_text.trim()
    } else {
        form.user.trim()
    };
    if name.is_empty() {
        return Ok(warn(&path, "Type a user name"));
    }
    let target = match state.0.store.user_by_name(name).await {
        Ok(target) => target,
        Err(error) if crate::is_not_found(&error) => {
            return Ok(warn(&path, &format!("no user named {name}")));
        }
        Err(error) => return Err(failed(&state, &user, &path, error).await.into()),
    };
    if target.id == user.id {
        return Ok(warn(&path, "You own this VM"));
    }
    Ok(
        match state.0.store.add_share(instance.uuid, target.id).await {
            Ok(()) => done(&path, &format!("Shared with {}", target.name)),
            Err(error) => {
                let (_, message) = error_parts(&error);
                warn(&path, &message)
            }
        },
    )
}

pub(crate) async fn remove_share(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath((uuid, target_name)): AxumPath<(String, String)>,
) -> Result<Response, HandlerError> {
    let path = format!("/vm/{uuid}/sharing");
    let instance = owned(&state, &user, &uuid, &path).await?;
    let target = match state.0.store.user_by_name(&target_name).await {
        Ok(target) => target,
        Err(error) if crate::is_not_found(&error) => {
            return Ok(warn(&path, &format!("no user named {target_name}")));
        }
        Err(error) => return Err(failed(&state, &user, &path, error).await.into()),
    };
    Ok(
        match state.0.store.remove_share(instance.uuid, target.id).await {
            Ok(()) => done(&path, &format!("Revoked {}", target.name)),
            Err(error) => {
                let (_, message) = error_parts(&error);
                warn(&path, &message)
            }
        },
    )
}

fn warn(path: &str, message: &str) -> Response {
    use axum::response::IntoResponse;
    axum::response::Redirect::to(&format!("{path}?warn={}", urlencode(message))).into_response()
}

async fn action(
    state: AppState,
    user: User,
    uuid: String,
    action: Action,
) -> Result<Response, HandlerError> {
    let path = format!("/vm/{uuid}/danger");
    let instance = owned(&state, &user, &uuid, &path).await?;
    Ok(match action.run(&*state.0.lifecycle, instance.uuid).await {
        Ok(()) => done(
            &path,
            &format!(
                "{} {}",
                match action {
                    Action::Start => "Starting",
                    Action::Stop => "Stopping",
                    Action::Restart => "Restarting",
                },
                instance.name
            ),
        ),
        Err(error) => {
            let (_, message) = error_parts(&error);
            warn(&path, &message)
        }
    })
}

pub(crate) async fn start(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
) -> Result<Response, HandlerError> {
    action(state, user, uuid, Action::Start).await
}

pub(crate) async fn stop(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
) -> Result<Response, HandlerError> {
    action(state, user, uuid, Action::Stop).await
}

pub(crate) async fn restart(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
) -> Result<Response, HandlerError> {
    action(state, user, uuid, Action::Restart).await
}

#[derive(Debug, Deserialize)]
pub(crate) struct DeleteForm {
    #[serde(default)]
    confirm: String,
}

/// The `rm` confirmation (SPEC 17.4, 18.1): the typed name must match.
pub(crate) async fn delete(
    State(state): State<AppState>,
    Extension(user): Viewer,
    AxumPath(uuid): AxumPath<String>,
    Form(form): Form<DeleteForm>,
) -> Result<Response, HandlerError> {
    let path = format!("/vm/{uuid}/danger");
    let instance = owned(&state, &user, &uuid, &path).await?;
    if form.confirm.trim() != instance.name {
        return Ok(warn(&path, "Name does not match"));
    }
    Ok(match state.0.lifecycle.delete(instance.uuid).await {
        Ok(()) => done("/", &format!("Deleted {}", instance.name)),
        Err(error) => {
            let (_, message) = error_parts(&error);
            warn(&path, &message)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bento_types::{Instance, Visibility};

    fn form(name: &str) -> SettingsForm {
        SettingsForm {
            name: name.into(),
            vcpu: 2,
            memory_gib: 2.0,
            disk_gib: 20,
            nested: None,
            public: None,
            http_port: 8080,
        }
    }

    fn instance() -> Instance {
        let mut instance = crate::tests::instance(
            "00000000-0000-0000-0000-0000000166c7".parse().unwrap(),
            "web",
            bento_types::UserId(1),
            bento_types::State::Stopped,
            bento_types::DesiredState::Stopped,
            (2, 2048, 20),
        );
        instance.http_port = 8080;
        instance.visibility = Visibility::Private;
        instance
    }

    #[test]
    fn an_unchanged_form_plans_nothing() {
        let plan = plan_settings(&form("web"), &instance(), &[]).unwrap();
        assert_eq!(
            plan,
            SettingsPlan {
                resources: None,
                port: None,
                visibility: None,
                rename: None
            }
        );
    }

    #[test]
    fn each_changed_field_plans_its_own_step() {
        let mut changed = form("api");
        changed.vcpu = 4;
        changed.http_port = 9000;
        changed.public = Some("on".into());
        let plan = plan_settings(&changed, &instance(), &[]).unwrap();
        assert_eq!(plan.resources.map(|spec| spec.vcpu), Some(4));
        assert_eq!(plan.port, Some(9000));
        assert_eq!(plan.visibility, Some(Visibility::Public));
        assert_eq!(plan.rename.as_deref(), Some("api"));
    }

    #[test]
    fn switching_public_off_makes_the_instance_private_and_leaves_others() {
        let mut public = instance();
        public.visibility = Visibility::Public;
        let plan = plan_settings(&form("web"), &public, &[]).unwrap();
        assert_eq!(plan.visibility, Some(Visibility::Private));
        let mut off = instance();
        off.visibility = Visibility::Off;
        assert_eq!(
            plan_settings(&form("web"), &off, &[]).unwrap().visibility,
            None
        );
    }

    #[test]
    fn a_bad_field_is_refused_before_any_step() {
        let reserved = ["www".to_owned()];
        let mut bad = form("web");
        bad.vcpu = 0;
        assert_eq!(
            plan_settings(&bad, &instance(), &reserved),
            Err(SettingsRefused::Resources)
        );
        let mut bad = form("web");
        bad.disk_gib = 10;
        assert_eq!(
            plan_settings(&bad, &instance(), &reserved),
            Err(SettingsRefused::DiskShrink)
        );
        let mut bad = form("web");
        bad.http_port = 0;
        assert_eq!(
            plan_settings(&bad, &instance(), &reserved),
            Err(SettingsRefused::Port)
        );
        assert!(matches!(
            plan_settings(&form("www"), &instance(), &reserved),
            Err(SettingsRefused::Name(NameRefused::Reserved(_)))
        ));
    }
}
