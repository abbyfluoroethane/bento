//! JSON routes for what the dashboard shows beyond instance rows: the
//! machine cards and their charts, an instance's charts, the create form's
//! choices, and the operator pages (SPEC 17.4, 17.7, 18.3, 19.6). Each one
//! returns the figures the server-rendered pages compute, so a client needs
//! no other source.

use std::collections::HashMap;
use std::time::Duration;

use axum::extract::{Extension, Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use bento_types::{HostId, User};
use serde::{Deserialize, Serialize};

use crate::{
    AppState, HandlerError, HostMetrics, Point, StatusError, can_read_instance, instance_id,
    is_operator, json_response,
};

/// A time series as two parallel arrays, oldest first: Unix seconds and the
/// value at each.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SeriesJson {
    pub(crate) at: Vec<i64>,
    pub(crate) value: Vec<f64>,
}

fn series(points: &[Point]) -> SeriesJson {
    SeriesJson {
        at: points.iter().map(|point| point.at).collect(),
        value: points.iter().map(|point| point.value).collect(),
    }
}

/// The chart window from `?window=` in seconds: one hour by default, one
/// minute to one day, the span the sampler holds (SPEC 17.7).
fn window(params: &HashMap<String, String>) -> Duration {
    let seconds = params
        .get("window")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(3600)
        .clamp(60, 86_400);
    Duration::from_secs(seconds)
}

/// What the instances on one machine have provisioned. Only the instances
/// that machine holds count against it (SPEC 8.1).
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct ProvisionedJson {
    pub(crate) instances: u64,
    pub(crate) vcpu: u64,
    pub(crate) memory_mib: u64,
    pub(crate) disk_gib: u64,
}

/// One machine card (SPEC 17.4). Sizes and usage come from [`crate::Metrics`],
/// which may be the placeholder; `provisioned` is summed from instance rows.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct MachineJson {
    pub(crate) host_id: HostId,
    pub(crate) name: String,
    pub(crate) cpu_count: u64,
    pub(crate) memory_total_mib: u64,
    pub(crate) storage_total_gib: u64,
    /// Real bytes on the storage volume, not virtual disk size.
    pub(crate) storage_used_gib: f64,
    pub(crate) provisioned: ProvisionedJson,
    pub(crate) cpu_pct: SeriesJson,
    pub(crate) memory_used_mib: SeriesJson,
    /// `true` while the figures are generated rather than measured (SPEC 17.7).
    pub(crate) placeholder: bool,
}

fn machine_json(host: HostMetrics, all: &[bento_types::Instance]) -> MachineJson {
    let mut provisioned = ProvisionedJson::default();
    for instance in all.iter().filter(|i| i.host_id == host.host_id) {
        provisioned.instances += 1;
        provisioned.vcpu += u64::from(instance.vcpu);
        provisioned.memory_mib += instance.memory_mib;
        provisioned.disk_gib += instance.disk_gib;
    }
    MachineJson {
        host_id: host.host_id,
        name: host.host_name,
        cpu_count: host.cpu_count,
        memory_total_mib: host.memory_total_mib,
        storage_total_gib: host.storage_total_gib,
        storage_used_gib: host.storage_used_gib,
        provisioned,
        cpu_pct: series(&host.cpu_pct),
        memory_used_mib: series(&host.memory_used_mib),
        placeholder: host.placeholder,
    }
}

