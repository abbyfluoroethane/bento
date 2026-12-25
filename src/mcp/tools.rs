//! The tools an AI app sees. Each one is a call or two to the API, as the user
//! who approved the app, so it can do nothing that user could not.

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Request, header};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, ErrorData, Implementation, ServerCapabilities, ServerConfig,
};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::auth::{INTERNAL_KEY, INTERNAL_USER};
use crate::config::Config;
use crate::types::User;

/// Who a request acts for, and through which app.
#[derive(Debug, Clone)]
pub struct Caller {
    pub user: User,
    pub client: String,
}

#[derive(Clone)]
pub struct Tools {
    api: Router,
    key: String,
    base_domain: String,
    instance_domain: String,
    tool_router: ToolRouter<Self>,
}

/// The API, as one user. An error is the message for the app.
struct Api<'a> {
    tools: &'a Tools,
    user: &'a User,
}

impl Api<'_> {
    async fn call(&self, method: Method, path: &str, body: Value) -> Result<Value, String> {
        let body = if body.is_null() { Body::empty() } else { Body::from(body.to_string()) };
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(INTERNAL_KEY, &self.tools.key)
            .header(INTERNAL_USER, self.user.id.0)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .map_err(|error| error.to_string())?;
        let Ok(response) = self.tools.api.clone().oneshot(request).await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 16 << 20).await;
        let answer: Value = serde_json::from_slice(&body.map_err(|error| error.to_string())?)
            .unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(answer);
        }
        Err(answer["error"].as_str().map_or_else(|| status.to_string(), str::to_owned))
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        self.call(Method::GET, path, Value::Null).await
    }
    async fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        self.call(Method::POST, path, body).await
    }

    async fn list(&self) -> Result<Vec<Value>, String> {
        let mut answer = self.get("/api/instances").await?;
        Ok(answer["instances"].as_array_mut().map(std::mem::take).unwrap_or_default())
    }

    async fn find(&self, name: &str) -> Result<Value, String> {
        let vm = self.list().await?.into_iter().find(|vm| vm["name"] == name);
        vm.ok_or_else(|| format!("no VM named {name:?} is visible to you"))
    }
}

/// The API path of a VM.
fn path(vm: &Value) -> String {
    format!("/api/instances/{}", vm["uuid"].as_str().unwrap_or_default())
}

fn done(outcome: Result<Value, String>) -> Result<CallToolResult, ErrorData> {
    Ok(match outcome {
        Ok(value) => CallToolResult::success(vec![ContentBlock::text(format!("{value:#}"))]),
        Err(message) => CallToolResult::error(vec![ContentBlock::text(message)]),
    })
}

fn without(mut value: Value, fields: &[&str]) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.retain(|field, _| !fields.contains(&&**field));
    }
    value
}

/// A VM in a list, without what only a closer look needs.
fn brief(vm: Value) -> Value {
    let current = vm["hardware"] == "current";
    let vm = without(vm, &["mac", "uuid", "base_checksum"]);
    if current { without(vm, &["hardware"]) } else { vm }
}

/// The last point of each chart.
fn latest(metrics: &Value) -> Value {
    let last = |series: &str| {
        metrics[series]["value"].as_array().and_then(|values| values.last()).cloned()
    };
    json!({
        "cpu_pct": last("cpu_pct"),
        "memory_used_mib": last("memory_used_mib"),
        "memory_total_mib": metrics["memory_total_mib"],
        "storage_used_gib": metrics["storage_used_gib"],
    })
}

impl Tools {
    pub fn new(api: Router, key: String, config: &Config) -> Self {
        Self {
            api,
            key,
            base_domain: config.base_domain.clone(),
            instance_domain: config.instance_domain.clone(),
            tool_router: Self::tool_router(),
        }
    }

