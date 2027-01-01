//! The tools an AI app sees. Reads go straight to the store and metrics;
//! mutations call the API as the user who approved the app.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use axum::{
    Router,
    body::Body,
    http::{Method, Request, header, request::Parts},
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use rmcp::handler::server::{router::tool::ToolRouter, tool::Extension, wrapper::Parameters};
use rmcp::model::{
    CallToolResult, ContentBlock, ErrorData, Implementation, ServerCapabilities, ServerConfig,
};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::api::App;
use crate::auth::{INTERNAL_KEY, INTERNAL_USER};
use crate::store::Usage as StoreUsage;
use crate::types::{Access, HostId, State, User, UserId, Visibility, Vm, VmId};

#[derive(Debug, Clone)]
pub struct Caller {
    pub user: User,
    pub client: String,
}

#[derive(Clone)]
pub struct Tools {
    inner: Arc<ToolsInner>,
}

struct ToolsInner {
    app: Arc<App>,
    api: Router,
    key: String,
    tool_router: ToolRouter<Tools>,
    list_cache: RwLock<HashMap<UserId, (u64, u64, Instant, String)>>,
}

struct Api<'a> {
    tools: &'a Tools,
    user: &'a User,
}

fn fmt_err(e: anyhow::Error) -> String {
    format!("{e:#}")
}
fn vm_path(id: VmId) -> String {
    format!("/api/instances/{id}")
}

impl Api<'_> {
    fn app(&self) -> &App {
        &self.tools.inner.app
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> Result<Value, String> {
        let body = if body.is_null() { Body::empty() } else { Body::from(body.to_string()) };
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(INTERNAL_KEY, &self.tools.inner.key)
            .header(INTERNAL_USER, self.user.id.0)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .map_err(|e| e.to_string())?;
        let Ok(resp) = self.tools.inner.api.clone().oneshot(req).await;
        let status = resp.status();
        let bytes =
            axum::body::to_bytes(resp.into_body(), 16 << 20).await.map_err(|e| e.to_string())?;
        let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(answer);
        }
        Err(answer["error"].as_str().map_or_else(|| status.to_string(), str::to_owned))
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        self.call(Method::POST, path, body).await
    }

    fn find(&self, name: &str) -> Result<(Vm, Access), String> {
        self.app()
            .store
            .visible_vm_named(self.user.id, name)
            .map_err(fmt_err)?
            .ok_or_else(|| format!("no VM named {name:?} is visible to you"))
    }

    fn show(&self, id: VmId) -> Result<Value, String> {
        let (vm, access) =
            self.app().store.authorize(self.user.id, id, Access::Connect).map_err(fmt_err)?;
        Ok(self.tools.vm_value(vm, access))
    }

    fn shares_of(&self, id: VmId) -> Result<Value, String> {
        let store = &self.app().store;
        store.authorize(self.user.id, id, Access::Owner).map_err(fmt_err)?;
        Ok(
            json!({ "everyone": store.everyone_share(id).map_err(fmt_err)?, "users": store.shares(id).map_err(fmt_err)? }),
        )
    }
}

fn done(outcome: Result<Value, String>) -> Result<CallToolResult, ErrorData> {
    Ok(match outcome {
        Ok(v) => CallToolResult::success(vec![ContentBlock::text(format!("{v:#}"))]),
        Err(msg) => CallToolResult::error(vec![ContentBlock::text(msg)]),
    })
}

fn brief(mut vm: Value) -> Value {
    let current = vm["hardware"] == "current";
    if let Some(obj) = vm.as_object_mut() {
        for f in ["mac", "uuid", "base_checksum"] {
            obj.remove(f);
        }
        if current {
            obj.remove("hardware");
        }
    }
    vm
}

fn latest_usage(usage: crate::metrics::Usage, memory_total_mib: u64) -> Value {
    let storage_used_gib = usage.storage_used_gib;
    let raw = serde_json::to_value(usage).unwrap_or(Value::Null);
    let last = |k: &str| raw[k]["value"].as_array().and_then(|v| v.last()).cloned();
    json!({
        "cpu_pct": last("cpu_pct"), "memory_used_mib": last("memory_used_mib"),
        "memory_total_mib": memory_total_mib, "storage_used_gib": storage_used_gib,
    })
}

