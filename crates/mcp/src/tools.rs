//! The tools an MCP client can call.
//!
//! A tool does nothing of its own. It makes the same requests the
//! dashboard makes, to the same JSON API, as the account that approved the
//! client. So a tool can do what that account can do and no more, the
//! sharing levels apply unchanged, and a refusal carries the
//! API's own message. The API router here is a private copy that trusts
//! [`crate::USER_HEADER`]; it is never served.

use axum::body::Body;
use http::{Method, Request, StatusCode, header, request::Parts};
use http_body_util::BodyExt;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt;

/// The account a request acts as, and the client it came through. Set by
/// the bearer check in `lib.rs` and read by every tool.
#[derive(Debug, Clone)]
pub(crate) struct Caller {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) client: String,
}

#[derive(Clone)]
pub(crate) struct Tools {
    api: axum::Router,
    base_domain: String,
    instance_domain: String,
    tool_router: ToolRouter<Self>,
}

/// What a tool hands back when the API refused: the API's own sentence.
type Refusal = String;

fn caller(parts: &Parts) -> Result<&Caller, ErrorData> {
    parts
        .extensions
        .get::<Caller>()
        .ok_or_else(|| ErrorData::internal_error("the request carries no account", None))
}

fn done(outcome: Result<Value, Refusal>) -> Result<CallToolResult, ErrorData> {
    Ok(match outcome {
        Ok(value) => CallToolResult::success(vec![ContentBlock::text(
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
        )]),
        Err(message) => CallToolResult::error(vec![ContentBlock::text(message)]),
    })
}

