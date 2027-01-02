//! MCP tool surface. Each tool forwards a typed operation to the bridge and
//! shapes the reply for the model.

use crate::assets::{self, AssetKind, AssetSource};
use crate::client::{CallError, Progress};
use crate::jobs::RenderJobs;
use crate::sessions::{
    Liveness, Sessions, Survey, Unreadable, find_blender, routed, routed_pid, survey,
};
use base64::Engine;
use bmcp_proto::{
    AnimateArgs, AssetArgs, BakeArgs, BatchArgs, ExecArgs, FailKind, FileAction, FileArgs,
    InspectArgs, LibraryAction, LibraryArgs, LookArgs, MaterialAction, MaterialArgs, MeasureArgs,
    MeshEditArgs, ModifierArgs, NodesArgs, ObjectArgs, Op, RenderAction, RenderArgs, Reply,
    SceneArgs, SetArgs, StageArgs, UndoArgs, UvArgs,
};
use rmcp::handler::server::{router::tool::ToolRouter, tool::ToolCallContext, wrapper::Parameters};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, GetPromptRequestParams,
    GetPromptResult, Implementation, ListPromptsResult, ListResourcesResult,
    PaginatedRequestParams, ProgressNotificationParam, Prompt, PromptArgument, PromptMessage,
    ReadResourceRequestParams, ReadResourceResult, RequestMetaObject, Resource, ResourceContents,
    Role, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{
    ErrorData as McpError, Peer, RoleServer, ServerHandler, schemars, tool, tool_handler,
    tool_router,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::io::Cursor;
use std::sync::Arc;

const INSTRUCTIONS: &str = include_str!("instructions.md");

/// What every tool takes on top of its own arguments.
#[derive(Deserialize, schemars::JsonSchema)]
struct Routing {
    /// Pid of the Blender instance this call is for. Default: the active one.
    #[serde(default)]
    instance: Option<u32>,
}

#[derive(Clone)]
pub struct BlenderServer {
    sessions: Arc<Sessions>,
    jobs: Arc<RenderJobs>,
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SessionAction {
    /// Show running Blender instances and which one is active.
    List,
    /// Make the instance with the given pid the active one.
    Use,
    /// Start a new Blender and make it active.
    Launch,
    /// Shut down a headless instance started by this server.
    Close,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionArgs {
    pub action: SessionAction,
    /// Process id, for use and close.
    #[serde(default)]
    pub pid: Option<u32>,
    /// For launch: run without a window (fast, good for batch work). Default false.
    #[serde(default)]
    pub headless: bool,
    /// For launch: a .blend file to open.
    #[serde(default)]
    pub file: Option<String>,
    /// For launch: pass --factory-startup to skip user addons and startup file. Default false.
    #[serde(default)]
    pub factory_startup: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AssetsAction {
    /// Find assets by words (in their name, categories and tags on Poly Haven).
    Search,
    /// Download an asset and bring it into the scene.
    Import,
    /// Mark `targets` as assets of the open file with catalog, tags,
    /// description and author, and render their previews.
    Mark,
    /// Clear the asset mark of `targets`.
    Unmark,
    /// List the catalogs of the library holding the open file (or `path`);
    /// with catalog, create that catalog first.
    Catalogs,
    /// List the assets of a .blend (`path`) without opening it: name,
    /// type, catalog, tags, description, author.
    InspectFile,
    /// Append (or link) one asset from a .blend (`path`, `name`, `type`)
    /// into `collection`; as_instance=true adds a collection as an instance.
    ImportAsset,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AssetsArgs {
    pub action: AssetsAction,
    /// Library: polyhaven (default; CC0 HDRIs, textures and models), sketchfab
    /// (user-made models, licences vary) or polypizza (low-poly models). Give
    /// the same source to import as to the search that found the id.
    #[serde(default)]
    pub source: Option<AssetSource>,
    /// For a Poly Haven search: which kind of asset (default texture).
    /// Sketchfab and Poly Pizza only have models.
    #[serde(default)]
    pub kind: Option<AssetKind>,
    /// For search: words to match, e.g. "brick wall" or "sunset".
    #[serde(default)]
    pub query: Option<String>,
    /// For import: the asset id from a search (the first column).
    #[serde(default)]
    pub id: Option<String>,
    /// For a Poly Haven import: 1k, 2k, 4k or 8k. Default 2k (1k for models).
    #[serde(default)]
    pub resolution: Option<String>,
    /// For importing a texture: object that receives the new material.
    #[serde(default)]
    pub object: Option<String>,
    /// For search: maximum results (default 20).
    #[serde(default)]
    pub limit: Option<usize>,
    /// For a Poly Haven texture search: leave out textures narrower than
    /// this many metres (the first of the two sizes on a line).
    #[serde(default)]
    pub min_width: Option<f64>,
    /// For a Poly Haven texture search: leave out textures wider than this
    /// many metres.
    #[serde(default)]
    pub max_width: Option<f64>,
    /// For a Poly Haven texture search: add one picture with the thumbnails
    /// of the first 16 hits, numbered like the lines. Default false.
    #[serde(default)]
    pub sheet: bool,
    /// For mark and unmark: "kind:Name" (object, collection, material,
    /// node_group, world, action); Name may be a glob.
    #[serde(default)]
    pub targets: Vec<String>,
    /// For mark and catalogs: catalog path such as "Furniture/Chairs",
    /// created in blender_assets.cats.txt when missing.
    #[serde(default)]
    pub catalog: Option<String>,
    /// For mark: tags added to each asset.
    #[serde(default)]
    pub tags: Vec<String>,
    /// For mark.
    #[serde(default)]
    pub description: Option<String>,
    /// For mark.
    #[serde(default)]
    pub author: Option<String>,
    /// For mark: render previews (default true).
    #[serde(default)]
    pub preview: Option<bool>,
    /// For catalogs, inspect_file and import_asset: the .blend file.
    #[serde(default)]
    pub path: Option<String>,
    /// For import_asset: the asset's name.
    #[serde(default)]
    pub name: Option<String>,
    /// For inspect_file and import_asset: object, collection, material,
    /// node_group, world or action.
    #[serde(default, rename = "type")]
    pub id_type: Option<String>,
    /// For import_asset: link instead of append.
    #[serde(default)]
    pub link: bool,
    /// For import_asset: collection that receives it (created if missing).
    #[serde(default)]
    pub collection: Option<String>,
    /// For import_asset of a collection: add an instance empty of it.
    /// Not `instance`: on every tool that is the Blender the call is for.
    #[serde(default)]
    pub as_instance: bool,
}

fn text_result(text: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text.into())])
}

fn error_result(text: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(text.into())])
}

pub fn reply_to_result(reply: Reply) -> CallToolResult {
    let data = reply.data;
    let mut content = Vec::with_capacity(1 + reply.blobs.len());
    if !reply.text.is_empty() {
        content.push(ContentBlock::text(reply.text));
    }
    for blob in reply.blobs {
        if blob.mime.starts_with("image/") {
            content.push(ContentBlock::image(
                base64::engine::general_purpose::STANDARD.encode(&blob.bytes),
                blob.mime,
            ));
        }
    }
    let mut result = CallToolResult::success(content);
    result.structured_content = data;
    result
}

/// One line about an instance: pid first (callers parse it), then versions,
/// mode and what its bridge supports.
fn instance_line(
    pid: u32,
    blender: &str,
    bridge: &str,
    headless: bool,
    capabilities: &[String],
) -> String {
    format!(
        "pid {pid} | Blender {blender} | bridge {bridge} | {} | capabilities: {}",
        if headless { "headless" } else { "interactive" },
        if capabilities.is_empty() {
            "none announced (older bridge: no batch, no revisions)".to_string()
        } else {
            capabilities.join(", ")
        }
    )
}

/// The instance line, with what a probe found when the instance is not live.
fn surveyed_line(i: &bmcp_proto::InstanceFile, state: &Liveness) -> String {
    let line = instance_line(
        i.pid,
        &i.blender_version,
        &i.bridge_version,
        i.headless,
        &i.capabilities,
    );
    match state.reason() {
        Some(why) => format!("{line} | {}: {why}", state.status().to_uppercase()),
        None => line,
    }
}

/// A discovery record or folder that could not be read, by name only.
fn unreadable_line(u: &Unreadable) -> String {
    format!(
        "? {}: UNREADABLE: {}",
        u.file.as_deref().unwrap_or("instances folder"),
        u.reason
    )
}