#[derive(Serialize)]
struct VmView {
    #[serde(flatten)]
    vm: Vm,
    access: Access,
    shared_with_me: bool,
    ssh: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
}

impl Tools {
    pub fn new(app: Arc<App>, api: Router, key: String) -> Self {
        Self {
            inner: Arc::new(ToolsInner {
                app,
                api,
                key,
                tool_router: Self::tool_router(),
                list_cache: RwLock::default(),
            }),
        }
    }

    fn act<'a>(&'a self, parts: &'a Parts, tool: &str, vm: &str) -> Result<Api<'a>, ErrorData> {
        let caller = parts
            .extensions
            .get::<Caller>()
            .ok_or_else(|| ErrorData::internal_error("the request has no account", None))?;
        tracing::info!(user = %caller.user.name, client = caller.client, tool, vm, "MCP tool call");
        Ok(Api { tools: self, user: &caller.user })
    }

    fn vm_value(&self, vm: Vm, access: Access) -> Value {
        let cfg = &self.inner.app.config;
        let ssh = format!("ssh {}@{}", vm.name, cfg.base_domain);
        let url = (vm.visibility != Visibility::Off)
            .then(|| format!("https://{}.{}", vm.name, cfg.instance_domain));
        serde_json::to_value(VmView {
            vm,
            access,
            shared_with_me: access != Access::Owner,
            ssh,
            url,
        })
        .unwrap_or(Value::Null)
    }