fn segment(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

#[derive(Debug, Deserialize, JsonSchema)]
struct VmName {
    /// The VM's name.
    name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateVm {
    /// The new VM's name: lowercase letters, numbers and hyphens, 63
    /// characters at most. It becomes the SSH user and the subdomain.
    name: String,
    /// An image name from list_images. Omit for the default image.
    image: Option<String>,
    /// `x86_64` or `aarch64`. Omit to let Bento pick a node with room.
    arch: Option<String>,
    /// Number of vCPUs. Omit for the default.
    vcpu: Option<u32>,
    /// Memory in MiB. Omit for the default.
    memory_mib: Option<u64>,
    /// Disk size in GiB. Omit for the default. A disk can only grow later.
    disk_gib: Option<u64>,
    /// Allow running VMs inside this VM.
    nested: Option<bool>,
    /// Share identical memory pages with other VMs. Turn it off for a
    /// workload that needs isolation. It cannot be changed later.
    ksm: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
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

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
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

impl Website {
    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Private => "private",
            Self::Public => "public",
        }
    }
}

/// The parts of an update that are done. An update is more than one
/// request, so a refusal halfway has to say what changed before it.
/// The step that was refused may still have done part of its work, such as
/// a size that was saved before the start failed, so no refusal says that
/// nothing changed.
#[derive(Default)]
struct Applied(Vec<&'static str>);

const CHECK: &str = "Call get_vm to see the VM as it is now.";

impl Applied {
    fn refuse(&self, error: Refusal) -> Refusal {
        if self.0.is_empty() {
            return format!("{error}. {CHECK}");
        }
        format!("{error}. Already changed: {}. {CHECK}", self.0.join(", "))
    }
}

impl UpdateVm {
    /// The body of a resize, or `None` when no size changes.
    fn resize_body(&self) -> Option<Value> {
        let mut fields = serde_json::Map::new();
        if let Some(vcpu) = self.vcpu {
            fields.insert("vcpu".to_owned(), json!(vcpu));
        }
        if let Some(memory) = self.memory_mib {
            fields.insert("memory_mib".to_owned(), json!(memory));
        }
        if let Some(disk) = self.disk_gib {
            fields.insert("disk_gib".to_owned(), json!(disk));
        }
        if let Some(nested) = self.nested {
            fields.insert("nested".to_owned(), json!(nested));
        }
        (!fields.is_empty()).then_some(Value::Object(fields))
    }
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

#[derive(Debug, Deserialize, JsonSchema)]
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

impl Tools {
    pub(crate) fn new(api: axum::Router, base_domain: String, instance_domain: String) -> Self {
        Self {
            api,
            base_domain,
            instance_domain,
            tool_router: Self::tool_router(),
        }
    }

    /// One request to the JSON API as `caller`.
    async fn api(
        &self,
        caller: &Caller,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, Refusal> {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(crate::USER_HEADER, caller.id.to_string());
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let request = request.body(body).map_err(|error| error.to_string())?;
        let response = match self.api.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .map_err(|error| error.to_string())?
            .to_bytes();
        let value: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        if status.is_success() {
            return Ok(value);
        }
        Err(match value.get("error").and_then(Value::as_str) {
            Some(message) => message.to_owned(),
            None if status == StatusCode::NOT_FOUND => "not found".to_owned(),
            None => format!("the request failed ({status})"),
        })
    }

    /// The VM called `name`, among those the caller can see.
    async fn find(&self, caller: &Caller, name: &str) -> Result<Value, Refusal> {
        let listed = self
            .api(caller, Method::GET, "/api/instances", None)
            .await?;
        listed
            .get("instances")
            .and_then(Value::as_array)
            .and_then(|all| {
                all.iter()
                    .find(|vm| vm.get("name").and_then(Value::as_str) == Some(name))
            })
            .cloned()
            .ok_or_else(|| format!("no VM named {name:?} is visible to you"))
    }

    /// Refuses a name no VM may have. Whether another VM has it is known
    /// only when it is claimed.
    async fn check_name(&self, caller: &Caller, name: &str) -> Result<(), Refusal> {
        if !bento_types::valid_name(name) {
            return Err(bento_types::BAD_NAME.to_owned());
        }
        let options = self
            .api(caller, Method::GET, "/api/create-options", None)
            .await?;
        let reserved = options
            .get("reserved_names")
            .and_then(Value::as_array)
            .is_some_and(|all| all.iter().any(|one| one.as_str() == Some(name)));
        if reserved {
            return Err(bento_types::reserved_name_message(name));
        }
        Ok(())
    }

    /// Adds what a person would want next to a VM: how to reach it.
    fn describe(&self, mut vm: Value) -> Value {
        let name = vm.get("name").and_then(Value::as_str).map(str::to_owned);
        if let (Some(name), Some(fields)) = (name, vm.as_object_mut()) {
            fields.insert(
                "ssh".to_owned(),
                json!(format!("ssh {name}@{}", self.base_domain)),
            );
            // An address that answers nothing is worse than none.
            if matches!(
                fields.get("visibility").and_then(Value::as_str),
                Some("private" | "public")
            ) {
                fields.insert(
                    "url".to_owned(),
                    json!(format!("https://{name}.{}", self.instance_domain)),
                );
            }
        }
        vm
    }

    /// Runs `change` with the VM stopped, and starts it again if it was
    /// up, even when the change is refused.
    async fn while_stopped<F>(
        &self,
        caller: &Caller,
        vm: &Value,
        change: F,
    ) -> Result<Value, Refusal>
    where
        F: AsyncFnOnce() -> Result<Value, Refusal>,
    {
        let uuid = uuid_of(vm)?;
        let up = vm.get("state").and_then(Value::as_str) != Some("stopped");
        if up {
            self.api(
                caller,
                Method::POST,
                &format!("/api/instances/{uuid}/stop"),
                None,
            )
            .await?;
        }
        let outcome = change().await;
        if up {
            let started = self
                .api(
                    caller,
                    Method::POST,
                    &format!("/api/instances/{uuid}/start"),
                    None,
                )
                .await;
            if let Err(error) = started {
                return Err(match outcome {
                    Ok(_) => {
                        format!("the change was made, but the VM did not start again: {error}")
                    }
                    Err(refusal) => format!(
                        "{refusal}. The VM is down: it was stopped for this change and did not \
                         start again: {error}"
                    ),
                });
            }
        }
        outcome
    }
}

fn uuid_of(vm: &Value) -> Result<String, Refusal> {
    vm.get("uuid")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "the VM has no id".to_owned())
}

fn audit(caller: &Caller, tool: &str, vm: Option<&str>) {
    tracing::info!(user = %caller.name, client = %caller.client, tool, vm, "mcp tool call");
}

#[tool_router(router = tool_router)]
impl Tools {
    /// Lists the VMs you own and the VMs shared with you, with each one's
    /// state, size, address, your access level, and the node it runs on.
    /// `hardware` appears only when it is `restart-pending`: a new size waits
    /// for a full stop and start. get_vm shows the rest of one VM.
    #[tool(annotations(title = "List VMs", read_only_hint = true))]
    async fn list_vms(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "list_vms", None);
        done(
            self.api(caller, Method::GET, "/api/instances", None)
                .await
                .map(|mut listed| {
                    let vms = listed
                        .get_mut("instances")
                        .map(Value::take)
                        .and_then(|all| match all {
                            Value::Array(all) => Some(all),
                            _ => None,
                        })
                        .unwrap_or_default();
                    json!({ "vms": vms.into_iter().map(|vm| brief(self.describe(vm))).collect::<Vec<_>>() })
                }),
        )
    }

    /// Shows one VM in full: state, size, image, the node it runs on,
    /// address, MAC address, UUID, website settings, how to reach it over
    /// SSH, and its current processor, memory and disk use.
    #[tool(annotations(title = "Show a VM", read_only_hint = true))]
    async fn get_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<VmName>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "get_vm", Some(&input.name));
        done(
            async {
                let vm = self.find(caller, &input.name).await?;
                let uuid = uuid_of(&vm)?;
                let mut vm = self.describe(vm);
                // Usage is extra. A VM whose usage cannot be read is still shown.
                if let Ok(metrics) = self
                    .api(
                        caller,
                        Method::GET,
                        &format!("/api/instances/{uuid}/metrics?window=300"),
                        None,
                    )
                    .await
                    && let Some(fields) = vm.as_object_mut()
                {
                    fields.insert("usage".to_owned(), latest(&metrics));
                }
                Ok(vm)
            }
            .await,
        )
    }

    /// Tells you how to open a shell in a VM over SSH. It runs nothing and
    /// changes nothing: you run the returned command yourself, so you need
    /// an SSH client and outbound SSH. Without them this tool cannot help.
    /// Run `check` first, and follow `setup` if this machine's key is not
    /// linked to the person's account yet. Connecting starts a stopped VM.
    #[tool(annotations(title = "Get a shell in a VM", read_only_hint = true))]
    async fn shell(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<VmName>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "shell", Some(&input.name));
        done(self.find(caller, &input.name).await.map(|vm| {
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

    /// Lists the images a new VM can be made from, the architectures this
    /// Bento has nodes for, the default image and sizes, and the names that
    /// are reserved.
    #[tool(annotations(title = "List images", read_only_hint = true))]
    async fn list_images(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "list_images", None);
        done(
            self.api(caller, Method::GET, "/api/create-options", None)
                .await,
        )
    }

    /// Lists the nodes VMs run on: each one's size, what is in use now and
    /// what has been provisioned to VMs. `provisioned` counts the VMs of
    /// every account on this Bento. `visible_to_you` counts only the VMs
    /// that list_vms shows you, so it can be lower.
    #[tool(annotations(title = "List nodes", read_only_hint = true))]
    async fn list_nodes(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "list_nodes", None);
        done(
            async {
                let mut listed = self
                    .api(caller, Method::GET, "/api/machines?window=300", None)
                    .await?;
                let mine = self
                    .api(caller, Method::GET, "/api/instances", None)
                    .await?;
                let mine = mine.get("instances").and_then(Value::as_array);
                if let Some(nodes) = listed.as_array_mut() {
                    for node in nodes {
                        let now = latest(node);
                        let visible = mine.map_or(0, |vms| {
                            vms.iter()
                                .filter(|vm| vm.get("node") == node.get("name"))
                                .count()
                        });
                        if let Some(fields) = node.as_object_mut() {
                            // A chart's worth of samples is noise here. Keep
                            // the last.
                            fields.remove("cpu_pct");
                            fields.remove("memory_used_mib");
                            fields.insert("usage".to_owned(), now);
                            fields.insert("visible_to_you".to_owned(), json!(visible));
                        }
                    }
                }
                Ok(listed)
            }
            .await,
        )
    }

    /// Lists the user names on this Bento, for sharing a VM.
    #[tool(annotations(title = "List users", read_only_hint = true))]
    async fn list_users(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "list_users", None);
        done(self.api(caller, Method::GET, "/api/user-names", None).await)
    }

    /// Lists who a VM is shared with and at what level. Only the VM's owner
    /// can see this.
    #[tool(annotations(title = "List a VM's shares", read_only_hint = true))]
    async fn list_shares(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<VmName>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "list_shares", Some(&input.name));
        done(
            async {
                let uuid = uuid_of(&self.find(caller, &input.name).await?)?;
                self.api(
                    caller,
                    Method::GET,
                    &format!("/api/instances/{uuid}/shares"),
                    None,
                )
                .await
            }
            .await,
        )
    }

    /// Creates a VM and starts it. It gets its own address and an SSH login
    /// under its name. Its website is off until update_vm sets a visibility.
    #[tool(annotations(title = "Create a VM", destructive_hint = false))]
    async fn create_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<CreateVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "create_vm", Some(&input.name));
        let mut body = json!({ "name": input.name });
        let fields = body.as_object_mut().expect("an object");
        if let Some(image) = input.image {
            fields.insert("image".to_owned(), json!(image));
        }
        if let Some(arch) = input.arch {
            fields.insert("arch".to_owned(), json!(arch));
        }
        if let Some(vcpu) = input.vcpu {
            fields.insert("vcpu".to_owned(), json!(vcpu));
        }
        if let Some(memory) = input.memory_mib {
            fields.insert("memory_mib".to_owned(), json!(memory));
        }
        if let Some(disk) = input.disk_gib {
            fields.insert("disk_gib".to_owned(), json!(disk));
        }
        if let Some(nested) = input.nested {
            fields.insert("nested".to_owned(), json!(nested));
        }
        if let Some(ksm) = input.ksm {
            fields.insert("ksm".to_owned(), json!(ksm));
        }
        done(
            self.api(caller, Method::POST, "/api/instances", Some(body))
                .await
                .map(|vm| self.describe(vm)),
        )
    }

    /// Starts, stops or restarts a VM. Stopping or restarting closes any
    /// open sessions on it. Needs manage access.
    #[tool(annotations(title = "Start, stop or restart a VM", destructive_hint = true))]
    async fn power_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<PowerVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "power_vm", Some(&input.name));
        let action = match input.action {
            PowerAction::Start => "start",
            PowerAction::Stop => "stop",
            PowerAction::Restart => "restart",
        };
        done(
            async {
                let uuid = uuid_of(&self.find(caller, &input.name).await?)?;
                self.api(
                    caller,
                    Method::POST,
                    &format!("/api/instances/{uuid}/{action}"),
                    None,
                )
                .await?;
                // The API acknowledges the action. Show the VM as it is now.
                self.api(caller, Method::GET, &format!("/api/instances/{uuid}"), None)
                    .await
                    .map(|vm| self.describe(vm))
            }
            .await,
        )
    }

    /// Changes a VM: its name, size, website port or website visibility.
    /// A new name or size needs the VM down, so a running VM is stopped,
    /// changed and started again, which closes any open sessions. The port
    /// and the visibility apply at once. A refusal says what had already
    /// changed. Needs manage access.
    #[tool(annotations(title = "Change a VM", destructive_hint = true))]
    async fn update_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<UpdateVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "update_vm", Some(&input.name));
        done(
            async {
                let vm = self.find(caller, &input.name).await?;
                let path = |action: &str| -> Result<String, Refusal> {
                    Ok(format!("/api/instances/{}/{action}", uuid_of(&vm)?))
                };
                let rename = input.new_name.as_deref().filter(|new| *new != input.name);
                if let Some(new_name) = rename {
                    // Asked before the VM stops for a name it cannot have.
                    self.check_name(caller, new_name).await?;
                }
                let resize = input.resize_body();

                let mut applied = Applied::default();
                let outcome: Result<(), Refusal> = async {
                    if let Some(new_name) = rename {
                        // The new size goes in the same stop.
                        self.while_stopped(caller, &vm, async || {
                            let body = json!({ "new_name": new_name });
                            let mut after = self
                                .api(caller, Method::POST, &path("rename")?, Some(body))
                                .await?;
                            applied.0.push("name");
                            if let Some(body) = resize {
                                after = self
                                    .api(caller, Method::POST, &path("resize")?, Some(body))
                                    .await?;
                                applied.0.push("size");
                            }
                            Ok(after)
                        })
                        .await?;
                    } else if let Some(mut body) = resize {
                        // One request: Bento stops and starts the VM itself.
                        body["restart"] = json!(true);
                        self.api(caller, Method::POST, &path("resize")?, Some(body))
                            .await?;
                        applied.0.push("size");
                    }
                    if let Some(port) = input.http_port {
                        let body = json!({ "port": port });
                        self.api(caller, Method::POST, &path("port")?, Some(body))
                            .await?;
                        applied.0.push("port");
                    }
                    if let Some(visibility) = input.visibility {
                        let body = json!({ "visibility": visibility.as_str() });
                        self.api(caller, Method::POST, &path("visibility")?, Some(body))
                            .await?;
                        applied.0.push("visibility");
                    }
                    Ok(())
                }
                .await;
                outcome.map_err(|error| applied.refuse(error))?;
                let last = self
                    .api(
                        caller,
                        Method::GET,
                        &format!("/api/instances/{}", uuid_of(&vm)?),
                        None,
                    )
                    .await?;
                Ok(self.describe(last))
            }
            .await,
        )
    }

    /// Copies a VM to a new VM with its own name and address. The source
    /// is shut down for the duration of the copy and started again after.
    /// The copy belongs to you. Needs manage access to the source.
    #[tool(annotations(title = "Clone a VM", destructive_hint = true))]
    async fn clone_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<CloneVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "clone_vm", Some(&input.name));
        done(
            async {
                let vm = self.find(caller, &input.name).await?;
                let uuid = uuid_of(&vm)?;
                let mut body = json!({ "name": input.new_name });
                if let Some(disk) = input.disk_gib {
                    body["disk_gib"] = json!(disk);
                }
                self.while_stopped(caller, &vm, async || {
                    self.api(
                        caller,
                        Method::POST,
                        &format!("/api/instances/{uuid}/copy"),
                        Some(body),
                    )
                    .await
                })
                .await
                .map(|copy| self.describe(copy))
            }
            .await,
        )
    }

    /// Shares a VM with one user or with everyone on this Bento, at a
    /// level, or takes that access away. Only the VM's owner can share it.
    #[tool(annotations(title = "Share a VM", destructive_hint = true))]
    async fn share_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<ShareVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "share_vm", Some(&input.name));
        let level = match input.level {
            ShareLevel::Visit => Some("visit"),
            ShareLevel::Connect => Some("connect"),
            ShareLevel::Manage => Some("manage"),
            ShareLevel::None => None,
        };
        done(
            async {
                let everyone = input.everyone.unwrap_or(false);
                let user = input.user.as_deref().filter(|user| !user.is_empty());
                if everyone == user.is_some() {
                    return Err("name one user, or set everyone, and not both".to_owned());
                }
                let uuid = uuid_of(&self.find(caller, &input.name).await?)?;
                let shares = format!("/api/instances/{uuid}/shares");
                match (user, level) {
                    (None, level) => {
                        self.api(
                            caller,
                            Method::PUT,
                            &format!("/api/instances/{uuid}/everyone"),
                            Some(json!({ "level": level })),
                        )
                        .await?;
                    }
                    (Some(user), Some(level)) => {
                        self.api(
                            caller,
                            Method::POST,
                            &shares,
                            Some(json!({ "user": user, "level": level })),
                        )
                        .await?;
                    }
                    (Some(user), None) => {
                        self.api(
                            caller,
                            Method::DELETE,
                            &format!("{shares}/{}", segment(user)),
                            None,
                        )
                        .await?;
                    }
                }
                self.api(caller, Method::GET, &shares, None).await
            }
            .await,
        )
    }

    /// Deletes a VM and its disk for good. This cannot be undone. Pass the
    /// VM's name twice. Only the VM's owner can delete it.
    #[tool(annotations(title = "Delete a VM", destructive_hint = true))]
    async fn delete_vm(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(input): Parameters<DeleteVm>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller(&parts)?;
        audit(caller, "delete_vm", Some(&input.name));
        done(
            async {
                if input.confirm_name != input.name {
                    return Err(
                        "confirm_name must repeat the VM's name exactly; nothing was deleted"
                            .to_owned(),
                    );
                }
                let uuid = uuid_of(&self.find(caller, &input.name).await?)?;
                self.api(
                    caller,
                    Method::DELETE,
                    &format!("/api/instances/{uuid}"),
                    None,
                )
                .await?;
                Ok(json!({ "deleted": input.name }))
            }
            .await,
        )
    }
}