/// Explains the marks a survey's lines use.
fn survey_legend(survey: &Survey) -> String {
    let has = |status: &str| survey.instances.iter().any(|(_, s)| s.status() == status);
    let mut legend = String::new();
    if has("stale") {
        legend.push_str("; STALE = its bridge is gone, the file is left on disk");
    }
    if has("inaccessible") {
        legend.push_str("; INACCESSIBLE = its bridge could not be checked");
    }
    if !survey.unreadable.is_empty() {
        legend.push_str("; UNREADABLE = a discovery record or the folder could not be read");
    }
    legend
}

/// What a survey lets a caller conclude when no instance is live. Absence is
/// stated only when every record was read and every bridge was found gone.
fn survey_verdict(survey: &Survey) -> Option<String> {
    if survey.instances.iter().any(|(_, s)| *s == Liveness::Live) {
        return None;
    }
    let unchecked = survey.unreadable.len()
        + survey
            .instances
            .iter()
            .filter(|(_, s)| !matches!(s, Liveness::Stale(_)))
            .count();
    Some(if unchecked == 0 {
        "None of these is live. Use action=launch to start one.".to_string()
    } else {
        format!(
            "No live bridge confirmed, but {unchecked} could not be checked or read, so a \
             Blender may still be running behind them: do not take this as none running."
        )
    })
}

fn instance_json(
    pid: u32,
    blender: &str,
    bridge: &str,
    headless: bool,
    capabilities: &[String],
) -> Value {
    json!({
        "pid": pid,
        "blender_version": blender,
        "bridge_version": bridge,
        "headless": headless,
        "capabilities": capabilities,
    })
}

impl BlenderServer {
    pub fn new(sessions: Arc<Sessions>) -> Self {
        let mut tool_router = Self::tool_router();
        let routing = serde_json::to_value(schemars::schema_for!(Routing)).unwrap_or_default();
        for route in tool_router.map.values_mut() {
            let mut schema = route.attr.input_schema.as_ref().clone();
            if let Some(Value::Object(properties)) = schema.get_mut("properties") {
                properties.insert("instance".into(), routing["properties"]["instance"].clone());
            }
            route.attr.input_schema = Arc::new(schema);
            crate::schema::compact_tool(&mut route.attr);
        }
        Self {
            sessions,
            jobs: RenderJobs::new(),
            tool_router,
        }
    }

    /// Refuses what serde would drop without a word (a misspelt argument) or
    /// report without naming it (a wrong type), for a call and its steps.
    fn check_arguments(&self, tool: &str, args: &Map<String, Value>) -> Result<(), String> {
        let schema = |name: &str| self.tool_router.get(name).map(|t| t.input_schema.clone());
        let Some(own) = schema(tool) else {
            return Ok(());
        };
        check_against(tool, &own, args)?;
        let steps = (tool == "batch")
            .then(|| args.get("steps")?.as_array())
            .flatten();
        for (i, step) in steps.into_iter().flatten().enumerate() {
            let Some(op) = step.get("op").and_then(Value::as_str) else {
                return Err(format!(
                    "steps[{i}] needs 'op', the tool it calls: {{\"op\":\"object\",\"args\":{{...}}}}"
                ));
            };
            if let Some(extra) = step.as_object().and_then(|s| {
                s.keys()
                    .find(|k| !["op", "args", "id"].contains(&k.as_str()))
            }) {
                return Err(format!(
                    "steps[{i}]: unknown key '{extra}'; the tool's arguments go inside args"
                ));
            }
            if let (Some(known), Some(args)) =
                (schema(op), step.get("args").and_then(Value::as_object))
            {
                check_against(op, &known, args).map_err(|m| format!("steps[{i}]: {m}"))?;
            }
        }
        Ok(())
    }

    /// Runs one operation on the active instance. The error is the tool
    /// result to hand back as it is.
    #[allow(
        clippy::result_large_err,
        reason = "the error is the finished tool result, returned as it is"
    )]
    pub async fn call(&self, op: Op) -> Result<Reply, CallToolResult> {
        self.call_with(op, None).await
    }

    /// The reply when no Blender can be reached, with what to do about it.
    fn no_blender(&self, e: anyhow::Error) -> CallToolResult {
        let message = format!("{e:#}");
        error_result(if message.contains("session action=use") {
            // Already says what to do.
            message
        } else if self.sessions.cfg.remote.is_some() {
            format!(
                "{e:#}\nCheck that the remote Blender is running with BMCP_TCP_LISTEN set, and that --token (BMCP_TOKEN) is the token of its current process: it changes every time Blender starts."
            )
        } else {
            format!(
                "{e:#}\nOpen Blender with the rust-blender-mcp extension enabled (rust-blender-mcp install adds it), or call the session tool with action=launch."
            )
        })
    }

    /// Like call, forwarding progress events from Blender to the sender.
    #[allow(
        clippy::result_large_err,
        reason = "the error is the finished tool result, returned as it is"
    )]
    pub async fn call_with(
        &self,
        op: Op,
        progress: Option<Progress>,
    ) -> Result<Reply, CallToolResult> {
        let client = self
            .sessions
            .client()
            .await
            .map_err(|e| self.no_blender(e))?;
        match client.call(op, progress).await {
            Ok(reply) => Ok(reply),
            Err(CallError::Failed(f)) => Err(error_result(match f.kind {
                FailKind::Python => f.message,
                FailKind::Denied => format!("Denied: {}", f.message),
                FailKind::Invalid => format!("Invalid arguments: {}", f.message),
                FailKind::Cancelled => format!("Cancelled: {}", f.message),
                FailKind::Internal => format!("Internal error: {}", f.message),
            })),
            Err(CallError::Transport(msg)) => Err(error_result(format!(
                "Lost the connection to Blender: {msg}. Call again to reconnect; if that Blender is gone, the next call says so."
            ))),
        }
    }

    /// Runs an operation whose image blobs become one compressed picture:
    /// a labelled contact sheet for several tiles, a plain preview for one.
    async fn run_visual(
        &self,
        op: Op,
        max_side: u32,
        progress: Option<Progress>,
    ) -> Result<CallToolResult, McpError> {
        let look = matches!(op, Op::Look(_));
        let render = matches!(op, Op::Render(_));
        let reply = match self.call_with(op, progress).await {
            Ok(r) => r,
            Err(e) => return Ok(e),
        };
        let mut text = reply.text;
        let mut data = reply.data;
        if render && let Some(mut d) = data.take() {
            let remote = self.sessions.cfg.remote.is_some();
            let (d, lines) = tokio::task::spawn_blocking(move || {
                let why = "the files are on the remote Blender's machine";
                let lines = crate::images::annotate_cells(&mut d, None, remote.then_some(why));
                (d, lines)
            })
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            data = Some(d);
            for line in lines {
                text.push('\n');
                text.push_str(&line);
            }
        }
        let mut tiles: Vec<(String, Vec<u8>)> =
            reply.blobs.into_iter().map(|b| (b.name, b.bytes)).collect();
        if look && !tiles.is_empty() {
            let (done, line) = tokio::task::spawn_blocking(move || {
                let line = crate::images::look_overlays(&mut tiles, &mut data, max_side);
                ((tiles, data), line)
            })
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            (tiles, data) = done;
            match line {
                Ok(Some(line)) => {
                    text.push('\n');
                    text.push_str(&line);
                }
                Ok(None) => {}
                Err(e) => return Ok(error_result(format!("{e:#}"))),
            }
        }
        let mut content = vec![ContentBlock::text(text)];
        if !tiles.is_empty() && max_side > 0 {
            let jpeg = tokio::task::spawn_blocking(move || {
                if tiles.len() == 1 {
                    crate::images::preview(&tiles[0].1, max_side)
                } else {
                    crate::images::contact_sheet(&tiles, max_side)
                }
            })
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            match jpeg {
                Ok(bytes) => {
                    if let Some(Value::Object(data)) = &mut data
                        && let Ok((width, height)) = image::ImageReader::with_format(
                            Cursor::new(&bytes),
                            image::ImageFormat::Jpeg,
                        )
                        .into_dimensions()
                    {
                        data.insert("preview_size".into(), json!([width, height]));
                    }
                    content.push(ContentBlock::image(
                        base64::engine::general_purpose::STANDARD.encode(bytes),
                        "image/jpeg",
                    ));
                }
                Err(e) => content.push(ContentBlock::text(format!(
                    "(could not encode the image: {e:#})"
                ))),
            }
        }
        let mut result = CallToolResult::success(content);
        result.structured_content = data;
        Ok(result)
    }

    /// material action=texture_set: the image work runs here; only assign
    /// reaches Blender, as a material set with the written file.
    async fn texture_set(&self, args: MaterialArgs) -> Result<CallToolResult, McpError> {
        if self.sessions.cfg.read_only {
            return Ok(error_result("Denied: the server is in read-only mode."));
        }
        if !args.assign.is_empty() {
            if args.name.is_none() {
                return Ok(error_result(
                    "texture_set assign needs name: the material that receives the image",
                ));
            }
            if self.sessions.cfg.remote.is_some() {
                return Ok(error_result(
                    "texture_set writes files on this machine, which a --connect Blender cannot read; run it without assign and copy the file over",
                ));
            }
        }
        let work = args.clone();
        let done = tokio::task::spawn_blocking(move || crate::texsets::run(&work))
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        let (mut text, mut data) = match done {
            Ok(v) => v,
            Err(e) => return Ok(error_result(format!("{e:#}"))),
        };
        if !args.assign.is_empty() {
            let path = data["output"]["path"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let textures = match crate::texsets::assign_textures(&args.assign, &path) {
                Ok(t) => t,
                Err(e) => {
                    return Ok(error_result(format!(
                        "{e:#}\n(the image was written: {text})"
                    )));
                }
            };
            let set = MaterialArgs {
                action: MaterialAction::Set,
                name: args.name.clone(),
                textures,
                objects: args.objects.clone(),
                slot: args.slot,
                ..Default::default()
            };
            match self.call(Op::Material(set)).await {
                Ok(reply) => {
                    text.push('\n');
                    text.push_str(&reply.text);
                    data["assigned"] = reply.data.unwrap_or(Value::Null);
                }
                Err(mut e) => {
                    e.content.push(ContentBlock::text(format!(
                        "The image was written but not assigned: {text}"
                    )));
                    return Ok(e);
                }
            }
        }
        let mut res = text_result(text);
        res.structured_content = Some(data);
        Ok(res)
    }

    async fn run(&self, op: Op) -> Result<CallToolResult, McpError> {
        Ok(match self.call(op).await {
            Ok(reply) => reply_to_result(reply),
            Err(e) => e,
        })
    }
}