    fn describe(&self, mut vm: Value) -> Value {
        let cfg = &self.inner.app.config;
        let name = vm["name"].as_str().unwrap_or_default().to_owned();
        vm["ssh"] = format!("ssh {name}@{}", cfg.base_domain).into();
        if vm["visibility"] != "off" {
            vm["url"] = format!("https://{name}.{}", cfg.instance_domain).into();
        }
        vm
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct VmName {
    /// The VM's name.
    name: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct CreateVm {
    /// The new VM's name: lowercase letters, numbers and hyphens, 63 characters at most. It becomes the SSH user and the subdomain.
    name: String,
    /// An image name from list_images. Omit for the default image.
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    /// `x86_64` or `aarch64`. Omit to let Bento pick a node with room.
    #[serde(skip_serializing_if = "Option::is_none")]
    arch: Option<String>,
    /// Number of vCPUs. Omit for the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    vcpu: Option<u32>,
    /// Memory in MiB. Omit for the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_mib: Option<u64>,
    /// Disk size in GiB. Omit for the default. A disk can only grow later.
    #[serde(skip_serializing_if = "Option::is_none")]
    disk_gib: Option<u64>,
    /// Allow running VMs inside this VM.
    #[serde(skip_serializing_if = "Option::is_none")]
    nested: Option<bool>,
    /// Share identical memory pages with other VMs. Turn it off for a workload that needs isolation. It cannot be changed later.
    #[serde(skip_serializing_if = "Option::is_none")]
    ksm: Option<bool>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
enum PowerAction {
    Start,
    Stop,
    Restart,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PowerVm {
    /// The VM's name.
    name: String,
    /// What to do.
    action: PowerAction,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
enum Website {
    /// No website.
    Off,
    /// You and the people you share the VM with.
    Private,
    /// Anyone on the internet who has the address.
    Public,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UpdateVm {
    /// The VM's current name.
    name: String,
    /// A new name. The SSH user and the subdomain change with it.
    new_name: Option<String>,
    /// A new number of vCPUs.
    vcpu: Option<u32>,
    /// A new amount of memory in MiB.
    memory_mib: Option<u64>,
    /// A larger disk in GiB. A disk cannot shrink.
    disk_gib: Option<u64>,
    /// Whether the VM may run VMs of its own.
    nested: Option<bool>,
    /// The port inside the VM that its website is served from.
    http_port: Option<u16>,
    /// Who can open the VM's website.
    visibility: Option<Website>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CloneVm {
    /// The VM to copy.
    name: String,
    /// The name of the copy.
    new_name: String,
    /// A larger disk for the copy, in GiB. Omit to keep the source's size.
    disk_gib: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
enum ShareLevel {
    /// Open the VM's private website.
    Visit,
    /// Also SSH in, use the terminal and see the VM in the dashboard.
    Connect,
    /// Also start, stop and change the VM. Not delete it or share it.
    Manage,
    /// Take the access away.
    None,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ShareVm {
    /// The VM's name.
    name: String,
    /// The user to share with, from list_users. Omit when `everyone` is set.
    user: Option<String>,
    /// Share with every account on this Bento instead of one user.
    everyone: Option<bool>,
    /// The access to give, or `none` to remove it.
    level: ShareLevel,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DeleteVm {
    /// The VM's name.
    name: String,
    /// The VM's name again, to confirm. The VM and its disk are deleted for good.
    confirm_name: String,
}

#[tool_router(router = tool_router)]
impl Tools {
    /// Lists the VMs you own and the VMs shared with you, with each one's state, size, address, your access level, and the node it runs on. `hardware` appears only when it is `restart-pending`: a new size waits for a full stop and start. get_vm shows the rest of one VM.
    #[tool(annotations(title = "List VMs", read_only_hint = true))]
    async fn list_vms(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "list_vms", "")?;
        let app = api.app();
        let key = (app.store.version(), app.metrics.generation());
        let now = Instant::now();
        if let Some(cached) = self
            .inner
            .list_cache
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&api.user.id)
            .filter(|(sv, mg, at, _)| {
                (*sv, *mg) == key && now.duration_since(*at) < Duration::from_secs(30)
            })
            .map(|(_, _, _, s)| s.clone())
        {
            return Ok(CallToolResult::success(vec![ContentBlock::text(cached)]));
        }
        let text = match app.store.visible_vms(api.user.id).map_err(fmt_err) {
            Ok(vms) => {
                let vms: Vec<Value> =
                    vms.into_iter().map(|(vm, a)| brief(self.vm_value(vm, a))).collect();
                format!("{:#}", json!({ "vms": vms }))
            }
            Err(msg) => return Ok(CallToolResult::error(vec![ContentBlock::text(msg)])),
        };
        if (app.store.version(), app.metrics.generation()) == key {
            let mut cache = self.inner.list_cache.write().unwrap_or_else(PoisonError::into_inner);
            if cache.len() >= 64 && !cache.contains_key(&api.user.id) {
                cache.clear();
            }
            cache.insert(api.user.id, (key.0, key.1, now, text.clone()));
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    /// Shows one VM in full: state, size, image, the node it runs on, address, MAC address, UUID, website settings, how to reach it over SSH, and its current processor, memory and disk use.
    #[tool(annotations(title = "Show a VM", read_only_hint = true))]
    async fn get_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<VmName>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "get_vm", &input.name)?;
        done(api.find(&input.name).map(|(vm, access)| {
            let (mem, usage) =
                (vm.memory_mib, api.app().metrics.vm(vm.uuid, Duration::from_secs(300)));
            let mut out = self.vm_value(vm, access);
            out["usage"] = latest_usage(usage, mem);
            out
        }))
    }

    /// Tells you how to open a shell in a VM over SSH. It runs nothing and changes nothing: you run the returned command yourself, so you need an SSH client and outbound SSH. Without them this tool cannot help. Run `check` first, and follow `setup` if this machine's key is not linked to the person's account yet. Connecting starts a stopped VM.
    #[tool(annotations(title = "Get a shell in a VM", read_only_hint = true))]
    async fn shell(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<VmName>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "shell", &input.name)?;
        done(api.find(&input.name).map(|(vm, _)| {
            let base = &self.inner.app.config.base_domain;
            json!({
                "ssh": format!("ssh {}@{base}", vm.name), "state": vm.state, "note": "you have sudo, glhf",
                "check": format!("ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new {base} whoami"),
                "setup": SHELL_SETUP,
            })
        }))
    }

    /// Lists the images a new VM can be made from, the architectures this Bento has nodes for, the default image and sizes, and the names that are reserved.
    #[tool(annotations(title = "List images", read_only_hint = true))]
    async fn list_images(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "list_images", "")?;
        done(api.call(Method::GET, "/api/create-options", Value::Null).await)
    }

    /// Lists the nodes VMs run on: each one's size, what is in use now and what has been provisioned to VMs. `provisioned` counts the VMs of every account on this Bento. `visible_to_you` counts only the VMs that list_vms shows you, so it can be lower.
    #[tool(annotations(title = "List nodes", read_only_hint = true))]
    async fn list_nodes(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "list_nodes", "")?;
        done((|| -> Result<Value, String> {
            let app = api.app();
            let (hosts, all_vms) =
                (app.fleet.managed().map_err(fmt_err)?, app.store.vms().map_err(fmt_err)?);
            let mut visible_by_host: HashMap<HostId, usize> = HashMap::new();
            for (vm, _) in app.store.visible_vms(api.user.id).map_err(fmt_err)? {
                *visible_by_host.entry(vm.host_id).or_default() += 1;
            }
            Ok(Value::Array(hosts.into_iter().map(|h| {
                let usage = app.metrics.host(h.id, Duration::from_secs(300));
                let storage_used_gib = usage.storage_used_gib;
                json!({
                    "host_id": h.id.0, "name": h.name, "cpu_count": h.cpu_count,
                    "memory_total_mib": h.memory_mib, "storage_total_gib": h.storage_gib,
                    "storage_used_gib": storage_used_gib, "placeholder": false,
                    "provisioned": StoreUsage::of(all_vms.iter().filter(|vm| vm.host_id == h.id)),
                    "usage": latest_usage(usage, h.memory_mib),
                    "visible_to_you": visible_by_host.get(&h.id).copied().unwrap_or(0),
                })
            }).collect()))
        })())
    }

    /// Lists the user names on this Bento, for sharing a VM.
    #[tool(annotations(title = "List users", read_only_hint = true))]
    async fn list_users(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "list_users", "")?;
        done(
            api.app()
                .store
                .users()
                .map_err(fmt_err)
                .map(|u| json!(u.into_iter().map(|u| u.name).collect::<Vec<_>>())),
        )
    }

    /// Lists who a VM is shared with and at what level. Only the VM's owner can see this.
    #[tool(annotations(title = "List a VM's shares", read_only_hint = true))]
    async fn list_shares(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<VmName>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "list_shares", &input.name)?;
        done(api.find(&input.name).and_then(|(vm, _)| api.shares_of(vm.uuid)))
    }

    /// Creates a VM and starts it. It gets its own address and an SSH login under its name. Its website is off until update_vm sets a visibility.
    #[tool(annotations(title = "Create a VM", destructive_hint = false))]
    async fn create_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<CreateVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "create_vm", &input.name)?;
        done(api.post("/api/instances", json!(input)).await.map(|vm| self.describe(vm)))
    }

    /// Starts, stops or restarts a VM. Stopping or restarting closes any open sessions on it. Needs manage access.
    #[tool(annotations(title = "Start, stop or restart a VM", destructive_hint = true))]
    async fn power_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<PowerVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "power_vm", &input.name)?;
        let action = match input.action {
            PowerAction::Start => "start",
            PowerAction::Stop => "stop",
            PowerAction::Restart => "restart",
        };
        done(
            async {
                let (vm, _) = api.find(&input.name)?;
                api.post(&format!("{}/{action}", vm_path(vm.uuid)), Value::Null).await?;
                api.show(vm.uuid)
            }
            .await,
        )
    }