/// How an agent links the key of the machine it runs on. The SSH frontend
/// does the linking; this only says how to follow it.
const SHELL_SETUP: &str = "Run `check` in the background and read its output as it arrives: it \
    can wait up to 3 minutes. If it shows the person's name, email and subnet, the key is linked \
    and `ssh` works. If it prints a link, give the person the link and the fingerprint at once, \
    and let them confirm in their own browser. Then run `check` again. If it says `Permission \
    denied`, this machine offered no usable key: ask the person before you make one \
    with `ssh-keygen -t ed25519`.";

/// A VM as a list shows it. The fields that go are the ones nobody picks a
/// VM by. A pending restart stays, because it needs an action.
fn brief(mut vm: Value) -> Value {
    if let Some(fields) = vm.as_object_mut() {
        for field in ["mac", "uuid", "base_checksum"] {
            fields.remove(field);
        }
        if fields.get("hardware").and_then(Value::as_str) == Some("current") {
            fields.remove("hardware");
        }
    }
    vm
}

/// The newest sample of each series in a metrics answer, with the totals
/// beside it. A series is `{at: [...], value: [...]}`, oldest first.
fn latest(metrics: &Value) -> Value {
    let last = |series: &str| {
        metrics
            .get(series)
            .and_then(|s| s.get("value"))
            .and_then(Value::as_array)
            .and_then(|values| values.last())
            .cloned()
            .unwrap_or(Value::Null)
    };
    let mut usage = json!({
        "cpu_pct": last("cpu_pct"),
        "memory_used_mib": last("memory_used_mib"),
    });
    for field in [
        "memory_total_mib",
        "storage_used_gib",
        "storage_total_gib",
        "placeholder",
    ] {
        if let Some(value) = metrics.get(field) {
            usage[field] = value.clone();
        }
    }
    usage
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("bento", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Bento hosts virtual machines. These tools act as the signed-in person, with \
                 their access: a VM they own, or one shared with them at connect or manage \
                 level. Refer to a VM by its name. Stopping, restarting, resizing, renaming or \
                 cloning a VM interrupts whatever is running on it, and deleting one cannot be \
                 undone, so confirm with the person before any of those.",
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Some clients do not follow a `$ref` inside a tool's input schema,
    /// and show the model a parameter with no type. Every schema is
    /// written out in full.
    #[test]
    fn every_tool_has_a_description_and_a_schema_without_references() {
        let tools = Tools::tool_router().list_all();
        assert_eq!(tools.len(), 13);
        for tool in tools {
            assert!(
                tool.description.as_deref().is_some_and(|d| d.len() > 20),
                "{} has no description",
                tool.name
            );
            let schema = serde_json::to_string(&tool.input_schema).unwrap();
            assert!(!schema.contains("$ref"), "{}: {schema}", tool.name);
            let hints = tool.annotations.as_ref();
            assert!(
                hints.is_some_and(|a| a.read_only_hint.is_some() || a.destructive_hint.is_some()),
                "{} does not say whether it changes anything",
                tool.name
            );
        }
    }
}