/// The arguments against the tool's own schema.
fn check_against(
    tool: &str,
    schema: &Map<String, Value>,
    args: &Map<String, Value>,
) -> Result<(), String> {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Ok(());
    };
    for (name, value) in args {
        if value.is_null() || name == "instance" {
            continue;
        }
        let Some(property) = properties.get(name) else {
            let accepted: Vec<&str> = properties.keys().map(String::as_str).collect();
            return Err(format!(
                "{tool} has no argument '{name}'. It takes: {}",
                accepted.join(", ")
            ));
        };
        let kind = property.get("type");
        let is_array = kind.is_some_and(|t| {
            t == "array"
                || t.as_array()
                    .is_some_and(|all| all.iter().all(|t| t == "array" || t == "null"))
        });
        if is_array && !value.is_array() {
            return Err(format!("{tool}: '{name}' must be a list, e.g. [{value}]"));
        }
    }
    Ok(())
}

/// Fields a render would silently leave unused.
fn configure_only_fields(a: &RenderArgs) -> Vec<&'static str> {
    [
        ("percentage", a.percentage.is_some()),
        ("adaptive_threshold", a.adaptive_threshold.is_some()),
        ("max_bounces", a.max_bounces.is_some()),
        ("film_transparent", a.film_transparent.is_some()),
        ("view_transform", a.view_transform.is_some()),
        ("exposure", a.exposure.is_some()),
        ("settings", a.settings.is_some()),
    ]
    .into_iter()
    .filter_map(|(name, set)| set.then_some(name))
    .collect()
}