    /// Changes a VM: its name, size, website port or website visibility. A new size needs the VM down, so a running VM is stopped, changed and started again, which closes any open sessions. The rest applies at once. A refusal says what had already changed. Needs manage access.
    #[tool(annotations(title = "Change a VM", destructive_hint = true))]
    async fn update_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<UpdateVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "update_vm", &input.name)?;
        let mut resize = serde_json::Map::new();
        for (k, v) in [
            ("vcpu", input.vcpu.map(Value::from)),
            ("memory_mib", input.memory_mib.map(Value::from)),
            ("disk_gib", input.disk_gib.map(Value::from)),
            ("nested", input.nested.map(Value::from)),
        ] {
            if let Some(v) = v {
                resize.insert(k.into(), v);
            }
        }
        let resize = (!resize.is_empty()).then(|| {
            resize.insert("restart".into(), true.into());
            Value::Object(resize)
        });
        let steps = [
            ("resize", resize),
            ("rename", input.new_name.map(|n| json!({ "new_name": n }))),
            ("port", input.http_port.map(|p| json!({ "port": p }))),
            ("visibility", input.visibility.map(|v| json!({ "visibility": v }))),
        ];
        done(async {
            let (vm, _) = api.find(&input.name)?;
            let (path, mut applied) = (vm_path(vm.uuid), Vec::new());
            for (step, body) in steps {
                let Some(body) = body else { continue };
                if let Err(err) = api.post(&format!("{path}/{step}"), body).await {
                    let applied = if applied.is_empty() { "nothing".into() } else { applied.join(", ") };
                    return Err(format!("{err}. Already changed: {applied}. Call get_vm to see the VM as it is now."));
                }
                applied.push(step);
            }
            api.show(vm.uuid)
        }.await)
    }

    /// Copies a VM to a new VM with its own name and address. The source is shut down for the duration of the copy and started again after. The copy belongs to you. Needs manage access to the source.
    #[tool(annotations(title = "Clone a VM", destructive_hint = true))]
    async fn clone_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<CloneVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "clone_vm", &input.name)?;
        done(async {
            let (vm, _) = api.find(&input.name)?;
            let (path, running) = (vm_path(vm.uuid), vm.state != State::Stopped);
            if running { api.post(&format!("{path}/stop"), Value::Null).await?; }
            let copy = api.post(&format!("{path}/copy"), json!({ "name": input.new_name, "disk_gib": input.disk_gib.unwrap_or(0) })).await;
            if running && let Err(err) = api.post(&format!("{path}/start"), Value::Null).await {
                let copied = match copy { Ok(_) => "the copy was made".into(), Err(r) => format!("the copy failed: {r}") };
                return Err(format!("{copied}. {} is down: it was stopped for the copy and did not start again: {err}", input.name));
            }
            copy.map(|c| self.describe(c))
        }.await)
    }

    /// Shares a VM with one user or with everyone on this Bento, at a level, or takes that access away. Only the VM's owner can share it.
    #[tool(annotations(title = "Share a VM", destructive_hint = true))]
    async fn share_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<ShareVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "share_vm", &input.name)?;
        done(
            async {
                let (vm, _) = api.find(&input.name)?;
                let (base, user) = (vm_path(vm.uuid), input.user.filter(|u| !u.is_empty()));
                let level = Some(json!(input.level)).filter(|l| l != "none");
                match (user, input.everyone.unwrap_or(false), level) {
                    (None, true, level) => {
                        api.call(
                            Method::PUT,
                            &format!("{base}/everyone"),
                            json!({ "level": level }),
                        )
                        .await?
                    }
                    (Some(u), false, Some(l)) => {
                        api.post(&format!("{base}/shares"), json!({ "user": u, "level": l }))
                            .await?
                    }
                    (Some(u), false, None) => {
                        api.call(
                            Method::DELETE,
                            &format!("{base}/shares/{}", utf8_percent_encode(&u, NON_ALPHANUMERIC)),
                            Value::Null,
                        )
                        .await?
                    }
                    _ => return Err("name one user, or set everyone, and not both".into()),
                };
                api.shares_of(vm.uuid)
            }
            .await,
        )
    }

    /// Deletes a VM and its disk for good. This cannot be undone. Pass the VM's name twice. Only the VM's owner can delete it.
    #[tool(annotations(title = "Delete a VM", destructive_hint = true))]
    async fn delete_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<DeleteVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "delete_vm", &input.name)?;
        done(
            async {
                if input.confirm_name != input.name {
                    return Err(
                        "confirm_name must repeat the VM's name exactly; nothing was deleted"
                            .into(),
                    );
                }
                let (vm, _) = api.find(&input.name)?;
                api.call(Method::DELETE, &vm_path(vm.uuid), Value::Null).await?;
                Ok(json!({ "deleted": input.name }))
            }
            .await,
        )
    }
}

const SHELL_SETUP: &str = "Run `check` in the background and read its output as it arrives: it can wait up to 3 minutes. If it shows the person's name, email and subnet, the key is linked and `ssh` works. If it prints a link, give the person the link and the fingerprint at once, and let them confirm in their own browser. Then run `check` again. If it says `Permission denied`, this machine offered no usable key: ask the person before you make one with `ssh-keygen -t ed25519`.";

#[tool_handler(router = self.inner.tool_router)]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("bento", env!("CARGO_PKG_VERSION")))
            .with_instructions("Bento hosts virtual machines. These tools act as the signed-in person, with their access: a VM they own, or one shared with them at connect or manage level. Refer to a VM by its name. Stopping, restarting, resizing or cloning a VM interrupts whatever is running on it, and deleting one cannot be undone, so confirm with the person before any of those.")
    }
}