    /// Notes the call in the journal and returns the API as its user.
    fn act<'a>(&'a self, parts: &'a Parts, tool: &str, vm: &str) -> Result<Api<'a>, ErrorData> {
        let caller = parts.extensions.get::<Caller>();
        let caller =
            caller.ok_or_else(|| ErrorData::internal_error("the request has no account", None))?;
        tracing::info!(user = %caller.user.name, client = caller.client, tool, vm, "MCP tool call");
        Ok(Api { tools: self, user: &caller.user })
    }

    /// Adds how to reach a VM.
    fn describe(&self, mut vm: Value) -> Value {
        let name = vm["name"].as_str().unwrap_or_default().to_owned();
        vm["ssh"] = format!("ssh {name}@{}", self.base_domain).into();
        if vm["visibility"] != "off" {
            vm["url"] = format!("https://{name}.{}", self.instance_domain).into();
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
    /// The new VM's name: lowercase letters, numbers and hyphens, 63
    /// characters at most. It becomes the SSH user and the subdomain.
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
    /// Share identical memory pages with other VMs. Turn it off for a
    /// workload that needs isolation. It cannot be changed later.
    #[serde(skip_serializing_if = "Option::is_none")]
    ksm: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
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
    /// The VM's name again, to confirm. The VM and its disk are deleted
    /// for good.
    confirm_name: String,
}

#[tool_router(router = tool_router)]
impl Tools {
    /// Lists the VMs you own and the VMs shared with you, with each one's state,
    /// size, address, your access level, and the node it runs on. `hardware`
    /// appears only when it is `restart-pending`: a new size waits for a full stop
    /// and start. get_vm shows the rest of one VM.
    #[tool(annotations(title = "List VMs", read_only_hint = true))]
    async fn list_vms(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "list_vms", "")?;
        done(api.list().await.map(|vms| {
            let vms: Vec<Value> = vms.into_iter().map(|vm| brief(self.describe(vm))).collect();
            json!({ "vms": vms })
        }))
    }

    /// Shows one VM in full: state, size, image, the node it runs on, address, MAC
    /// address, UUID, website settings, how to reach it over SSH, and its current
    /// processor, memory and disk use.
    #[tool(annotations(title = "Show a VM", read_only_hint = true))]
    async fn get_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<VmName>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "get_vm", &input.name)?;
        let shown = async {
            let vm = api.find(&input.name).await?;
            let usage = api.get(&format!("{}/metrics?window=300", path(&vm))).await?;
            let mut vm = self.describe(vm);
            vm["usage"] = latest(&usage);
            Ok(vm)
        };
        done(shown.await)
    }

    /// Tells you how to open a shell in a VM over SSH. It runs nothing and changes
    /// nothing: you run the returned command yourself, so you need an SSH client
    /// and outbound SSH. Without them this tool cannot help. Run `check` first, and
    /// follow `setup` if this machine's key is not linked to the person's account
    /// yet. Connecting starts a stopped VM.
    #[tool(annotations(title = "Get a shell in a VM", read_only_hint = true))]
    async fn shell(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<VmName>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "shell", &input.name)?;
        done(api.find(&input.name).await.map(|vm| {
            let vm = self.describe(vm);
            json!({
                "ssh": vm["ssh"],
                "state": vm["state"],
                "note": "you have sudo, glhf",
                "check": format!(
                    "ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new {} whoami",
                    self.base_domain
                ),
                "setup": SHELL_SETUP,
            })
        }))
    }

    /// Lists the images a new VM can be made from, the architectures this Bento has
    /// nodes for, the default image and sizes, and the names that are reserved.
    #[tool(annotations(title = "List images", read_only_hint = true))]
    async fn list_images(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "list_images", "")?;
        done(api.get("/api/create-options").await)
    }

    /// Lists the nodes VMs run on: each one's size, what is in use now and what has
    /// been provisioned to VMs. `provisioned` counts the VMs of every account on
    /// this Bento. `visible_to_you` counts only the VMs that list_vms shows you, so
    /// it can be lower.
    #[tool(annotations(title = "List nodes", read_only_hint = true))]
    async fn list_nodes(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "list_nodes", "")?;
        let listed = async {
            let (nodes, vms) = (api.get("/api/machines?window=300").await?, api.list().await?);
            let nodes =
                nodes.as_array().cloned().unwrap_or_default().into_iter().map(|mut node| {
                    node["usage"] = latest(&node);
                    node["visible_to_you"] =
                        vms.iter().filter(|vm| vm["node"] == node["name"]).count().into();
                    without(node, &["cpu_pct", "memory_used_mib"])
                });
            Ok(nodes.collect::<Value>())
        };
        done(listed.await)
    }

    /// Lists the user names on this Bento, for sharing a VM.
    #[tool(annotations(title = "List users", read_only_hint = true))]
    async fn list_users(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "list_users", "")?;
        done(api.get("/api/user-names").await)
    }

    /// Lists who a VM is shared with and at what level. Only the VM's owner can see
    /// this.
    #[tool(annotations(title = "List a VM's shares", read_only_hint = true))]
    async fn list_shares(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<VmName>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "list_shares", &input.name)?;
        let shares =
            async { api.get(&format!("{}/shares", path(&api.find(&input.name).await?))).await };
        done(shares.await)
    }

    /// Creates a VM and starts it. It gets its own address and an SSH login under
    /// its name. Its website is off until update_vm sets a visibility.
    #[tool(annotations(title = "Create a VM", destructive_hint = false))]
    async fn create_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<CreateVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "create_vm", &input.name)?;
        done(api.post("/api/instances", json!(input)).await.map(|vm| self.describe(vm)))
    }

    /// Starts, stops or restarts a VM. Stopping or restarting closes any open
    /// sessions on it. Needs manage access.
    #[tool(annotations(title = "Start, stop or restart a VM", destructive_hint = true))]
    async fn power_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<PowerVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "power_vm", &input.name)?;
        let changed = async {
            let path = path(&api.find(&input.name).await?);
            let action = json!(input.action);
            api.post(&format!("{path}/{}", action.as_str().unwrap_or_default()), Value::Null)
                .await?;
            api.get(&path).await.map(|vm| self.describe(vm))
        };
        done(changed.await)
    }

    /// Changes a VM: its name, size, website port or website visibility. A new size
    /// needs the VM down, so a running VM is stopped, changed and started again,
    /// which closes any open sessions. The rest applies at once. A refusal says
    /// what had already changed. Needs manage access.
    #[tool(annotations(title = "Change a VM", destructive_hint = true))]
    async fn update_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<UpdateVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "update_vm", &input.name)?;
        let mut size = json!({ "restart": true });
        for (field, value) in [
            ("vcpu", json!(input.vcpu)),
            ("memory_mib", json!(input.memory_mib)),
            ("disk_gib", json!(input.disk_gib)),
            ("nested", json!(input.nested)),
        ] {
            if !value.is_null() {
                size[field] = value;
            }
        }
        let resized = size.as_object().is_some_and(|size| size.len() > 1);
        // The size goes first: it is the step a machine can refuse.
        let steps = [
            ("resize", resized.then_some(size)),
            ("rename", input.new_name.map(|name| json!({ "new_name": name }))),
            ("port", input.http_port.map(|port| json!({ "port": port }))),
            ("visibility", input.visibility.map(|level| json!({ "visibility": level }))),
        ];
        let changed = async {
            let path = path(&api.find(&input.name).await?);
            let mut done = Vec::new();
            for (step, body) in steps {
                let Some(body) = body else { continue };
                if let Err(error) = api.post(&format!("{path}/{step}"), body).await {
                    let done = if done.is_empty() { "nothing".to_owned() } else { done.join(", ") };
                    return Err(format!(
                        "{error}. Already changed: {done}. Call get_vm to see the VM as it is now."
                    ));
                }
                done.push(step);
            }
            api.get(&path).await.map(|vm| self.describe(vm))
        };
        done(changed.await)
    }

    /// Copies a VM to a new VM with its own name and address. The source is shut
    /// down for the duration of the copy and started again after. The copy belongs
    /// to you. Needs manage access to the source.
    #[tool(annotations(title = "Clone a VM", destructive_hint = true))]
    async fn clone_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<CloneVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "clone_vm", &input.name)?;
        let cloned = async {
            let vm = api.find(&input.name).await?;
            let path = path(&vm);
            let running = vm["state"] != "stopped";
            if running {
                api.post(&format!("{path}/stop"), Value::Null).await?;
            }
            let body = json!({ "name": input.new_name, "disk_gib": input.disk_gib.unwrap_or(0) });
            let copy = api.post(&format!("{path}/copy"), body).await;
            if running && let Err(error) = api.post(&format!("{path}/start"), Value::Null).await {
                let copied = match copy {
                    Ok(_) => "the copy was made".to_owned(),
                    Err(refusal) => format!("the copy failed: {refusal}"),
                };
                return Err(format!(
                    "{copied}. {} is down: it was stopped for the copy and did not start again: {error}",
                    input.name
                ));
            }
            copy.map(|copy| self.describe(copy))
        };
        done(cloned.await)
    }

    /// Shares a VM with one user or with everyone on this Bento, at a level, or
    /// takes that access away. Only the VM's owner can share it.
    #[tool(annotations(title = "Share a VM", destructive_hint = true))]
    async fn share_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<ShareVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "share_vm", &input.name)?;
        let shared = async {
            let base = path(&api.find(&input.name).await?);
            let user = input.user.filter(|user| !user.is_empty());
            let level = Some(json!(input.level)).filter(|level| level != "none");
            match (user, input.everyone.unwrap_or(false), level) {
                (None, true, level) => {
                    api.call(Method::PUT, &format!("{base}/everyone"), json!({ "level": level }))
                        .await?;
                }
                (Some(user), false, Some(level)) => {
                    api.post(&format!("{base}/shares"), json!({ "user": user, "level": level }))
                        .await?;
                }
                (Some(user), false, None) => {
                    let user = utf8_percent_encode(&user, NON_ALPHANUMERIC);
                    api.call(Method::DELETE, &format!("{base}/shares/{user}"), Value::Null).await?;
                }
                _ => return Err("name one user, or set everyone, and not both".to_owned()),
            }
            api.get(&format!("{base}/shares")).await
        };
        done(shared.await)
    }

    /// Deletes a VM and its disk for good. This cannot be undone. Pass the VM's
    /// name twice. Only the VM's owner can delete it.
    #[tool(annotations(title = "Delete a VM", destructive_hint = true))]
    async fn delete_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<DeleteVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let api = self.act(&parts, "delete_vm", &input.name)?;
        let deleted = async {
            if input.confirm_name != input.name {
                return Err("confirm_name must repeat the VM's name exactly; nothing was deleted"
                    .to_owned());
            }
            let path = path(&api.find(&input.name).await?);
            api.call(Method::DELETE, &path, Value::Null).await?;
            Ok(json!({ "deleted": input.name }))
        };
        done(deleted.await)
    }
}

const SHELL_SETUP: &str = "Run `check` in the background and read its output as it arrives: it \
    can wait up to 3 minutes. If it shows the person's name, email and subnet, the key is linked \
    and `ssh` works. If it prints a link, give the person the link and the fingerprint at once, \
    and let them confirm in their own browser. Then run `check` again. If it says `Permission \
    denied`, this machine offered no usable key: ask the person before you make one \
    with `ssh-keygen -t ed25519`.";

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("bento", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Bento hosts virtual machines. These tools act as the signed-in person, with \
                 their access: a VM they own, or one shared with them at connect or manage \
                 level. Refer to a VM by its name. Stopping, restarting, resizing or \
                 cloning a VM interrupts whatever is running on it, and deleting one cannot be \
                 undone, so confirm with the person before any of those.",
            )
    }
}