#[tool_router]
impl BlenderServer {
    #[tool(
        description = "Run Python in Blender as one transaction. Returns printed output, the value of a trailing expression, and a diff of what changed in the scene. On an exception the scene is rolled back; the error says if that was not possible. Use it for anything the dedicated tools do not cover. Use read_only=true for scripts that only read: a read-write call always marks the file changed and adds an undo step."
    )]
    async fn exec(
        &self,
        Parameters(args): Parameters<ExecArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Exec(args)).await
    }

    #[tool(
        description = "Compact scene overview: settings, collections, and one line per object with the columns you pick. Filter by name glob, type, collection or selection. Start here to learn what exists. instances=true lists the evaluated instances. With view_layer_action it manages view layers instead: list them with their material override and per-collection exclude/holdout/indirect_only flags, create, activate, set those, or delete (each change is one undo step)."
    )]
    async fn scene(
        &self,
        Parameters(args): Parameters<SceneArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Scene(args)).await
    }

    #[tool(
        description = "Read-only lookups, picked by action. datablock (default): everything about one datablock or struct (target): its properties (those changed from default unless all=true), nested data, custom properties; works on any type through RNA introspection. docs: the Blender Python API read from the running Blender, so it matches this exact version: an operator, a type or a member for full signatures and enum values, or search by keywords (query); use it before guessing at an API. mesh: mesh geometry in bulk (object): counts and bounds, and on request vertex positions, faces, edges, normals or UVs, paged, with modifiers applied or in world space.",
        annotations(read_only_hint = true)
    )]
    async fn inspect(
        &self,
        Parameters(args): Parameters<InspectArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Inspect(args)).await
    }

    #[tool(
        description = "See the scene. Returns one image: several orthographic angles on a labelled sheet (default), the scene camera, the user's viewport, the camera across frames, saved viewpoints or cameras on one sheet, a free view (pose), a section, image datablocks and files, or a comparison of two images with difference metrics. Diagnostic shadings (clay, face_orientation, material_id, uv_checker, wireframe) expose form, flipped normals, material assignments and UVs; labels names objects in the picture, crop zooms into a detail, clip cuts away near or far geometry. Nothing in the scene changes.",
        annotations(read_only_hint = true)
    )]
    async fn look(
        &self,
        Parameters(args): Parameters<LookArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run_visual(Op::Look(args), 2048, None).await
    }

    #[tool(
        description = "Final render with the scene's engine (or an override): blocking still or animation (action=run, default), or a background worker from a checkpoint (start, then status, image with optional crop, cell and pass, or cancel). cameras or viewpoints render as cells, passes (with light groups and exposure variants) go to a multilayer EXR or PNGs, skip_existing resumes. settings reads the effective configuration (fields picks groups) and warns about conflicts such as GPU without a compute device; configure applies the typed fields and raw scene paths in `settings` as one undo step, returning the changes, what the engine cannot take, warnings and the effective result. buffer lists the layers and passes of the last foreground render with size and min/max/mean, and with output writes them (or `passes`) as EXR or PNG files. post denoises, grades and makes exposure variants of saved images (files, globs) in a background Blender, reporting size, sha256 and noise of each output. Output files report sha256 of their bytes and, for PNG, pixels_sha256 of the decoded samples at their stored bit depth and in stored order (EXIF orientation is hashed as a value, not applied) with size, sample format, colour chunks and the decompressed ICC profile; text, time and other EXIF metadata are left out, so pixel-identical renders match. It is an exact comparison of encoded samples, not a visual one: no colour conversion is applied. EXR, JPEG, movies, files past the per-call pixel budget and files changed since their sha256 get pixels_note instead (changed ones also current_sha256). status reports the pixel hash of the sha256 recorded when the cell finished; image re-reads the file and warns when it changed. For quick checks use look."
    )]
    async fn render(
        &self,
        Parameters(args): Parameters<RenderArgs>,
        meta: RequestMetaObject,
        peer: Peer<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let max_side = args.preview_size.unwrap_or(1024);
        if args.action != RenderAction::Post {
            let stray = crate::post::stray_fields(&args);
            if !stray.is_empty() {
                return Ok(error_result(format!(
                    "{} only apply to action=post",
                    stray.join(", ")
                )));
            }
        }
        if matches!(args.action, RenderAction::Run | RenderAction::Start) {
            let stray = configure_only_fields(&args);
            if !stray.is_empty() {
                return Ok(error_result(format!(
                    "{} only apply to action=configure: set them there, then render",
                    stray.join(", ")
                )));
            }
        }
        match args.action {
            RenderAction::Post => {
                if self.sessions.cfg.read_only {
                    return Ok(error_result("Denied: the server is in read-only mode."));
                }
                // Post runs its own Blender: later calls need not wait for it.
                crate::order::let_next_go();
                let blender = match find_blender(self.sessions.cfg.blender.as_deref()) {
                    Ok(b) => b,
                    Err(e) => return Ok(error_result(format!("{e:#}"))),
                };
                match crate::post::run(&blender, &args, max_side).await {
                    Ok(out) => {
                        let mut content = vec![ContentBlock::text(out.text)];
                        if let Some(jpeg) = out.sheet {
                            content.push(ContentBlock::image(
                                base64::engine::general_purpose::STANDARD.encode(jpeg),
                                "image/jpeg",
                            ));
                        }
                        let mut res = if out.failed {
                            CallToolResult::error(content)
                        } else {
                            CallToolResult::success(content)
                        };
                        res.structured_content = Some(out.data);
                        Ok(res)
                    }
                    Err(e) => Ok(error_result(format!("{e:#}"))),
                }
            }
            RenderAction::Start => {
                if self.sessions.cfg.read_only {
                    return Ok(error_result("Denied: the server is in read-only mode."));
                }
                if self.sessions.cfg.remote.is_some() {
                    return Ok(error_result(
                        "render start needs the server and Blender to share a disk, which a --connect session does not guarantee; use action=run, which renders inside the remote Blender.",
                    ));
                }
                // Refused as the blocking render refuses it, before anything
                // (a checkpoint, a worker) is created.
                if let Some(frames) = args.frames
                    && let Err(e) = bmcp_proto::render::check_frames(frames)
                {
                    return Ok(error_result(format!("Invalid arguments: {e}")));
                }
                let mut args = args;
                // One Blender plans, checkpoints and owns the job, whatever
                // becomes active meanwhile.
                let instance = match self.sessions.client().await {
                    Ok(client) => client.info.pid,
                    Err(e) => return Ok(self.no_blender(e)),
                };
                let id = RenderJobs::next_id();
                if args.output.is_none() {
                    let base = std::env::temp_dir()
                        .join(format!("bmcp_{id}"))
                        .to_string_lossy()
                        .replace('\\', "/");
                    let (output, format) = bmcp_proto::render::start_defaults(&base, &args);
                    args.output = Some(output);
                    if let Some(f) = format {
                        args.file_format = Some(f.into());
                    }
                }
                // The editing Blender checks every argument and lists the cells.
                // The turn is kept until the checkpoint is sent, so that no
                // later call changes the scene between the two.
                let planned = crate::order::keeping_turn(routed(
                    Some(instance),
                    self.call(Op::Render(args.clone())),
                ))
                .await;
                let mut plan = match planned {
                    Ok(reply) => reply.data.unwrap_or_default(),
                    Err(e) => return Ok(e),
                };
                // Outputs come back absolute, for the worker.
                if let Some(o) = plan["output"].as_str() {
                    args.output = Some(o.to_string());
                }
                let (min_gb, min_warning) = crate::jobs::min_free_gb();
                let mut warnings: Vec<String> = min_warning.into_iter().collect();
                let free = plan["disk"]["free_bytes"].as_u64();
                let disk = plan["disk"]["path"].as_str().unwrap_or("").to_string();
                // Before the checkpoint is written, then with its size.
                match crate::jobs::admit(free, min_gb, 0, &disk) {
                    Ok(w) => warnings.extend(w),
                    Err(e) => return Ok(error_result(e)),
                }
                let ckpt = std::env::temp_dir().join(format!(
                    "bmcp_ckpt_{}_{}.blend",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0)
                ));
                let ckpt_s = ckpt.to_string_lossy().replace('\\', "/");
                let save = Op::File(FileArgs {
                    action: FileAction::SaveCopy,
                    path: Some(ckpt_s),
                    ..Default::default()
                });
                if let Err(e) = routed(Some(instance), self.call(save)).await {
                    let _ = std::fs::remove_file(&ckpt);
                    return Ok(e);
                }
                let ckpt_bytes = std::fs::metadata(&ckpt).map(|m| m.len()).unwrap_or(0);
                if let Err(e) = crate::jobs::admit(free, min_gb, ckpt_bytes, &disk) {
                    let _ = std::fs::remove_file(&ckpt);
                    return Ok(error_result(e));
                }
                if let Some(planned) = plan["warnings"].as_array() {
                    warnings.extend(planned.iter().filter_map(|w| w.as_str().map(String::from)));
                }
                plan["warnings"] = json!(warnings);
                match self.jobs.start(
                    id,
                    Some(instance),
                    self.sessions.cfg.blender.as_deref(),
                    self.sessions.cfg.factory_startup,
                    ckpt,
                    &args,
                    &plan,
                ) {
                    Ok(data) => {
                        let cells = data["cells"].as_array().map_or(0, |c| c.len());
                        let mut text = format!(
                            "Started background render job {} with {cells} cell(s) -> {}. Poll with render(action='status', job_id='{}').",
                            data["job_id"].as_str().unwrap_or(""),
                            data["output"].as_str().unwrap_or(""),
                            data["job_id"].as_str().unwrap_or("")
                        );
                        if cells > 1 {
                            for c in data["cells"].as_array().into_iter().flatten() {
                                text.push_str(&format!(
                                    "\n  {} -> {}",
                                    c["camera"].as_str().unwrap_or("?"),
                                    c["output"].as_str().unwrap_or("?")
                                ));
                            }
                        }
                        if let Some(w) = data["warnings"].as_array().filter(|w| !w.is_empty()) {
                            text.push_str(&format!(
                                "\nWarnings: {}",
                                w.iter()
                                    .filter_map(|w| w.as_str())
                                    .collect::<Vec<_>>()
                                    .join("; ")
                            ));
                        }
                        let mut res = text_result(text);
                        res.structured_content = Some(data);
                        Ok(res)
                    }
                    Err(e) => Ok(error_result(format!("{e:#}"))),
                }
            }
            RenderAction::Status => match self.jobs.status(args.job_id.as_deref(), routed_pid()) {
                Ok((mut text, mut data)) => {
                    // One job's finished outputs get their pixel hashes, each
                    // decoded once and then cached.
                    if args.job_id.is_some() {
                        let jobs = self.jobs.clone();
                        let lines;
                        (data, lines) = tokio::task::spawn_blocking(move || {
                            let lines =
                                crate::images::annotate_cells(&mut data, Some(&jobs.pixels), None);
                            (data, lines)
                        })
                        .await
                        .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                        for line in lines {
                            text.push('\n');
                            text.push_str(&line);
                        }
                    }
                    let mut res = text_result(text);
                    res.structured_content = Some(data);
                    Ok(res)
                }
                Err(e) => Ok(error_result(format!("{e:#}"))),
            },
            RenderAction::Cancel => {
                let Some(id) = args.job_id.as_deref() else {
                    return Ok(error_result("cancel needs job_id"));
                };
                match self.jobs.cancel(id, routed_pid()) {
                    Ok((text, data)) => {
                        let mut res = text_result(text);
                        res.structured_content = Some(data);
                        Ok(res)
                    }
                    Err(e) => Ok(error_result(format!("{e:#}"))),
                }
            }
            RenderAction::Image => {
                let Some(id) = args.job_id.as_deref() else {
                    return Ok(error_result("image needs job_id"));
                };
                let (path, mut data, sha) = match self.jobs.output_for_image(
                    id,
                    args.camera.as_deref(),
                    args.pass.as_deref(),
                    routed_pid(),
                ) {
                    Ok(v) => v,
                    Err(e) => return Ok(error_result(format!("{e:#}"))),
                };
                if max_side == 0 {
                    let mut res = text_result(format!("Render job {id}: {}.", path.display()));
                    res.structured_content = Some(data);
                    return Ok(res);
                }
                let bytes = match std::fs::read(&path) {
                    Ok(b) => b,
                    Err(e) => return Ok(error_result(format!("reading {}: {e}", path.display()))),
                };
                let crop = args.crop;
                // A preview made from an EXR or TIFF output is not that output.
                let converted = data["source"]
                    .as_str()
                    .filter(|s| std::path::Path::new(s) != path)
                    .map(String::from);
                let (jobs, shown, recorded) = (self.jobs.clone(), path.clone(), sha.clone());
                let (encoded, pixels) = tokio::task::spawn_blocking(move || {
                    let mut budget = crate::images::PIXEL_BUDGET;
                    let pixels = match converted {
                        Some(source) => Err(format!(
                            "the preview shown is converted from {source}; only PNG files get a pixel hash"
                        )
                        .into()),
                        None => crate::images::pixels_of_bytes(
                            &shown,
                            &bytes,
                            recorded.as_deref(),
                            Some(&jobs.pixels),
                            &mut budget,
                        ),
                    };
                    (crate::images::crop_preview(&bytes, crop, max_side), pixels)
                })
                .await
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                crate::images::annotate(&mut data, &pixels);
                match encoded {
                    Ok((jpeg, full, prev)) => {
                        let rect = crop.map_or([0, 0, full[0], full[1]], |c| {
                            crate::images::crop_rect(full, c)
                        });
                        if let Some(obj) = data.as_object_mut() {
                            obj.insert("full_size".into(), json!(full));
                            obj.insert("full_resolution".into(), json!(full));
                            obj.insert("crop_rect".into(), json!(rect));
                            obj.insert("preview_size".into(), json!(prev));
                            obj.insert("path".into(), json!(path.to_string_lossy()));
                            obj.insert("sha256".into(), json!(sha));
                            if let Some(c) = crop {
                                obj.insert("crop".into(), json!(c));
                            }
                        }
                        let what = match (data["cell"].as_str(), args.pass.as_deref()) {
                            (Some(cell), Some(pass)) => format!(" {cell} pass {pass}"),
                            (Some(cell), None)
                                if data["cells"].as_array().is_some_and(|c| c.len() > 1) =>
                            {
                                format!(" {cell}")
                            }
                            _ => String::new(),
                        };
                        let mut res = CallToolResult::success(vec![
                            ContentBlock::text(format!(
                                "Render job {id}{what}: {} ({}x{}, crop [{}, {}, {}, {}], preview {}x{}){}.",
                                path.display(),
                                full[0],
                                full[1],
                                rect[0],
                                rect[1],
                                rect[2],
                                rect[3],
                                prev[0],
                                prev[1],
                                match (&pixels, sha.as_deref()) {
                                    // The file on disk is not the one the job recorded.
                                    (Err(skip), Some(s)) if skip.current_sha256.is_some() =>
                                        format!(
                                            ", recorded sha256={s}. WARNING: {}; the preview shows the file as it is now and it has no pixels_sha256",
                                            skip.note
                                        ),
                                    (_, Some(s)) => format!(
                                        ", sha256={s}, {}",
                                        crate::images::pixels_text(&pixels)
                                    ),
                                    (_, None) =>
                                        format!(", {}", crate::images::pixels_text(&pixels)),
                                }
                            )),
                            ContentBlock::image(
                                base64::engine::general_purpose::STANDARD.encode(jpeg),
                                "image/jpeg",
                            ),
                        ]);
                        res.structured_content = Some(data);
                        Ok(res)
                    }
                    Err(e) => Ok(error_result(format!("{e:#}"))),
                }
            }
            RenderAction::Settings | RenderAction::Configure | RenderAction::Buffer => {
                self.run(Op::Render(args)).await
            }
            RenderAction::Run => {
                // Clients that sent a progress token get one notification per frame.
                let progress = meta.get_progress_token().map(|token| {
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(f32, String)>();
                    tokio::spawn(async move {
                        while let Some((fraction, message)) = rx.recv().await {
                            let update =
                                ProgressNotificationParam::new(token.clone(), fraction as f64)
                                    .with_total(1.0)
                                    .with_message(message);
                            if peer.notify_progress(update).await.is_err() {
                                break;
                            }
                        }
                    });
                    tx
                });
                self.run_visual(Op::Render(args), max_side, progress).await
            }
        }
    }

    #[tool(
        description = "Node trees as data, for shader materials, worlds, geometry nodes and the compositor. get dumps a tree as JSON; apply builds or edits one from the same JSON (nodes, values, links, group interface) in one call and lays new nodes out; describe lists a node type's sockets and properties; search finds node types by name. Prefer this over writing node code by hand."
    )]
    async fn nodes(
        &self,
        Parameters(args): Parameters<NodesArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Nodes(args)).await
    }

    #[tool(
        description = "Files: the .blend (info, open, save, save_as, save_copy, new, deps, relink, purge, dedupe, validate, diff, merge) and 3D exchange (export, import). save_copy leaves the working file alone (a checkpoint); atomic=true makes save_as and save_copy write a temporary file, check it and rename it into place, so a failed save never damages an existing file. Opening or starting a new file refuses to drop unsaved changes unless told to. export: presets for unity, unreal, godot, web and print; verify_reimport reads the file back and compares objects, triangles and materials (FBX: also shape key and bone names, not animation clips); FBX and glTF fail it when a switched-off object is written without its modifiers; exports the given objects, else the selection with selected=true, else the whole scene. import: a 3D file, or objects or collections appended or linked from a .blend (one undo step). merge brings collections of several .blend files (sources, append or link) into the scene, resolving name clashes by on_conflict (rename, replace, skip), and can save_as atomically and cold-reopen the result."
    )]
    async fn file(
        &self,
        Parameters(args): Parameters<FileArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::File(args)).await
    }

    #[tool(
        description = "Undo or redo steps in Blender's history and report what changed. Every mutating tool call is one step, and so is a failed one whose error says it was recorded."
    )]
    async fn undo(
        &self,
        Parameters(args): Parameters<UndoArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Undo(args)).await
    }

    #[tool(
        description = "Free assets from three libraries. source=polyhaven (default): CC0 HDRIs, PBR textures and models. source=sketchfab: a large catalogue of user-made models, each with its own licence (mostly Creative Commons; some forbid commercial use); search is open, import needs a Sketchfab API token. source=polypizza: low-poly models, CC0 or CC-BY; needs a Poly Pizza API key. search lists matches with their licence; a Poly Haven texture search also gives each texture's real width and height in metres, filters on the width (min_width, max_width) and with sheet=true adds a labelled picture of the thumbnails. import downloads one (cached) and sets it up: an HDRI becomes the world lighting, a texture becomes a full PBR material (optionally assigned to an object), a model is added to the scene at its author's scale (check its size with measure). The import reply gives the credit line when the licence asks for one. Blender's asset library: mark and unmark objects, collections, materials and node groups as assets of the open file (catalog, tags, description, author, previews); catalogs lists or creates catalogs in the library's blender_assets.cats.txt; inspect_file lists the assets of another .blend without opening it; import_asset appends or links one of them, a collection optionally as an instance. User preferences are never written."
    )]
    async fn assets(
        &self,
        Parameters(args): Parameters<AssetsArgs>,
    ) -> Result<CallToolResult, McpError> {
        let blocking_err =
            |e: tokio::task::JoinError| McpError::internal_error(e.to_string(), None);
        let library = |action| {
            Op::Library(LibraryArgs {
                action,
                targets: args.targets.clone(),
                catalog: args.catalog.clone(),
                tags: args.tags.clone(),
                description: args.description.clone(),
                author: args.author.clone(),
                preview: args.preview,
                path: args.path.clone(),
                name: args.name.clone(),
                id_type: args.id_type.clone(),
                link: args.link,
                collection: args.collection.clone(),
                instance: args.as_instance,
            })
        };
        match args.action {
            AssetsAction::Mark => self.run(library(LibraryAction::Mark)).await,
            AssetsAction::Unmark => self.run(library(LibraryAction::Unmark)).await,
            AssetsAction::Catalogs => self.run(library(LibraryAction::Catalogs)).await,
            AssetsAction::InspectFile => self.run(library(LibraryAction::InspectFile)).await,
            AssetsAction::ImportAsset => self.run(library(LibraryAction::ImportAsset)).await,
            AssetsAction::Search => {
                let source = args.source.unwrap_or_default();
                if source != AssetSource::Polyhaven
                    && args.kind.is_some_and(|k| k != AssetKind::Model)
                {
                    return Ok(error_result(format!(
                        "{} only has models: leave kind out or give kind=model",
                        source.name()
                    )));
                }
                let kind = args.kind.unwrap_or(AssetKind::Texture);
                let options = assets::TextureOptions {
                    min_width: args.min_width,
                    max_width: args.max_width,
                    sheet: args.sheet,
                };
                if options.asked()
                    && (source != AssetSource::Polyhaven || kind != AssetKind::Texture)
                {
                    return Ok(error_result(
                        "min_width, max_width and sheet only apply to a Poly Haven texture search: leave them out",
                    ));
                }
                let query = args.query.unwrap_or_default();
                let limit = args.limit.unwrap_or(20).clamp(1, 100);
                let keys = self.sessions.cfg.asset_keys.or_saved();
                // Nothing goes to Blender: later calls need not wait for the web.
                crate::order::let_next_go();
                let found = tokio::task::spawn_blocking(move || match source {
                    AssetSource::Polyhaven => assets::search(kind, &query, limit, options),
                    AssetSource::Sketchfab => {
                        assets::sketchfab::search(&query, limit, keys.sketchfab.is_some())
                            .map(|text| (text, None))
                    }
                    AssetSource::Polypizza => {
                        assets::polypizza::search(&query, limit, keys.polypizza.as_deref())
                            .map(|text| (text, None))
                    }
                })
                .await
                .map_err(blocking_err)?;
                Ok(match found {
                    Ok((text, sheet)) => {
                        let mut res = text_result(text);
                        if let Some(jpeg) = sheet {
                            res.content.push(ContentBlock::image(
                                base64::engine::general_purpose::STANDARD.encode(jpeg),
                                "image/jpeg",
                            ));
                        }
                        res
                    }
                    Err(e) => error_result(format!("{e:#}")),
                })
            }
            AssetsAction::Import => {
                let Some(id) = args.id else {
                    return Ok(error_result(
                        "import needs an id; use action=search to find one",
                    ));
                };
                if self.sessions.cfg.read_only {
                    return Ok(error_result("Denied: the server is in read-only mode."));
                }
                if self.sessions.cfg.remote.is_some() {
                    return Ok(error_result(
                        "assets import downloads files to this machine, which the remote Blender cannot read; search works, import does not over --connect.",
                    ));
                }
                let (id2, res) = (id.clone(), args.resolution.clone());
                let keys = self.sessions.cfg.asset_keys.or_saved();
                let fetched =
                    tokio::task::spawn_blocking(move || match args.source.unwrap_or_default() {
                        AssetSource::Polyhaven => assets::fetch(&id2, res.as_deref()),
                        AssetSource::Sketchfab => {
                            assets::sketchfab::fetch(&id2, keys.sketchfab.as_deref())
                        }
                        AssetSource::Polypizza => {
                            assets::polypizza::fetch(&id2, keys.polypizza.as_deref())
                        }
                    })
                    .await
                    .map_err(blocking_err)?;
                let fetched = match fetched {
                    Ok(f) => f,
                    Err(e) => return Ok(error_result(format!("{e:#}"))),
                };
                let path_of = |role: &str| {
                    fetched
                        .files
                        .iter()
                        .find(|(r, _)| r == role)
                        .map(|(_, p)| p.to_string_lossy().replace('\\', "/"))
                };
                let op = match fetched.kind {
                    AssetKind::Model => Op::File(FileArgs {
                        action: FileAction::Import,
                        path: path_of("model"),
                        ..Default::default()
                    }),
                    kind => {
                        let mut files = serde_json::Map::new();
                        for (role, path) in &fetched.files {
                            files.insert(
                                role.clone(),
                                serde_json::json!(path.to_string_lossy().replace('\\', "/")),
                            );
                        }
                        Op::Asset(AssetArgs {
                            kind: if kind == AssetKind::Hdri {
                                "hdri".into()
                            } else {
                                "texture".into()
                            },
                            name: id.clone(),
                            files,
                            object: args.object,
                        })
                    }
                };
                Ok(match self.call(op).await {
                    Ok(mut reply) => {
                        reply.text = format!("{}\n{}", fetched.summary, reply.text);
                        reply_to_result(reply)
                    }
                    Err(e) => e,
                })
            }
        }
    }

    #[tool(
        description = "Objects without a script: create primitives, lights, cameras, empties, text, curves from points or splines and collection instances; transform (yaw_only keeps objects upright); duplicate; delete; parent; join; apply transforms; move the origin; collections (move, create, rename, reparent, flags); select; show or hide; rename; convert to mesh; drop onto the surface below; drape onto chosen surface objects (rigidly by origin or lowest point, optionally tilted to the surface normal, or vertex by vertex); scatter seeded copies (linked by default) over surface meshes, avoiding exclude footprints, with structured placement data; set or remove custom properties; proxy (lighter viewport only); swap_prototype (what collection-instance empties and Geometry Nodes instancers instance, dry_run counts); cloth (preset or settings, pinning, colliders, bounded bake, apply_at_frame keeps UVs and materials); transfer_weights (skin close-fitting garments like the body in surface; loose cloth needs a look afterwards). shared_policy decides what apply, origin, convert and join do to data shared with other objects (default edit_shared), and transfer_weights (default reject). Takes names or globs. One undo step."
    )]
    async fn object(
        &self,
        Parameters(args): Parameters<ObjectArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Object(Box::new(args))).await
    }

    #[tool(
        description = "Set properties of any datablock or struct by name: the write side of inspect. Works for objects, modifiers, materials, lights, cameras, render and scene settings, custom properties. Wrong names or values come back with the valid ones."
    )]
    async fn set(&self, Parameters(args): Parameters<SetArgs>) -> Result<CallToolResult, McpError> {
        self.run(Op::Set(args)).await
    }

    #[tool(
        description = "The modifier stack of one or more objects: list it, add a modifier with its properties, change it, toggle it in viewport and render, apply it into the mesh, remove it, or reorder it. Geometry Nodes inputs are listed and set by socket name or identifier."
    )]
    async fn modifier(
        &self,
        Parameters(args): Parameters<ModifierArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Modifier(args)).await
    }

    #[tool(
        description = "Principled materials from plain values: colour, metallic, roughness, emission, alpha, transmission, and image textures per channel (correct colour spaces and normal map wired), with tiling via uv_scale, uv_offset and uv_rotation. set creates or updates and can assign to objects; linked_policy decides what happens to values aimed at texture-driven inputs. assign and list do the rest; replace swaps one material for another keeping slots; textures lists, packs, unpacks, recolours, repoints or reloads images; repair fixes imported FBX and OBJ materials; manifest gives JSON. texture_set processes image files in the server (pack channels such as ORM, invert, height_to_normal, resize, seamless, to_8bit, to_16bit), writes a PNG with its sha256, and assign wires it into material name. For anything more elaborate use nodes."
    )]
    async fn material(
        &self,
        Parameters(args): Parameters<MaterialArgs>,
    ) -> Result<CallToolResult, McpError> {
        if args.action == MaterialAction::TextureSet {
            return self.texture_set(args).await;
        }
        self.run(Op::Material(args)).await
    }

    #[tool(
        description = "Process meshes in one call: merge by distance, recalculate or flip normals, triangulate, tris to quads, decimate to a ratio or triangle count, subdivide, voxel remesh, fill holes, delete loose geometry, remove degenerates, limited dissolve, shade smooth/flat/auto, convex hull, boolean with another object (applied, or kept as a live modifier), symmetrize, separate loose parts or by material, and modelling on parts of a mesh: extrude, inset, bevel, set_face_material, set_sharp. select restricts an edit to faces, edges or vertices by index, material or bounding box. preserve_normals keeps custom split normals through triangulate, dissolve, decimate and shade_auto. set_geometry creates a mesh object, or replaces the geometry of an existing one, from verts and faces in one call: fast for any size, objects[0] names it. Reports counts before and after. The fixes for what measure action=check reports."
    )]
    async fn mesh_edit(
        &self,
        Parameters(args): Parameters<MeshEditArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::MeshEdit(args)).await
    }

    #[tool(
        description = "UVs: smart project, seam-based unwrap, cube, cylinder, sphere, lightmap pack, repack existing islands, planar projection (optionally in real-world metres per tile), transform (scale, rotate, offset existing UVs), transfer from another object, align (islands to a direction along +U), and a read-only audit (coverage, degenerate faces, islands outside 0-1, custom normals, texel density, orientation). Can write to a named UV layer. Needed before textures and baking."
    )]
    async fn uv(&self, Parameters(args): Parameters<UvArgs>) -> Result<CallToolResult, McpError> {
        self.run(Op::Uv(args)).await
    }

    #[tool(
        description = "Bake textures with Cycles: normal, ambient occlusion, diffuse colour (no lighting), roughness, emission, combined and more, from high-poly objects onto a low-poly one or from an object's own shading. Creates the image, bakes, optionally saves it and wires it into the material. Returns a preview."
    )]
    async fn bake(
        &self,
        Parameters(args): Parameters<BakeArgs>,
    ) -> Result<CallToolResult, McpError> {
        let max_side = args.preview_size.unwrap_or(768);
        self.run_visual(Op::Bake(args), max_side, None).await
    }

    #[tool(
        description = "Keyframe animation: insert keyframes on any property (with values and interpolation), read the channels and keys of a datablock, clear them, and set the scene's frame range, frame rate and current frame. camera_path keys an orbit, a fly-through or a ride along a curve. Check the motion with look view=frames."
    )]
    async fn animate(
        &self,
        Parameters(args): Parameters<AnimateArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Animate(args)).await
    }

    #[tool(
        description = "Set up a scene for a good render in one call: a camera that frames the targets (with optional 2-point architectural perspective, clip, lens shift and depth of field), studio or sun lighting sized to them, a world colour or local HDRI with rotation, a ground plane or shadow catcher, colour management (view transform, exposure, look), and engine, samples and resolution. Everything it makes is named Stage_* and replaced when called again. viewpoint_action saves the scene camera's pose, lens, shift, clipping, depth of field, resolution and colour management under a name in the .blend, and loads, lists or deletes saved viewpoints."
    )]
    async fn stage(
        &self,
        Parameters(args): Parameters<StageArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Stage(args)).await
    }

    #[tool(
        description = "Spatial facts in world space with modifiers applied, picked by action: bounds, distance, raycast (one or a batch, with hit material), overlaps, islands, nearest surface points, camera_pick (image [x, y] to object/face/material), surface_sample (a height grid), section (a plane through meshes) and placement (ground gap, tilt, no-go overlap). Use it to place things precisely, inspect renders and find floating or interpenetrating parts. check validates meshes or the whole scene for a destination (profile general, game, print, scene, heavy or rig) and reports problems with counts: non-manifold edges, flipped normals, zero-area faces, loose vertices, n-gons, missing UVs, unapplied scale, triangle budget, watertightness; scene profile: missing textures and libraries, wrong colour spaces, visibility mismatches, orphans; heavy: render weight; rig: constraints without target or bone, unweighted vertices, vertices over max_influences (default 4; Unreal's default limit is 8). mesh_edit does the fixing. Results also come back as structured data.",
        annotations(read_only_hint = true)
    )]
    async fn measure(
        &self,
        Parameters(args): Parameters<MeasureArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Measure(args)).await
    }

    #[tool(
        description = "Several tool calls in one round trip. Each step names a tool (object, set, modifier, material, mesh_edit, nodes, uv, animate, stage, scene, inspect, measure, file, exec, or render with action settings or configure) and its usual arguments, including its action. Every step is checked before any runs. By default the batch is atomic: one undo step, and if any step fails all of them are rolled back; the error says if that was not possible. dry_run only validates. expected_revision (the revision scene and file report) refuses to run if the scene changed meanwhile. Returns each step's result and the revision before and after."
    )]
    async fn batch(
        &self,
        Parameters(args): Parameters<BatchArgs>,
    ) -> Result<CallToolResult, McpError> {
        // A batch runs in one Blender; a step cannot go to another.
        if args.steps.iter().any(|s| s.args.contains_key("instance")) {
            return Ok(error_result(
                "Invalid arguments: instance goes on the batch call itself, not on a step.",
            ));
        }
        // A bridge that predates batch could not even decode the request.
        if let Ok(client) = self.sessions.client().await
            && !client.ack.capabilities.iter().any(|c| c == "batch")
        {
            return Ok(error_result(format!(
                "The Blender bridge (pid {}, version {}) does not support batch. Update the rust-blender-mcp extension or launch a new session.",
                client.info.pid, client.ack.bridge_version
            )));
        }
        self.run(Op::Batch(args)).await
    }

    #[tool(
        description = "Manage Blender instances: list them, pick the active one, launch a new one (windowed or headless), or close a headless one."
    )]
    async fn session(
        &self,
        Parameters(args): Parameters<SessionArgs>,
    ) -> Result<CallToolResult, McpError> {
        let policy = format!(
            "this server: exec policy {}, {}",
            format!("{:?}", self.sessions.cfg.policy).to_lowercase(),
            if self.sessions.cfg.read_only {
                "read-only"
            } else {
                "read-write"
            }
        );
        let server_json = json!({
            "exec_policy": self.sessions.cfg.policy,
            "read_only": self.sessions.cfg.read_only,
        });
        let describe = |c: &crate::client::Client| {
            (
                format!(
                    "{}{}",
                    instance_line(
                        c.info.pid,
                        &c.ack.blender_version,
                        &c.ack.bridge_version,
                        c.ack.headless,
                        &c.ack.capabilities,
                    ),
                    match (&c.remote, &c.info.tcp) {
                        (Some(addr), _) => format!(" | remote tcp {addr}"),
                        (None, Some(addr)) => format!(" | also on tcp {addr}"),
                        (None, None) => String::new(),
                    }
                ),
                instance_json(
                    c.info.pid,
                    &c.ack.blender_version,
                    &c.ack.bridge_version,
                    c.ack.headless,
                    &c.ack.capabilities,
                ),
            )
        };
        let active_result = |prefix: &str, c: &crate::client::Client| {
            let (line, mut data) = describe(c);
            data["server"] = server_json.clone();
            let mut result = text_result(format!("{prefix}: {line}\n{policy}"));
            result.structured_content = Some(data);
            result
        };
        Ok(match args.action {
            SessionAction::List if self.sessions.cfg.remote.is_some() => {
                match self.sessions.client().await {
                    Ok(c) => {
                        let (line, _) = describe(&c);
                        text_result(format!(
                            "* {line}
(* = active)"
                        ))
                    }
                    Err(e) => error_result(format!("{e:#}")),
                }
            }
            SessionAction::List => {
                let active = self.sessions.active_pid().await;
                let survey = survey().await;
                if survey.instances.is_empty() && survey.unreadable.is_empty() {
                    text_result(
                        "No local Blender instances are running. Use action=launch to start one.",
                    )
                } else {
                    let mut lines: Vec<String> = survey
                        .instances
                        .iter()
                        .map(|(i, state)| {
                            format!(
                                "{} {}",
                                if active == Some(i.pid) { "*" } else { " " },
                                surveyed_line(i, state)
                            )
                        })
                        .collect();
                    lines.extend(
                        survey
                            .unreadable
                            .iter()
                            .map(|u| format!("  {}", unreadable_line(u))),
                    );
                    let instances: Vec<Value> = survey
                        .instances
                        .iter()
                        .map(|(i, state)| {
                            let mut v = instance_json(
                                i.pid,
                                &i.blender_version,
                                &i.bridge_version,
                                i.headless,
                                &i.capabilities,
                            );
                            v["active"] = json!(active == Some(i.pid));
                            v["status"] = json!(state.status());
                            if let Some(why) = state.reason() {
                                v["reason"] = json!(why);
                            }
                            v
                        })
                        .collect();
                    let unreadable: Vec<Value> = survey
                        .unreadable
                        .iter()
                        .map(|u| json!({"file": u.file, "reason": u.reason}))
                        .collect();
                    let verdict = survey_verdict(&survey)
                        .map(|v| format!("\n{v}"))
                        .unwrap_or_default();
                    let mut result = text_result(format!(
                        "{}\n(* = active{}){verdict}\n{policy}",
                        lines.join("\n"),
                        survey_legend(&survey)
                    ));
                    result.structured_content = Some(json!({
                        "active_pid": active,
                        "instances": instances,
                        "unreadable": unreadable,
                        "server": server_json,
                    }));
                    result
                }
            }
            SessionAction::Use => match args.pid {
                None => error_result("pid is required for action=use"),
                Some(pid) => match self.sessions.select(pid).await {
                    Ok(c) => active_result("Active", &c),
                    Err(e) => error_result(format!("{e:#}")),
                },
            },
            SessionAction::Launch => match self
                .sessions
                .launch(args.headless, args.file.as_deref(), args.factory_startup)
                .await
            {
                Ok(c) => {
                    let mut result = active_result("Launched and active", &c);
                    result.content.push(ContentBlock::text(format!(
                        "Pass instance={} on every call to stay on this instance when other agents share this server.",
                        c.info.pid
                    )));
                    result
                }
                Err(e) => error_result(format!("{e:#}")),
            },
            SessionAction::Close => match self.sessions.close(args.pid).await {
                Ok(pid) => text_result(format!("Closed pid {pid}")),
                Err(e) => error_result(format!("{e:#}")),
            },
        })
    }
}