/// Every machine, one entry each in host order, never a deployment total
/// (SPEC 8.1, 17.4). Empty before the first reading.
pub(crate) async fn list_machines(
    State(state): State<AppState>,
    Extension(_user): Extension<User>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, HandlerError> {
    let hosts = state.0.metrics.hosts(window(&params)).await?;
    let all = state.0.store.instances().await?;
    let machines: Vec<MachineJson> = hosts
        .into_iter()
        .map(|host| machine_json(host, &all))
        .collect();
    Ok(json_response(StatusCode::OK, &machines))
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct InstanceMetricsJson {
    pub(crate) cpu_pct: SeriesJson,
    pub(crate) memory_used_mib: SeriesJson,
    /// The instance's provisioned memory, the ceiling of its memory chart.
    pub(crate) memory_total_mib: u64,
    /// Real size of the overlay, not its virtual size (SPEC 17.7).
    pub(crate) storage_used_gib: f64,
    pub(crate) placeholder: bool,
}

/// One instance's charts. A share reads them as the owner does; a stranger
/// gets the same 404 as for an unknown UUID.
pub(crate) async fn instance_metrics(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
    AxumPath(uuid): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, HandlerError> {
    let instance = state.0.store.instance(instance_id(&uuid)?).await?;
    if !can_read_instance(&state, &instance, &user).await {
        return Err(StatusError::new(StatusCode::NOT_FOUND, "not found").into());
    }
    let metrics = state
        .0
        .metrics
        .instance(instance.uuid, window(&params))
        .await?;
    Ok(json_response(
        StatusCode::OK,
        &InstanceMetricsJson {
            cpu_pct: series(&metrics.cpu_pct),
            memory_used_mib: series(&metrics.memory_used_mib),
            memory_total_mib: instance.memory_mib,
            storage_used_gib: metrics.storage_used_gib,
            placeholder: metrics.placeholder,
        },
    ))
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct DefaultsJson {
    pub(crate) vcpu: u32,
    pub(crate) memory_mib: u64,
    pub(crate) disk_gib: u64,
}

impl From<crate::CreateDefaults> for DefaultsJson {
    fn from(defaults: crate::CreateDefaults) -> Self {
        Self {
            vcpu: defaults.vcpu,
            memory_mib: defaults.memory_mib,
            disk_gib: defaults.disk_gib,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CreateOptionsJson {
    /// Images that can back a new instance. A retired image cannot
    /// (SPEC 7.1).
    pub(crate) images: Vec<String>,
    /// Every architecture of the machines that take new instances. The form
    /// shows a select only when there is more than one (SPEC 17.4).
    pub(crate) arches: Vec<bento_types::Arch>,
    pub(crate) defaults: DefaultsJson,
    /// Names an instance may not take (SPEC 10.4), so the form can refuse
    /// one before the request.
    pub(crate) reserved_names: Vec<String>,
}

/// The choices behind the create form.
pub(crate) async fn create_options(
    State(state): State<AppState>,
    Extension(_user): Extension<User>,
) -> Result<Response, HandlerError> {
    let images = state
        .0
        .store
        .images()
        .await?
        .into_iter()
        .filter(|image| !image.is_retired())
        .map(|image| image.name)
        .collect();
    let arches = state.0.store.fleet_arches().await?;
    Ok(json_response(
        StatusCode::OK,
        &CreateOptionsJson {
            images,
            arches,
            defaults: state.0.defaults.into(),
            reserved_names: state.0.reserved_names.clone(),
        },
    ))
}

fn operator_only(state: &AppState, user: &User) -> Result<(), HandlerError> {
    if is_operator(state, user) {
        Ok(())
    } else {
        Err(StatusError::new(StatusCode::FORBIDDEN, "operator only").into())
    }
}

/// One account and what it holds, for the operator's users page (SPEC 19.6).
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct UserRowJson {
    pub(crate) name: String,
    pub(crate) email: String,
    pub(crate) operator: bool,
    pub(crate) provisioned: ProvisionedJson,
    pub(crate) cpu_pct: f64,
    pub(crate) memory_used_mib: u64,
    pub(crate) storage_used_gib: f64,
    pub(crate) placeholder: bool,
}

/// Every account, sorted by name. Operators only (SPEC 19.6).
pub(crate) async fn list_users(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
) -> Result<Response, HandlerError> {
    operator_only(&state, &user)?;
    let accounts = state.0.store.users().await?;
    let mut rows = Vec::with_capacity(accounts.len());
    for account in accounts {
        let usage = state.0.store.usage_for(account.id).await?;
        // A user with no reading yet shows zeros, as on the page.
        let metrics = state.0.metrics.user(account.id).await.unwrap_or_default();
        rows.push(UserRowJson {
            operator: state.0.operators.contains(&account.name),
            name: account.name,
            email: account.email,
            provisioned: ProvisionedJson {
                instances: usage.instances,
                vcpu: usage.vcpu,
                memory_mib: usage.memory_mib,
                disk_gib: usage.disk_gib,
            },
            cpu_pct: metrics.cpu_pct,
            memory_used_mib: metrics.memory_used_mib,
            storage_used_gib: metrics.storage_used_gib,
            placeholder: metrics.placeholder,
        });
    }
    rows.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(json_response(StatusCode::OK, &rows))
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ConfigJson {
    pub(crate) base_domain: String,
    pub(crate) instance_domain: String,
    /// The documented database path (SPEC 16.3).
    pub(crate) db_path: String,
    pub(crate) defaults: DefaultsJson,
    pub(crate) reserved_names: Vec<String>,
    /// Sorted, so the answer is stable.
    pub(crate) operators: Vec<String>,
    /// Every key of the configuration file, secrets redacted.
    pub(crate) settings: Vec<crate::Setting>,
}

/// The deployment's settings as `serve` read them. Operators only
/// (SPEC 19.6). It holds no secret: the configuration file's keys and
/// client secrets never reach the API.
pub(crate) async fn show_config(
    State(state): State<AppState>,
    Extension(user): Extension<User>,
) -> Result<Response, HandlerError> {
    operator_only(&state, &user)?;
    let mut operators: Vec<String> = state.0.operators.iter().cloned().collect();
    operators.sort();
    Ok(json_response(
        StatusCode::OK,
        &ConfigJson {
            base_domain: state.0.base_domain.clone(),
            instance_domain: state.0.instance_domain.clone(),
            db_path: state.0.db_path.clone(),
            defaults: state.0.defaults.into(),
            reserved_names: state.0.reserved_names.clone(),
            operators,
            settings: state.0.settings.clone(),
        },
    ))
}