/// name, description, argument (name, description), text. {arg} is replaced
/// by the argument's value.
const PROMPTS: &[(&str, &str, (&str, &str), &str)] = &[
    (
        "game_asset",
        "Model a game-ready asset and export it for an engine",
        (
            "asset",
            "What to make and for which engine, e.g. \"a wooden crate for Unity\"",
        ),
        "Build this in Blender as a game-ready asset: {arg}\n\n1. scene to see what exists. Block out the shape with object create and mesh_edit (or mesh_edit op=set_geometry for exact geometry), real-world scale in metres, origin at the bottom centre (object origin=bottom).\n2. look after each step and fix what looks wrong before adding detail.\n3. Materials with material or nodes; uv method=smart before any texture.\n4. For a high-to-low workflow, bake normal and diffuse from the detailed model onto the low-poly one.\n5. object apply for rotation and scale, then measure action=check with profile game and fix every error with mesh_edit.\n6. file action=export with the preset of the target engine, and report the triangle count and file size.",
    ),
    (
        "product_render",
        "Light and render an object like a product shot",
        ("subject", "The object or objects to present"),
        "Make a clean product render of: {arg}\n\n1. scene and look to see the subject. measure bounds if scale matters.\n2. stage with camera=iso (or a better angle), lighting=studio, ground=plane, engine=CYCLES, samples around 128, resolution 1920x1080.\n3. look view=camera shading=rendered to judge framing and light. Adjust with set (light energy, camera lens) or stage again with another angle.\n4. Improve materials if they look flat (material, or assets for Poly Haven textures and an HDRI).\n5. render to a file and describe what the image shows.",
    ),
    (
        "print_ready",
        "Make a mesh watertight and export it for 3D printing",
        (
            "object",
            "The object to prepare, and its intended size if known",
        ),
        "Prepare this for 3D printing: {arg}\n\n1. measure action=check with profile print. Read every error.\n2. Fix in this order with mesh_edit: merge, delete_loose, degenerate, fill_holes, normals. If it is still not watertight, remesh with a voxel size small enough to keep the detail.\n3. Apply modifiers and transforms (modifier apply, object apply).\n4. measure action=check again until it reports watertight with zero errors, and confirm the size in millimetres is what is wanted.\n5. file action=export with the print preset (STL in millimetres) and report volume and dimensions.",
    ),
    (
        "review_scene",
        "Inspect the open scene and report problems",
        ("focus", "Optional: what to pay attention to"),
        "Review the current Blender scene and report what should be fixed. Focus: {arg}\n\nUse scene for the inventory, look (angles, then camera if there is one) to see it, measure action=check for mesh problems, measure overlaps for interpenetrating parts, and material list for unused or default materials. Do not change anything. Finish with a short list of concrete problems ordered by importance, each with the tool call that would fix it.",
    ),
];

const RESOURCES: &[(&str, &str, &str)] = &[
    (
        "blender://scene",
        "scene",
        "Overview of the current scene: settings, collections and objects",
    ),
    (
        "blender://file",
        "file",
        "The open .blend file: path, unsaved changes, statistics",
    ),
    (
        "blender://instances",
        "instances",
        "Running Blender instances this server can reach",
    ),
];

#[tool_handler(router = self.tool_router)]
impl ServerHandler for BlenderServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new(
            "rust-blender-mcp",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(INSTRUCTIONS)
    }

    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        // Taken out here so no tool's own arguments have to know about it.
        let instance = request
            .arguments
            .as_mut()
            .and_then(|a| a.remove("instance"))
            .unwrap_or_default();
        let Ok(Routing { instance }) = serde_json::from_value(json!({"instance": instance})) else {
            return Ok(error_result(
                "Invalid arguments: instance must be the pid of a Blender instance (session action=list shows them).",
            )
            .into());
        };
        if let Some(args) = &request.arguments
            && let Err(message) = self.check_arguments(&request.name, args)
        {
            return Ok(error_result(format!("Invalid arguments: {message}")).into());
        }
        let cancelled = context.ct.clone();
        let turn = context.extensions.remove::<Arc<crate::order::Turn>>();
        let call = ToolCallContext::new(self, request, context);
        tokio::select! {
            biased;
            _ = cancelled.cancelled() => Ok(error_result("Request cancelled.").into()),
            reply = routed(instance, crate::order::in_turn(turn, self.tool_router.call(call))) => reply,
        }
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let prompts = PROMPTS
            .iter()
            .map(|(name, description, (arg, arg_desc), _)| {
                Prompt::new(
                    *name,
                    Some(*description),
                    Some(vec![
                        PromptArgument::new(*arg)
                            .with_description(*arg_desc)
                            .with_required(*name != "review_scene"),
                    ]),
                )
            })
            .collect();
        Ok(ListPromptsResult {
            prompts,
            ..Default::default()
        })
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetPromptResponse, McpError> {
        let Some((_, description, (arg, _), text)) =
            PROMPTS.iter().find(|(name, ..)| *name == request.name)
        else {
            return Err(McpError::invalid_params(
                format!("unknown prompt '{}'", request.name),
                None,
            ));
        };
        let value = request
            .arguments
            .as_ref()
            .and_then(|a| a.get(*arg))
            .and_then(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())
            .unwrap_or("(not specified)");
        Ok(GetPromptResult::new(vec![PromptMessage::new_text(
            Role::User,
            text.replace("{arg}", value),
        )])
        .with_description(*description)
        .into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let resources = RESOURCES
            .iter()
            .map(|(uri, name, description)| {
                Resource::new(*uri, *name)
                    .with_description(*description)
                    .with_mime_type("text/plain")
            })
            .collect();
        Ok(ListResourcesResult {
            resources,
            ..Default::default()
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ReadResourceResponse, McpError> {
        let text = match request.uri.as_str() {
            "blender://instances" => {
                let survey = survey().await;
                if survey.instances.is_empty() && survey.unreadable.is_empty() {
                    "No Blender instances are running.".to_string()
                } else {
                    let mut lines: Vec<String> = survey
                        .instances
                        .iter()
                        .map(|(i, state)| surveyed_line(i, state))
                        .collect();
                    lines.extend(survey.unreadable.iter().map(unreadable_line));
                    lines.extend(survey_verdict(&survey));
                    lines.join("\n")
                }
            }
            uri @ ("blender://scene" | "blender://file") => {
                let op = if uri == "blender://scene" {
                    Op::Scene(SceneArgs::default())
                } else {
                    Op::File(FileArgs::default())
                };
                match self.call(op).await {
                    Ok(reply) => reply.text,
                    Err(_) => {
                        return Err(McpError::internal_error(
                            "no Blender instance is reachable; open Blender or use the session tool",
                            None,
                        ));
                    }
                }
            }
            other => {
                return Err(McpError::resource_not_found(
                    format!("unknown resource '{other}'"),
                    None,
                ));
            }
        };
        Ok(ReadResourceResult::new(vec![ResourceContents::text(text, request.uri)]).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_data_becomes_structured_content() {
        let result = reply_to_result(Reply {
            text: "1 ray(s): 1 hit, 0 missed.".into(),
            data: Some(json!({"hits": 1})),
            ..Default::default()
        });
        assert_eq!(result.structured_content, Some(json!({"hits": 1})));
        assert_eq!(result.content.len(), 1);
        assert!(
            reply_to_result(Reply::text("plain"))
                .structured_content
                .is_none()
        );
    }
}

#[cfg(test)]
mod survey_text_tests {
    use super::*;

    fn record(pid: u32) -> bmcp_proto::InstanceFile {
        bmcp_proto::InstanceFile {
            pid,
            pipe: format!("bmcp-{pid}-ab"),
            token: String::new(),
            blender_version: "5.3.0".into(),
            bridge_version: "0".into(),
            headless: true,
            started_unix: 0,
            capabilities: Vec::new(),
            tcp: None,
        }
    }

    fn survey_of(states: Vec<Liveness>, unreadable: usize) -> Survey {
        Survey {
            instances: states
                .into_iter()
                .enumerate()
                .map(|(n, s)| (record(n as u32 + 1), s))
                .collect(),
            unreadable: (0..unreadable)
                .map(|n| Unreadable {
                    file: Some(format!("{n}.json")),
                    reason: "could not be read".into(),
                })
                .collect(),
        }
    }

    fn stale() -> Liveness {
        Liveness::Stale("gone".into())
    }

    fn unknown() -> Liveness {
        Liveness::Inaccessible("busy".into())
    }

    #[test]
    fn states_absence_only_when_every_bridge_is_gone() {
        let all_stale = survey_verdict(&survey_of(vec![stale(), stale()], 0)).unwrap();
        assert!(all_stale.contains("None of these is live. Use action=launch"));
        for (states, unreadable) in [
            (vec![unknown()], 0),
            (vec![unknown(), unknown()], 0),
            (vec![stale(), unknown()], 0),
            (vec![stale()], 1),
            (vec![], 2),
        ] {
            let text = survey_verdict(&survey_of(states.clone(), unreadable)).unwrap();
            assert!(
                text.contains("No live bridge confirmed"),
                "{states:?}: {text}"
            );
            assert!(!text.contains("launch"), "{states:?}: {text}");
            assert!(
                !text.contains("None of these is live"),
                "{states:?}: {text}"
            );
        }
        let mixed = survey_of(vec![stale(), Liveness::Live, unknown()], 1);
        assert_eq!(survey_verdict(&mixed), None);
    }

    #[test]
    fn explains_only_the_marks_it_uses() {
        assert_eq!(survey_legend(&survey_of(vec![Liveness::Live], 0)), "");
        let all = survey_legend(&survey_of(vec![stale(), unknown()], 1));
        for mark in ["STALE", "INACCESSIBLE", "UNREADABLE"] {
            assert!(all.contains(mark), "{all}");
        }
        assert!(!survey_legend(&survey_of(vec![stale()], 0)).contains("INACCESSIBLE"));
    }

    #[test]
    fn names_unreadable_records_and_the_folder() {
        let file = Unreadable {
            file: Some("12.json".into()),
            reason: "could not be read (denied)".into(),
        };
        assert_eq!(
            unreadable_line(&file),
            "? 12.json: UNREADABLE: could not be read (denied)"
        );
        let folder = Unreadable {
            file: None,
            reason: "the instances folder could not be listed".into(),
        };
        assert!(unreadable_line(&folder).starts_with("? instances folder: UNREADABLE"));
    }
}
