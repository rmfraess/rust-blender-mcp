//! Operation arguments. These structs are both the wire format and, with the
//! "schema" feature, the JSON Schema the MCP server advertises: the doc
//! comments below are what the model reads.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

// One operation is decoded, run and dropped: boxing the larger argument
// structs would only add an allocation.
#[allow(
    clippy::large_enum_variant,
    reason = "decoded, run and dropped: boxing only adds an allocation"
)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Op {
    Ping,
    Shutdown,
    Exec(ExecArgs),
    Scene(SceneArgs),
    Inspect(InspectArgs),
    Look(LookArgs),
    Render(RenderArgs),
    Nodes(NodesArgs),
    File(FileArgs),
    Undo(UndoArgs),
    Asset(AssetArgs),
    /// Boxed: the object arguments are by far the largest.
    Object(Box<ObjectArgs>),
    Set(SetArgs),
    Modifier(ModifierArgs),
    Material(MaterialArgs),
    MeshEdit(MeshEditArgs),
    Uv(UvArgs),
    Bake(BakeArgs),
    Animate(AnimateArgs),
    Stage(StageArgs),
    Measure(MeasureArgs),
    Batch(BatchArgs),
    /// Blender asset library work behind the assets tool.
    Library(LibraryArgs),
}

impl Op {
    pub fn name(&self) -> &'static str {
        match self {
            Op::Ping => "ping",
            Op::Shutdown => "shutdown",
            Op::Exec(_) => "exec",
            Op::Scene(_) => "scene",
            Op::Inspect(_) => "inspect",
            Op::Look(_) => "look",
            Op::Render(_) => "render",
            Op::Nodes(_) => "nodes",
            Op::File(_) => "file",
            Op::Undo(_) => "undo",
            Op::Asset(_) => "asset",
            Op::Object(_) => "object",
            Op::Set(_) => "set",
            Op::Modifier(_) => "modifier",
            Op::Material(_) => "material",
            Op::MeshEdit(_) => "mesh_edit",
            Op::Uv(_) => "uv",
            Op::Bake(_) => "bake",
            Op::Animate(_) => "animate",
            Op::Stage(_) => "stage",
            Op::Measure(_) => "measure",
            Op::Batch(_) => "batch",
            Op::Library(_) => "library",
        }
    }

    /// True when the operation can change the scene or write to disk.
    pub fn mutates(&self) -> bool {
        match self {
            Op::Ping | Op::Shutdown | Op::Inspect(_) | Op::Look(_) => false,
            Op::Scene(a) => !is_list(&a.view_layer_action),
            Op::Measure(_) => false,
            Op::Material(a) => match a.action {
                MaterialAction::List => false,
                // Writes image files (and with assign, a material).
                MaterialAction::TextureSet => true,
                MaterialAction::Textures => !matches!(a.mode.as_deref(), None | Some("list")),
                MaterialAction::Repair => !a.dry_run,
                // Writes a file, never the scene.
                MaterialAction::Manifest => a.path.is_some(),
                _ => true,
            },
            Op::Uv(a) => a.method != UvMethod::Audit,
            Op::Animate(a) => !matches!(a.action, AnimateAction::Get),
            Op::Modifier(a) => !matches!(a.action, ModifierAction::List),
            Op::Object(a) => !(a.dry_run && a.action.has_dry_run()),
            Op::Set(_) | Op::MeshEdit(_) | Op::Bake(_) => true,
            // Plain staging always changes the scene; only listing viewpoints reads.
            Op::Stage(a) => a.viewpoint_action.is_none() || !is_list(&a.viewpoint_action),
            // ExecArgs.read_only is chosen by the caller and only skips the undo
            // step and the diff: it does not limit what a script may do, so it
            // cannot make exec count as non-mutating.
            Op::Exec(_) => true,
            Op::Nodes(a) => matches!(a.action, NodesAction::Apply),
            Op::File(a) => match a.action {
                FileAction::Info | FileAction::Deps | FileAction::Validate | FileAction::Diff => {
                    false
                }
                FileAction::Relink | FileAction::Purge | FileAction::Dedupe => !a.dry_run,
                _ => true,
            },
            // A step that does not parse is rejected before anything runs,
            // but count it as a change so read-only mode never lets it through.
            Op::Batch(a) => {
                !a.dry_run
                    && a.steps.iter().any(|s| match s.to_op() {
                        Ok(op) => op.mutates(),
                        Err(_) => true,
                    })
            }
            // buffer only writes files when given an output.
            Op::Render(a) if a.action == RenderAction::Buffer => a.output.is_some(),
            Op::Render(a) => !matches!(
                a.action,
                RenderAction::Status | RenderAction::Image | RenderAction::Settings
            ),
            Op::Library(a) => match a.action {
                LibraryAction::InspectFile => false,
                LibraryAction::Catalogs => a.catalog.is_some(),
                _ => true,
            },
            Op::Undo(_) | Op::Asset(_) => true,
        }
    }
}

/// True when an optional sub-action is absent or only reads ("list").
/// Anything else counts as a change, so an unknown action fails closed in
/// read-only mode.
fn is_list(action: &Option<String>) -> bool {
    action
        .as_deref()
        .is_none_or(|a| a.trim().eq_ignore_ascii_case("list"))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ExecArgs {
    /// Python source. bpy, bmesh, mathutils, math, Vector, Matrix, Euler,
    /// Quaternion, Color, C (bpy.context) and D (bpy.data) are predefined.
    /// The value of a trailing expression is returned, like in a REPL.
    pub code: String,
    /// Short name for the undo step, shown in Blender's undo history.
    #[serde(default)]
    pub label: Option<String>,
    /// Set when the script only inspects (use it for every query): skips the
    /// undo step and the diff, and leaves the file unmarked. A read-write
    /// call marks the file changed even when no change is detected. It does
    /// not limit the script, so a read-only server refuses exec anyway.
    #[serde(default)]
    pub read_only: bool,
    /// Seconds before the script is interrupted (default 300, 0 = no limit).
    #[serde(default)]
    pub timeout_s: Option<f64>,
    /// Maximum characters of output returned (default 8000).
    #[serde(default)]
    pub max_output: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SceneArgs {
    /// Columns: loc, rot, scale, dims, geo, mats, mods, parent, coll, vis, data, anim, and as data too matrix, props, light, cam, tris, inst. Default: loc, dims, geo, mats, mods, parent.
    #[serde(default)]
    pub fields: Vec<String>,
    /// Only objects whose name matches this glob (case-insensitive), e.g. "Wall*".
    #[serde(default)]
    pub name: Option<String>,
    /// Only objects assigned a material matching this glob (case-insensitive).
    #[serde(default)]
    pub material: Option<String>,
    /// Only these object types, e.g. ["MESH", "LIGHT"].
    #[serde(default)]
    pub types: Vec<String>,
    /// Only objects in this collection (children included).
    #[serde(default)]
    pub collection: Option<String>,
    /// Only selected objects.
    #[serde(default)]
    pub selected: bool,
    /// Maximum objects listed (default 100; a long reply also stops near
    /// 100 KB and names the next offset; a row bigger than that alone is
    /// left out with a note).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Objects to skip, for paging.
    #[serde(default)]
    pub offset: usize,
    /// View layers instead of the overview: list (layers, active one,
    /// material override, per-collection exclude/holdout/indirect_only),
    /// create, activate, set (material_override and/or collection_flags on
    /// `collection`) or delete. Only list leaves the scene unchanged.
    #[serde(default)]
    pub view_layer_action: Option<String>,
    /// The view layer to create, activate, set or delete. For set and list:
    /// default the active one.
    #[serde(default)]
    pub view_layer: Option<String>,
    /// For set: {"exclude": bool, "holdout": bool, "indirect_only": bool}
    /// applied to `collection` in the view layer.
    #[serde(default)]
    pub collection_flags: Map<String, Value>,
    /// For set: material that replaces every material in the view layer,
    /// "" to clear it.
    #[serde(default)]
    pub material_override: Option<String>,
    /// List the evaluated instances instead of objects, paged (limit at most 1000).
    #[serde(default)]
    pub instances: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum InspectAction {
    /// Every property of one datablock or struct (target).
    #[default]
    Datablock,
    /// The Blender Python API of the running Blender: an operator, a type, a
    /// member, or a search (query).
    Docs,
    /// Mesh geometry in bulk: counts and bounds, and on request vertices,
    /// faces, edges, normals or UVs, paged (object).
    Mesh,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct InspectArgs {
    #[serde(default)]
    pub action: InspectAction,
    /// For datablock: what to inspect. Either "kind:Name" (object, mesh,
    /// material, world, collection, image, node_group, action, armature,
    /// camera, light, curve, scene, text) or a path under bpy.data such as
    /// objects["Cube"].modifiers["Bevel"]. "scene" alone is the current scene.
    #[serde(default)]
    pub target: String,
    /// For datablock: how many levels of nested structs to expand (default 1,
    /// max 3).
    #[serde(default)]
    pub depth: Option<u8>,
    /// For datablock: also list properties that still have their default value.
    #[serde(default)]
    pub all: bool,
    /// For docs: an operator ("mesh.bevel" or "bpy.ops.mesh.bevel"), a type
    /// ("BevelModifier", "bpy.types.Object"), a type member
    /// ("Object.ray_cast"), or free text to search names and descriptions.
    #[serde(default)]
    pub query: String,
    /// For docs: maximum search hits (default 25).
    #[serde(default)]
    pub limit: Option<usize>,
    /// For mesh: the mesh object's name.
    #[serde(default)]
    pub object: String,
    /// For mesh: arrays to return. Any of: verts, faces, edges, normals, uvs.
    /// Empty returns counts and bounds only.
    #[serde(default)]
    pub include: Vec<String>,
    /// For mesh: read it with modifiers applied.
    #[serde(default)]
    pub evaluated: bool,
    /// For mesh: coordinates in world space instead of object space.
    #[serde(default)]
    pub world: bool,
    /// For mesh: first element returned, for paging.
    #[serde(default)]
    pub start: usize,
    /// For mesh: maximum elements per array (default 500).
    #[serde(default)]
    pub count: Option<usize>,
}

impl InspectArgs {
    pub fn to_docs(&self) -> DocsArgs {
        DocsArgs {
            query: self.query.clone(),
            limit: self.limit,
        }
    }

    pub fn to_mesh_get(&self) -> MeshGetArgs {
        MeshGetArgs {
            object: self.object.clone(),
            include: self.include.clone(),
            evaluated: self.evaluated,
            world: self.world,
            start: self.start,
            count: self.count,
        }
    }
}

/// What the bridge handler takes; the tool argument is the action in the merged struct.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocsArgs {
    /// An operator ("mesh.bevel" or "bpy.ops.mesh.bevel"), a type
    /// ("BevelModifier", "bpy.types.Object"), a type member
    /// ("Object.ray_cast"), or free text to search names and descriptions.
    pub query: String,
    /// Maximum search hits (default 25).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum LookView {
    /// Several orthographic views around the targets, on one sheet.
    #[default]
    Angles,
    /// Through the scene camera. overlay=<photo> lays this view (or pose)
    /// over a photo to judge a camera match (overlay_mode blend or edges).
    Camera,
    /// What the user's 3D viewport shows (interactive sessions only).
    Viewport,
    /// The scene camera at several frames, on one sheet.
    Frames,
    /// Image datablocks or files in targets (textures, bakes), on one sheet.
    /// stats=true adds per image, on opaque pixels: mean luminance, %
    /// clipped (>= 254) and near black (< 10), a 16-bin histogram, a verdict.
    Image,
    /// Two images in targets side by side with a difference heatmap; MAE,
    /// RMSE, max_diff and % changed in the structured result.
    Compare,
    /// A tile per saved viewpoint in targets (default all).
    Viewpoints,
    /// A tile per camera in targets (default all).
    Cameras,
    /// A view from pose {eye, target, lens in mm, default 35}.
    Pose,
    /// A cut at section {point, normal}, seen along -normal with that side
    /// removed ([0, 0, 1] a plan, [0, -1, 0] a front).
    Section,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Shading {
    /// Flat studio lighting: best for judging shape.
    #[default]
    Solid,
    /// Base colours and textures under flat studio lighting.
    Material,
    /// Scene lights and world, as a final render would look.
    Rendered,
    /// Edges only, to judge topology.
    Wireframe,
    /// Solid with see-through surfaces.
    Xray,
    /// Neutral clay matcap without textures: judges form and silhouette.
    Clay,
    /// Front faces blue, back faces red: finds flipped normals.
    FaceOrientation,
    /// One flat, distinct colour per material: shows material assignments.
    /// The legend is in the structured result.
    MaterialId,
    /// A UV grid texture on everything: shows stretched, flipped or missing
    /// UVs.
    UvChecker,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LookArgs {
    #[serde(default)]
    pub view: LookView,
    /// Objects to frame. Default: everything visible.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Hide everything except the targets while looking.
    #[serde(default)]
    pub isolate: bool,
    /// For view=angles. Any of: front, back, left, right, top, bottom, iso,
    /// iso_back. Default: iso, front, right, top.
    #[serde(default)]
    pub angles: Vec<String>,
    /// For view=frames: the frame numbers to show.
    #[serde(default)]
    pub frames: Vec<i32>,
    #[serde(default)]
    pub shading: Shading,
    /// Pixels per view on its longer side (default 512, max 1536).
    #[serde(default)]
    pub size: Option<u32>,
    /// Draw each target's name at its centre and return the 2D positions in
    /// the structured result (framed views).
    #[serde(default)]
    pub labels: bool,
    /// Zoom into [min_x, min_y, max_x, max_y] of the frame (0..1 from the
    /// top left) at full detail.
    #[serde(default)]
    pub crop: Option<[f64; 4]>,
    /// Temporary camera [clip_start, clip_end] in metres, to see past walls
    /// or cut the foreground. For view=camera and frames.
    #[serde(default)]
    pub clip: Option<[f64; 2]>,
    #[serde(default)]
    pub pose: Option<LookPose>,
    #[serde(default)]
    pub section: Option<LookSection>,
    #[serde(default)]
    pub overlay: Option<String>,
    #[serde(default)]
    pub overlay_opacity: Option<f64>,
    #[serde(default)]
    pub overlay_mode: Option<OverlayMode>,
    #[serde(default)]
    pub stats: bool,
}

// A free viewpoint for look view=pose.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LookPose {
    pub eye: [f64; 3],
    pub target: [f64; 3],
    #[serde(default)]
    pub lens: Option<f64>,
}

// A cutting plane for look view=section.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LookSection {
    pub point: [f64; 3],
    pub normal: [f64; 3],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum OverlayMode {
    // The view mixed over the photo.
    #[default]
    Blend,
    // The view's outlines over the photo.
    Edges,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum RenderAction {
    /// Blocking render in the active Blender (default). Cameras and viewpoints
    /// render one cell each into `output`; a failed cell does not stop the others.
    #[default]
    Run,
    /// Background render from a checkpoint; returns a job_id. Refused when the
    /// output's disk has under BMCP_MIN_FREE_GB (2) free.
    Start,
    /// Progress, cells and results of a background job (every job without job_id).
    Status,
    /// Stop a background job.
    Cancel,
    /// Preview a finished job's cell (camera), pass or first frame.
    Image,
    /// Read the effective render configuration.
    Settings,
    /// Apply typed fields and raw scene paths in `settings` as one undo step.
    Configure,
    /// The last foreground render (action=run): its layers and passes with size and min/max/mean; with output, write `passes` (default all) as EXR or PNG files (depth normalised for PNG).
    Buffer,
    /// Post-process saved images (files) in a background Blender, scene untouched:
    /// denoise (guides default to a multilayer EXR's denoising passes), effects,
    /// view transform, look, exposures, .cube LUT. Writes exr for linear input
    /// without display settings, else 16-bit png.
    Post,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RenderArgs {
    #[serde(default)]
    pub action: RenderAction,
    /// Background render job id (for status, cancel, image).
    #[serde(default)]
    pub job_id: Option<String>,
    /// image: crop [x0, y0, x1, y1] in 0..1, top-left origin.
    #[serde(default)]
    pub crop: Option<[f32; 4]>,
    /// CYCLES, BLENDER_EEVEE or BLENDER_WORKBENCH. Default: the scene's engine.
    #[serde(default)]
    pub engine: Option<String>,
    /// Sample count override.
    #[serde(default)]
    pub samples: Option<u32>,
    /// Output size in pixels, [width, height]. Default: the scene's.
    #[serde(default)]
    pub resolution: Option<[u32; 2]>,
    /// Camera to render from (default: the scene's); image: the cell.
    #[serde(default)]
    pub camera: Option<String>,
    /// Frame to render. Default: the current frame.
    #[serde(default)]
    pub frame: Option<i32>,
    /// Animation [start, end, step]; configure sets the scene range.
    #[serde(default)]
    pub frames: Option<[i32; 3]>,
    /// File for a still, prefix for frames, directory for cameras or viewpoints
    /// and for buffer.
    #[serde(default)]
    pub output: Option<String>,
    /// Longer side of the image returned to you (default 1024, 0 = none).
    #[serde(default)]
    pub preview_size: Option<u32>,
    /// settings: groups to return (engine, device, frame, resolution, region, output, sampling, denoise, light_paths, color, passes).
    #[serde(default)]
    pub fields: Option<Vec<String>>,
    /// CPU or GPU (Cycles).
    #[serde(default)]
    pub device: Option<String>,
    /// configure: resolution scale in percent (1..1000).
    #[serde(default)]
    pub percentage: Option<u32>,
    /// Denoise the render (Cycles); post: OIDN denoise.
    #[serde(default)]
    pub denoise: Option<bool>,
    /// configure: Cycles adaptive sampling noise threshold; 0 turns it off.
    #[serde(default)]
    pub adaptive_threshold: Option<f32>,
    /// Cycles render time limit in seconds per frame; 0 = none.
    #[serde(default)]
    pub time_limit: Option<f32>,
    /// configure: Cycles total light bounces.
    #[serde(default)]
    pub max_bounces: Option<u32>,
    /// configure: transparent background (film).
    #[serde(default)]
    pub film_transparent: Option<bool>,
    /// Render only [x0, y0, x1, y1] in 0..1 from the top-left; configure [0,0,1,1] clears.
    #[serde(default)]
    pub region: Option<[f32; 4]>,
    /// configure, post: colour management view transform, e.g. AgX, Filmic, Standard.
    #[serde(default)]
    pub view_transform: Option<String>,
    /// configure, post: exposure in EV.
    #[serde(default)]
    pub exposure: Option<f32>,
    /// configure: scene properties by path, e.g. {"render.use_motion_blur": false}.
    #[serde(default)]
    pub settings: Option<Map<String, Value>>,
    /// z, mist, normal, position, vector, ao, diffuse_color, glossy_color, emission, shadow, object_index, material_index, cryptomatte_object|material|asset, denoising_albedo|normal, uv, light_groups. buffer: render result pass names ("Combined", "Depth",
    /// "ViewLayer.Normal"), default all.
    #[serde(default)]
    pub passes: Vec<String>,
    /// exr_multilayer (default) or png (`<stem>_<pass>.png`; depth and mist normalized, ids as colours with a legend).
    #[serde(default)]
    pub pass_format: Option<String>,
    /// "auto": number objects and materials for the index passes; returns a legend.
    #[serde(default)]
    pub index_passes: Option<String>,
    /// Cycles light groups: per_light or per_collection (plus world).
    #[serde(default)]
    pub light_groups: Option<String>,
    /// Cameras to render as cells (names or globs such as "Cam*").
    #[serde(default)]
    pub cameras: Vec<String>,
    /// Saved viewpoints to render as cells (names or globs).
    #[serde(default)]
    pub viewpoints: Vec<String>,
    /// Keep an existing output that passes a header and size check.
    #[serde(default)]
    pub skip_existing: bool,
    /// png, jpeg, exr, exr_multilayer, tiff, or mp4 (frames only).
    /// buffer: exr (default) or png; post: exr, png or jpeg.
    #[serde(default)]
    pub file_format: Option<String>,
    /// Bits per channel: 8 or 16 (png, tiff), 8 (jpeg, mp4), 16 or 32 (exr).
    #[serde(default)]
    pub color_depth: Option<u8>,
    /// With region: write only the region's pixels.
    #[serde(default)]
    pub crop_to_region: Option<bool>,
    /// Extra tonemapped copies in stops, e.g. [-1, 1]; post: one output per offset.
    #[serde(default)]
    pub exposures: Vec<f64>,
    /// image: a pass PNG instead of the beauty.
    #[serde(default)]
    pub pass: Option<String>,
    /// post: image files or globs (* and ? in the file name) to process.
    #[serde(default)]
    pub files: Option<Vec<String>>,
    /// post: folder for the results. Default: next to each input.
    #[serde(default)]
    pub output_dir: Option<String>,
    /// post: added to each output name (default "_post", plus _ev-1 etc. for exposures).
    #[serde(default)]
    pub suffix: Option<String>,
    /// post denoise: albedo guide, a pass of the input or an image file.
    #[serde(default)]
    pub albedo: Option<String>,
    /// post denoise: normal guide, given like albedo (needs an albedo).
    #[serde(default)]
    pub normal: Option<String>,
    /// post denoise: none, fast or accurate (default) guide prefiltering.
    #[serde(default)]
    pub prefilter: Option<String>,
    /// post: look of the view transform, e.g. "AgX - Punchy".
    #[serde(default)]
    pub look: Option<String>,
    /// post: display gamma (default 1).
    #[serde(default)]
    pub gamma: Option<f32>,
    /// post: .cube LUT (3D or 1D) for the display image (png or jpg).
    #[serde(default)]
    pub lut: Option<String>,
    /// post: glare, vignette, chromatic aberration and sharpening.
    #[serde(default)]
    pub effects: Option<PostEffects>,
    /// post: also save and return a before/after contact sheet.
    #[serde(default)]
    pub sheet: bool,
}

/// Effects of render action=post, applied after the denoise in this order.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PostEffects {
    /// Glare type: fog_glow, streaks, bloom, ghosts or simple_star.
    #[serde(default)]
    pub glare: Option<String>,
    /// Glare: linear brightness above which pixels glow (default 1).
    #[serde(default)]
    pub threshold: Option<f32>,
    /// Glare: strength 0..1 (default 1).
    #[serde(default)]
    pub strength: Option<f32>,
    /// Chromatic aberration: lens dispersion 0..1.
    #[serde(default)]
    pub dispersion: Option<f32>,
    /// Sharpening 0..1.
    #[serde(default)]
    pub sharpen: Option<f32>,
    /// Darkening of the corners 0..1.
    #[serde(default)]
    pub vignette: Option<f32>,
    /// Vignette shape: 0 follows the frame, 1 is a circle (default 0.5).
    #[serde(default)]
    pub roundness: Option<f32>,
}

/// What the bridge handler takes; the tool argument is the action in the merged struct.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MeshGetArgs {
    /// Mesh object name.
    pub object: String,
    /// Arrays to return. Any of: verts, faces, edges, normals, uvs. Empty
    /// returns counts and bounds only.
    #[serde(default)]
    pub include: Vec<String>,
    /// Read the mesh with modifiers applied.
    #[serde(default)]
    pub evaluated: bool,
    /// Coordinates in world space instead of object space.
    #[serde(default)]
    pub world: bool,
    /// First element returned, for paging.
    #[serde(default)]
    pub start: usize,
    /// Maximum elements per array (default 500).
    #[serde(default)]
    pub count: Option<usize>,
}

/// What the bridge handler takes; the tool argument is the action in the merged struct.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MeshSetArgs {
    /// Object name. Created if missing; otherwise its geometry is replaced.
    pub object: String,
    /// Vertex positions in object space: [[x, y, z], ...].
    pub verts: Vec<[f32; 3]>,
    /// Faces as lists of vertex indices, counter-clockwise seen from outside.
    #[serde(default)]
    pub faces: Vec<Vec<u32>>,
    /// Loose edges as vertex index pairs. Face edges are derived.
    #[serde(default)]
    pub edges: Vec<[u32; 2]>,
    /// One [u, v] per face corner, in face order.
    #[serde(default)]
    pub uvs: Vec<[f32; 2]>,
    /// Shade smooth instead of flat.
    #[serde(default)]
    pub smooth: bool,
    /// Collection for a new object. Default: the scene's.
    #[serde(default)]
    pub collection: Option<String>,
    /// Material to assign (must exist).
    #[serde(default)]
    pub material: Option<String>,
    /// Object location, for a new object.
    #[serde(default)]
    pub location: Option<[f32; 3]>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum CheckProfile {
    /// Topology and data problems that matter everywhere.
    #[default]
    General,
    /// Real-time engines: triangle budget, UVs, applied transforms, n-gons.
    Game,
    /// 3D printing: watertight, consistent normals, volume, size in mm.
    Print,
    /// Scene-wide health audit: missing images/libraries, texture color spaces,
    /// empty material slots, viewport-vs-render visibility mismatches, and orphans.
    Scene,
    /// What makes the scene heavy to render: top objects by triangles with
    /// instances (proxies counted unproxied), textures, duplicate meshes and
    /// images, coincident objects, subdivision, hidden heavy objects, memory.
    Heavy,
    /// Skinned characters: constraints without their target or bone, vertices
    /// without deform weight or with more than max_influences.
    Rig,
}

/// What the bridge handler takes; the tool argument is the action in the merged struct.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CheckArgs {
    /// Mesh objects to check. Default: all visible meshes (rig: all objects).
    #[serde(default)]
    pub objects: Vec<String>,
    #[serde(default)]
    pub profile: CheckProfile,
    /// Check the mesh as exported, with modifiers applied (default true;
    /// rig: false).
    #[serde(default)]
    pub evaluated: Option<bool>,
    /// Triangle budget per object, overriding the profile's (heavy: 100000).
    #[serde(default)]
    pub max_tris: Option<usize>,
    /// For heavy and rig: list length (default 20).
    #[serde(default)]
    pub top: Option<usize>,
    /// For heavy: report render subdivision above this (default 2).
    #[serde(default)]
    pub max_subdiv: Option<u32>,
    /// For rig: most bones that may move one vertex (default 4).
    #[serde(default)]
    pub max_influences: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum NodesAction {
    /// Dump a node tree in the same format apply accepts.
    #[default]
    Get,
    /// Create or update nodes and links from a spec.
    Apply,
    /// Sockets and properties of one node type (give its type in query).
    Describe,
    /// Find node types by name (give text in query).
    Search,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NodeDef {
    /// Node name, unique in the tree. An existing node with this name is updated.
    pub id: String,
    /// Node type such as ShaderNodeTexNoise. Required for a new node.
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    /// Editor position [x, y]. Laid out automatically when omitted.
    #[serde(default)]
    pub loc: Option<[f32; 2]>,
    /// Node properties, e.g. {"blend_type": "MULTIPLY", "image": "wood.png"}.
    /// Datablocks are referenced by name.
    #[serde(default)]
    pub props: Map<String, Value>,
    /// Values for unlinked inputs, keyed by socket name, identifier or index.
    #[serde(default)]
    pub inputs: Map<String, Value>,
    /// Values for outputs that carry one (Value, RGB nodes).
    #[serde(default)]
    pub outputs: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SocketDef {
    pub name: String,
    /// INPUT or OUTPUT.
    pub in_out: String,
    /// Socket type such as NodeSocketFloat or NodeSocketGeometry.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub default: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NodeSpec {
    #[serde(default)]
    pub nodes: Vec<NodeDef>,
    /// Each link is [from_node, from_socket, to_node, to_socket]. A socket is
    /// a name, an identifier or an index.
    #[serde(default)]
    pub links: Vec<Vec<Value>>,
    /// Group inputs and outputs, for node groups and geometry node modifiers.
    #[serde(default)]
    pub interface: Vec<SocketDef>,
    /// Names of nodes to delete.
    #[serde(default)]
    pub remove: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NodesArgs {
    #[serde(default)]
    pub action: NodesAction,
    /// The tree: "material:Name", "world:Name", "group:Name",
    /// "object:Name/modifier:Name" (geometry nodes) or "scene:Name"
    /// (compositor). apply creates the material, group or modifier if missing.
    #[serde(default)]
    pub target: Option<String>,
    /// For apply.
    #[serde(default)]
    pub spec: Option<NodeSpec>,
    /// For apply: remove every existing node first.
    #[serde(default)]
    pub clear: bool,
    /// For describe and search.
    #[serde(default)]
    pub query: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ExportPreset {
    /// FBX for Unity.
    Unity,
    /// FBX for Unreal Engine.
    Unreal,
    /// GLB for Godot.
    Godot,
    /// GLB for three.js and other web viewers.
    Web,
    /// STL in millimetres for slicers.
    Print,
}

/// What the bridge handler takes; the tool argument is the action in the merged struct.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExportArgs {
    /// Destination file. The extension picks the format (glb, gltf, fbx, obj,
    /// stl, ply, usd, usdc, usda, usdz, abc) unless a preset does.
    pub path: String,
    /// Object names or globs to export. Default: the whole scene.
    #[serde(default)]
    pub objects: Vec<String>,
    /// Export only the currently selected objects.
    #[serde(default)]
    pub selected: bool,
    #[serde(default)]
    pub preset: Option<ExportPreset>,
    /// Write triangles instead of quads and n-gons (FBX, OBJ, PLY, USD,
    /// Alembic). glTF and STL always store triangles.
    #[serde(default)]
    pub triangulate: Option<bool>,
    /// Scale applied to the written file (FBX, OBJ, STL, PLY, Alembic),
    /// e.g. 100 for centimetres. Overrides the preset's scale.
    #[serde(default)]
    pub unit_scale: Option<f64>,
    /// Forward axis of the file: X, Y, Z, -X, -Y or -Z (FBX, OBJ, STL, PLY, USD).
    #[serde(default)]
    pub axis_forward: Option<String>,
    /// Up axis of the file: X, Y, Z, -X, -Y or -Z (glTF accepts Y or Z).
    #[serde(default)]
    pub axis_up: Option<String>,
    /// Import the written file into a scratch collection, compare its mesh
    /// objects, triangles and materials with what was exported, then remove
    /// everything it brought in. The scene is left as it was. Positions are
    /// not compared. FBX also checks shape key and bone names in the file,
    /// not animation clips.
    /// FBX and glTF fail it when a switched-off object is written without
    /// its modifiers.
    #[serde(default)]
    pub verify_reimport: bool,
    /// Extra keyword arguments for the export operator, overriding the preset
    /// and the typed fields above.
    #[serde(default)]
    pub options: Map<String, Value>,
}

/// What the bridge handler takes; the tool argument is the action in the merged struct.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportArgs {
    /// File to import: glb, gltf, fbx, obj, stl, ply, usd*, abc, svg, or blend
    /// (appends or links its objects/collections).
    pub path: String,
    /// For .blend files: link datablocks instead of appending copies (default false).
    #[serde(default)]
    pub link: bool,
    /// For .blend files: only import objects matching these name globs (empty = all).
    #[serde(default)]
    pub objects: Vec<String>,
    /// For .blend files: import collections matching these name globs instead of raw objects.
    #[serde(default)]
    pub collections: Vec<String>,
    /// Destination collection to place imported objects/collections into (created if missing).
    #[serde(default)]
    pub collection: Option<String>,
    /// Extra keyword arguments for the import operator.
    #[serde(default)]
    pub options: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FileAction {
    /// Path, unsaved changes, Blender version, statistics.
    #[default]
    Info,
    Open,
    Save,
    SaveAs,
    /// Write a copy without changing the current file path (a checkpoint).
    SaveCopy,
    /// Start from the startup scene, or with empty from no objects at all.
    New,
    /// Write objects to glTF/GLB, FBX, OBJ, STL, PLY, USD or Alembic (path).
    /// Presets set axes, scale and options for a destination.
    Export,
    /// Bring in a 3D file (glb, gltf, fbx, obj, stl, ply, usd*, abc, svg), or
    /// append or link objects or collections from a .blend (path).
    Import,
    /// List external/packed images and linked .blend libraries, flagging missing files.
    Deps,
    /// Search `roots` to relink missing images and libraries (use dry_run=true to plan).
    Relink,
    /// Report or remove unused (orphan) datablocks (use dry_run=true to count only).
    Purge,
    /// Check a .blend on disk (default: the current file): size, header and
    /// SHA-256; with cold_reopen, also open it in a separate background
    /// Blender and report what it contains. Changes nothing.
    Validate,
    /// What differs from a checkpoint .blend (path): objects added, removed and
    /// modified (also mesh layers, modifier settings, pose), and settings of
    /// materials, lights, cameras, worlds, node groups, images, actions and the
    /// scene. identical is true only if nothing differs and nothing it met was
    /// unreadable (incomplete); not_compared names what it never looks at.
    /// Changes nothing.
    Diff,
    /// Merge identical datablocks, remapping users: meshes identical element
    /// for element, images of one file or packed bytes, numbered material
    /// copies ("Wood.001") with the same node tree. What is not provably
    /// identical stays and is reported. dry_run only plans.
    Dedupe,
    /// Assemble the open scene from collections of other .blend files
    /// (sources), resolving name clashes with on_conflict, into `collection`;
    /// optionally save_as atomically (cold_reopen validates it). One undo step.
    Merge,
}

/// One .blend file a merge takes collections from.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MergeSource {
    /// The .blend file.
    pub path: String,
    /// Collection names or globs (default: the file's top-level collections).
    #[serde(default)]
    pub collections: Vec<String>,
    /// append (default) or link.
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FileArgs {
    #[serde(default)]
    pub action: FileAction,
    /// For open, save_as, save_copy, validate and diff: the .blend file. For export:
    /// the destination, whose extension picks the format (glb, gltf, fbx, obj,
    /// stl, ply, usd, usdc, usda, usdz, abc) unless a preset does. For import:
    /// the file (glb, gltf, fbx, obj, stl, ply, usd*, abc, svg, or blend).
    #[serde(default)]
    pub path: Option<String>,
    /// For open and new: proceed even if the current file has unsaved changes.
    #[serde(default)]
    pub discard_changes: bool,
    /// For new: start without any objects or their data, instead of from the
    /// startup scene (Blender's default has a cube, a camera and a light).
    #[serde(default)]
    pub empty: bool,
    /// For save, save_as and save_copy: write a compressed .blend file.
    #[serde(default)]
    pub compress: Option<bool>,
    /// For save, save_as and save_copy: temporarily skip embedded thumbnail
    /// generation (avoids stalls on large scenes or software GL).
    #[serde(default)]
    pub no_thumbnail: bool,
    /// For save, save_as and save_copy: validate the written .blend header
    /// and include exact byte size and SHA-256 in the reply.
    #[serde(default)]
    pub verify: bool,
    /// For relink: directories to search recursively for missing assets.
    #[serde(default)]
    pub roots: Vec<String>,
    /// For relink, purge and dedupe: report planned changes only.
    #[serde(default)]
    pub dry_run: bool,
    /// For relink: pack newly resolved images into the .blend file.
    #[serde(default)]
    pub pack: bool,
    /// For save_as and save_copy: write to a temporary file next to path,
    /// check it, then rename it over path, so a failed save never damages
    /// an existing file.
    #[serde(default)]
    pub atomic: bool,
    /// For validate (and merge with save_as): also open the file in a fresh
    /// background Blender to prove it loads (takes a few seconds).
    #[serde(default)]
    pub cold_reopen: bool,
    /// For export: object names or globs to export (default: the whole scene).
    /// For import of a .blend: only the objects matching these name globs
    /// (empty = all).
    #[serde(default)]
    pub objects: Vec<String>,
    /// For export: only the currently selected objects.
    #[serde(default)]
    pub selected: bool,
    /// For export: destination preset.
    #[serde(default)]
    pub preset: Option<ExportPreset>,
    /// For export: write triangles instead of quads and n-gons (FBX, OBJ, PLY,
    /// USD, Alembic). glTF and STL always store triangles.
    #[serde(default)]
    pub triangulate: Option<bool>,
    /// For export: scale applied to the written file (FBX, OBJ, STL, PLY,
    /// Alembic), e.g. 100 for centimetres. Overrides the preset's scale.
    #[serde(default)]
    pub unit_scale: Option<f64>,
    /// For export: forward axis of the file: X, Y, Z, -X, -Y or -Z (FBX, OBJ,
    /// STL, PLY, USD).
    #[serde(default)]
    pub axis_forward: Option<String>,
    /// For export: up axis of the file: X, Y, Z, -X, -Y or -Z (glTF accepts Y or Z).
    #[serde(default)]
    pub axis_up: Option<String>,
    /// For export: import the written file into a scratch collection, compare
    /// its mesh objects, triangles and materials with what was exported, then
    /// remove everything it brought in. The scene is left as it was. Positions
    /// are not compared. FBX also checks shape key and bone names in the file,
    /// not animation clips. FBX and glTF fail it when a switched-off object is
    /// written without its modifiers.
    #[serde(default)]
    pub verify_reimport: bool,
    /// For import of a .blend: link datablocks instead of appending copies.
    #[serde(default)]
    pub link: bool,
    /// For import of a .blend: import collections matching these name globs
    /// instead of raw objects.
    #[serde(default)]
    pub collections: Vec<String>,
    /// For import and merge: collection to place the imported objects or
    /// collections into (created if missing).
    #[serde(default)]
    pub collection: Option<String>,
    /// For export and import: extra keyword arguments for the operator; for
    /// export they override the preset and the typed fields.
    #[serde(default)]
    pub options: Map<String, Value>,
    /// For dedupe: meshes, images, materials (default all).
    #[serde(default)]
    pub kinds: Vec<String>,
    /// For merge: the .blend files and collections to bring in.
    #[serde(default)]
    pub sources: Vec<MergeSource>,
    /// For merge: on a collection name clash: rename (default), replace or skip.
    #[serde(default)]
    pub on_conflict: Option<String>,
    /// For merge: save the result here afterwards, atomically.
    #[serde(default)]
    pub save_as: Option<String>,
}

impl FileArgs {
    pub fn to_export(&self) -> ExportArgs {
        ExportArgs {
            path: self.path.clone().unwrap_or_default(),
            objects: self.objects.clone(),
            selected: self.selected,
            preset: self.preset,
            triangulate: self.triangulate,
            unit_scale: self.unit_scale,
            axis_forward: self.axis_forward.clone(),
            axis_up: self.axis_up.clone(),
            verify_reimport: self.verify_reimport,
            options: self.options.clone(),
        }
    }

    pub fn to_import(&self) -> ImportArgs {
        ImportArgs {
            path: self.path.clone().unwrap_or_default(),
            link: self.link,
            objects: self.objects.clone(),
            collections: self.collections.clone(),
            collection: self.collection.clone(),
            options: self.options.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct UndoArgs {
    /// Redo instead of undo.
    #[serde(default)]
    pub redo: bool,
    /// Number of steps (default 1).
    #[serde(default)]
    pub steps: Option<u32>,
}

/// Internal: asks the bridge to bring a downloaded asset into the scene.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AssetArgs {
    /// hdri, texture or model.
    pub kind: String,
    pub name: String,
    /// Local files keyed by role (hdri, diffuse, rough, normal, ...).
    pub files: Map<String, Value>,
    /// For textures: object to assign the new material to.
    #[serde(default)]
    pub object: Option<String>,
}

/// What the assets tool asks of Blender's own asset system.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LibraryAction {
    #[default]
    Mark,
    Unmark,
    Catalogs,
    InspectFile,
    ImportAsset,
}

/// Internal: the Blender asset library actions of the assets tool.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LibraryArgs {
    pub action: LibraryAction,
    /// For mark and unmark: "kind:Name" (object, collection, material,
    /// node_group, world, action), Name may be a glob.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Catalog path such as "Furniture/Chairs".
    #[serde(default)]
    pub catalog: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    /// For mark: generate previews (default true).
    #[serde(default)]
    pub preview: Option<bool>,
    /// For catalogs, inspect_file and import_asset: the .blend file.
    #[serde(default)]
    pub path: Option<String>,
    /// For import_asset: the asset's name.
    #[serde(default)]
    pub name: Option<String>,
    /// For inspect_file and import_asset: datablock kind (object,
    /// collection, material, node_group, world, action).
    #[serde(default)]
    pub id_type: Option<String>,
    /// For import_asset: link instead of append.
    #[serde(default)]
    pub link: bool,
    /// For import_asset: collection that receives the objects.
    #[serde(default)]
    pub collection: Option<String>,
    /// For import_asset of a collection: add an instance empty of it
    /// instead of its objects.
    #[serde(default)]
    pub instance: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ObjectAction {
    /// Add a primitive, light, camera, empty, text, curve, armature or
    /// collection instance (kind).
    #[default]
    Create,
    /// Set location, rotation (degrees) and scale; relative=true adds instead.
    /// yaw_only=true keeps objects upright.
    Transform,
    /// Copy objects (with their own data unless linked=true).
    Duplicate,
    /// Delete objects. dry_run lists references; include_children; mode unlink
    /// keeps them and their data. Children that stay are unparented in place.
    Delete,
    /// Parent objects to `parent` keeping their place; parent="" clears it.
    Parent,
    /// Merge objects into the first one.
    Join,
    /// Apply rotation and scale into the data (options: location, rotation, scale).
    Apply,
    /// Move the origin: origin = geometry, bottom, center_of_mass, cursor or [x, y, z].
    Origin,
    /// Collections, by options.mode: move (default; created if missing), link,
    /// unlink, exclude, create/reparent (under `parent`), rename (to `name`),
    /// flags (options.hide_render, hide_viewport, hide_select, in any mode).
    Collection,
    /// Make these the selection, the first one active.
    Select,
    /// Show or hide in viewport and render (visible).
    Visibility,
    Rename,
    /// Convert to mesh with modifiers applied (options.target for another type).
    Convert,
    /// Lower objects until they rest on what is below them (or on Z=0).
    Drop,
    /// Set custom properties (props) and remove others (unset).
    CustomProps,
    /// Set objects onto the surface objects below them (mode: rigid_origin,
    /// rigid_contact or vertex_project).
    Drape,
    /// Place copies of `objects` at seeded random points of `surface`
    /// (count, seed, scale_range, yaw_range, min_spacing, exclude,
    /// align_normal). Copies share their data unless linked=false.
    Scatter,
    /// Lighter viewport, same render: options.display (bounds, wire) or
    /// options.decimate (ratio 0-1; export, measure and tris see it too); options.clear=true restores.
    Proxy,
    /// Make collection-instance empties (and Geometry Nodes instancers'
    /// Object/Collection inputs) among `objects` use `prototype` instead,
    /// optionally only where they use from_prototype; dry_run reports only.
    SwapPrototype,
    /// Turn mesh `objects` into cloth: preset, options (cloth settings), pin,
    /// colliders in `surface`, frames; bake simulates them, apply_at_frame
    /// keeps that frame's shape as the mesh (UVs and materials stay).
    Cloth,
    /// Skin garments (`objects`) like the body in `surface`: nearest bone
    /// weights, smoothed, plus an Armature modifier. options: max_influences
    /// (default 4), smooth_steps (default 10), overwrite (default false).
    TransferWeights,
}

impl ObjectAction {
    pub fn has_dry_run(self) -> bool {
        matches!(
            self,
            Self::Delete | Self::SwapPrototype | Self::TransferWeights
        )
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ObjectArgs {
    pub action: ObjectAction,
    /// Objects to act on: names or globs such as "Wall*". Not used by create.
    #[serde(default)]
    pub objects: Vec<String>,
    /// For create: cube, plane, circle, sphere, ico_sphere, cylinder, cone,
    /// torus, grid, monkey, empty, camera, point, sun, spot, area, text,
    /// curve, armature, instance. A curve with options.points ([[x, y, z],
    /// ...]) is built from them; options.spline_type (POLY, BEZIER, NURBS),
    /// closed, bevel_depth and resolution_u shape it; options.splines
    /// ([{points, type, closed, handles_left, handles_right, radius, tilt}])
    /// builds several, options.profile (curve object or round depth) sweeps
    /// one, options.replace=true rebuilds the curve name.
    #[serde(default)]
    pub kind: Option<String>,
    /// Name for the created, duplicated or renamed object.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub location: Option<[f64; 3]>,
    /// Euler XYZ in degrees.
    #[serde(default)]
    pub rotation: Option<[f64; 3]>,
    /// For create of a mesh primitive: built into the mesh (object scale
    /// stays 1) and multiplied by the primitive's default size. cube, sphere,
    /// cylinder and cone are 2 m across by default, so scale [1, 2, 3] makes a
    /// 2 x 4 x 6 m cube. For a size in metres pass options.size 1 (cube),
    /// radius 0.5 (sphere), radius 0.5 and depth 1 (cylinder) or radius1 0.5
    /// and depth 1 (cone). sphere and ico_sphere take no depth; ico_sphere
    /// takes radius too, but its bounds can come out narrower. plane, grid,
    /// circle and monkey ignore it (scale them with transform afterwards);
    /// torus takes it as object scale. For transform: the object scale.
    #[serde(default)]
    pub scale: Option<[f64; 3]>,
    /// For transform and duplicate: offsets from the current values
    /// (scale multiplies).
    #[serde(default)]
    pub relative: bool,
    /// For create: options of the add operator (size, radius, depth, vertices,
    /// segments, ...) or properties of the new data (energy, color, lens,
    /// body, ...). For apply and convert: operator options.
    #[serde(default)]
    pub options: Map<String, Value>,
    /// The new parent object (parent) or parent collection (collection create, reparent).
    #[serde(default)]
    pub parent: Option<String>,
    /// Target collection, created if missing (scatter: "Scatter"); for create, rename, reparent, flags the one to change.
    #[serde(default)]
    pub collection: Option<String>,
    /// For create: an existing material to assign.
    #[serde(default)]
    pub material: Option<String>,
    /// For duplicate: share the mesh data instead of copying it (default
    /// false). For scatter: default true.
    #[serde(default)]
    pub linked: Option<bool>,
    #[serde(default)]
    pub origin: Option<Value>,
    #[serde(default)]
    pub visible: Option<bool>,
    /// For apply, origin, convert and join on objects whose data other
    /// objects also use: edit_shared (default) edits it for all of them,
    /// make_single_user gives each object its own copy first, reject fails.
    /// For transfer_weights the default is reject.
    #[serde(default)]
    pub shared_policy: Option<String>,
    /// For custom_props: custom properties to set, e.g. {"price": 120}.
    #[serde(default)]
    pub props: Map<String, Value>,
    /// For custom_props: custom property names to remove.
    #[serde(default)]
    pub unset: Vec<String>,
    /// For create, transform and duplicate: rotate about Z only, keeping X
    /// and Y at 0 so the object stays upright.
    #[serde(default)]
    pub yaw_only: bool,
    /// For create: make an empty that instances the collection named in
    /// options.collection (same as kind=instance).
    #[serde(default)]
    pub collection_instance: bool,
    /// For drape: the objects to rest on (names or globs). For scatter: mesh
    /// objects to place the copies on; points are spread evenly by area over
    /// their upward-facing faces (all faces with align_normal=true). For
    /// transfer_weights: the one body to copy from.
    #[serde(default)]
    pub surface: Vec<String>,
    /// For drape: rigid_origin (default, the origin goes onto the surface),
    /// rigid_contact (the lowest point touches the surface), or
    /// vertex_project (every vertex follows the surface along -Z, keeping
    /// its height above the object's bottom). For delete: delete_data or unlink.
    /// For collection: move (default), link, unlink, exclude, create, rename,
    /// reparent or flags.
    #[serde(default)]
    pub mode: Option<String>,
    /// For drape: extra height above the surface in metres.
    #[serde(default)]
    pub offset: Option<f64>,
    /// For drape with a rigid mode and for scatter: tilt the object (copies)
    /// to the surface normal instead of keeping its orientation (upright).
    #[serde(default)]
    pub align_normal: bool,
    /// For scatter: objects whose footprint seen from above must stay empty.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// For scatter: how many copies to place (default 20, at most 5000).
    #[serde(default)]
    pub count: Option<usize>,
    /// For scatter: random seed (default 42); the same seed on the same
    /// scene gives the same placement.
    #[serde(default)]
    pub seed: Option<u64>,
    /// For scatter: [min, max] factor on the prototype's scale (default [1, 1]).
    #[serde(default)]
    pub scale_range: Option<[f64; 2]>,
    /// For scatter: [min, max] turn around Z in degrees (default [0, 360]).
    #[serde(default)]
    pub yaw_range: Option<[f64; 2]>,
    /// For scatter: minimum distance in XY between two placed copies.
    #[serde(default)]
    pub min_spacing: Option<f64>,
    /// For create of a light: kelvin, 800-20000 (Blender 4.5+).
    #[serde(default)]
    pub temperature: Option<f64>,
    /// For delete: only list what goes and what refers to it; for
    /// swap_prototype: report what would change without changing it. For
    /// transfer_weights: check and compute, write nothing.
    #[serde(default)]
    pub dry_run: bool,
    /// For delete: delete the children too.
    #[serde(default)]
    pub include_children: bool,
    /// For swap_prototype: the collection (or object, for Object inputs) to instance instead.
    #[serde(default)]
    pub prototype: Option<String>,
    /// For swap_prototype: only where this collection or object (glob) is instanced now.
    #[serde(default)]
    pub from_prototype: Option<String>,
    /// For swap_prototype: Geometry Nodes input name or identifier (default: all Object/Collection inputs).
    #[serde(default)]
    pub socket: Option<String>,
    /// For cloth: cotton, silk, denim, leather or rubber (Blender's presets).
    #[serde(default)]
    pub preset: Option<String>,
    /// For cloth: what stays put: vertex group name, "selection" or {"above_z": metres}.
    #[serde(default)]
    pub pin: Option<Value>,
    /// For cloth: [start, end] simulated (default 1 to 60, at most 1000 frames).
    #[serde(default)]
    pub frames: Option<[i32; 2]>,
    /// For cloth: simulate the frame range now.
    #[serde(default)]
    pub bake: bool,
    /// For cloth: keep this frame's shape as the mesh, removing the Cloth modifier.
    #[serde(default)]
    pub apply_at_frame: Option<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SetArgs {
    /// What to change, addressed like inspect: "kind:Name", "scene", or a
    /// path under bpy.data such as objects["Cube"].modifiers["Bevel"].
    pub target: String,
    /// Property values by name, as inspect shows them. Dotted paths reach
    /// nested structs ("cycles.samples", "render.fps"). Datablocks are given
    /// by name, angles in radians.
    pub values: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ModifierAction {
    #[default]
    Add,
    /// Change properties of an existing modifier.
    Set,
    /// Bake the modifier (or all of them when name is omitted) into the mesh.
    Apply,
    /// Remove the modifier (or all of them when name is omitted).
    Remove,
    /// Move the modifier to position `index` in the stack.
    Move,
    /// The modifier stack of each object, with Geometry Nodes inputs (name,
    /// identifier, value) and the evaluated instance count. Read-only.
    List,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ModifierArgs {
    #[serde(default)]
    pub action: ModifierAction,
    /// Objects: names or globs. For list, empty means every object that has
    /// modifiers.
    #[serde(default)]
    pub objects: Vec<String>,
    /// For add: the modifier type, e.g. BEVEL, SUBSURF, MIRROR, ARRAY,
    /// SOLIDIFY, BOOLEAN, DECIMATE, NODES.
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    /// Modifier name.
    #[serde(default)]
    pub name: Option<String>,
    /// Modifier properties, e.g. {"width": 0.02, "segments": 3}. Objects and
    /// node groups are given by name. On a NODES modifier, Geometry Nodes
    /// inputs are set by socket name or identifier: {"node_group": "Scatter",
    /// "Count": 12, "Socket_3": 0.5}.
    #[serde(default)]
    pub props: Map<String, Value>,
    #[serde(default)]
    pub index: Option<usize>,
    /// For add and set: show the modifier in the viewport.
    #[serde(default)]
    pub viewport: Option<bool>,
    /// For add and set: use the modifier in renders.
    #[serde(default)]
    pub render: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum MaterialAction {
    /// Create the material or update the values given; assigns it to
    /// `objects` when present.
    #[default]
    Set,
    /// Assign an existing material to objects.
    Assign,
    /// Materials with main values and users, filtered (`objects`, `name`
    /// glob, emissive) and paged.
    List,
    /// Swap material `name` for `replace_with` in every slot of `objects`
    /// (default: every object in the scene), keeping slot indices.
    Replace,
    /// Image datablocks: `mode` list (default, read-only, UDIM tiles
    /// checked), pack, unpack, set_colorspace, replace (repoint one image to
    /// `path`) or reload, on `images` (names or globs; default all).
    Textures,
    /// Fix FBX and OBJ imports: data maps Non-Color, colour maps sRGB, Normal
    /// Map and Bump nodes, gloss inverted into Roughness, opacity into Alpha.
    /// Roles from file-name suffixes and sockets fed. Scope as list.
    Repair,
    /// JSON of materials: values, maps (input, path, colour space, UDIM
    /// tiles, nodes between) and mapping. Returned, or written to `path`.
    /// Scope as list.
    Manifest,
    /// Image files processed by the server, no Blender needed: `mode` pack
    /// (channels into one image), invert, height_to_normal, resize,
    /// seamless, to_8bit or to_16bit; writes a PNG (output) and reports its
    /// size and sha256. assign wires it into material `name`.
    #[serde(rename = "texture_set")]
    TextureSet,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MaterialArgs {
    #[serde(default)]
    pub action: MaterialAction,
    #[serde(default)]
    pub name: Option<String>,
    /// [r, g, b] or [r, g, b, a], linear 0-1.
    #[serde(default)]
    pub base_color: Option<Vec<f64>>,
    #[serde(default)]
    pub metallic: Option<f64>,
    #[serde(default)]
    pub roughness: Option<f64>,
    /// Emission colour [r, g, b].
    #[serde(default)]
    pub emission: Option<Vec<f64>>,
    #[serde(default)]
    pub emission_strength: Option<f64>,
    #[serde(default)]
    pub alpha: Option<f64>,
    /// Glass-like transmission, 0-1.
    #[serde(default)]
    pub transmission: Option<f64>,
    #[serde(default)]
    pub ior: Option<f64>,
    /// Image files or image names by channel: base_color, roughness,
    /// metallic, normal, emission, alpha. {"image": ..., "channel": "g"}
    /// feeds one channel of the image (r, g, b or a).
    #[serde(default)]
    pub textures: Map<String, Value>,
    /// Objects (names or globs) that get the material; for list, repair and
    /// manifest, the scope.
    #[serde(default)]
    pub objects: Vec<String>,
    /// Material slot to fill. Default: replace all slots.
    #[serde(default)]
    pub slot: Option<usize>,
    /// For set: texture tiling [u, v] on the Mapping node that feeds every
    /// image texture of the material (created when missing).
    #[serde(default)]
    pub uv_scale: Option<[f64; 2]>,
    /// For set: texture offset [u, v] on the same Mapping node.
    #[serde(default)]
    pub uv_offset: Option<[f64; 2]>,
    /// For set: texture rotation in degrees on the same Mapping node.
    #[serde(default)]
    pub uv_rotation: Option<f64>,
    /// For set: what to do when a value targets an input already driven by a
    /// link (a texture or node). "warn" (default) sets the hidden value and
    /// says so, "error" refuses, "unlink" removes the link and sets it.
    #[serde(default)]
    pub linked_policy: Option<String>,
    /// For replace: the material that takes the place of `name`.
    #[serde(default)]
    pub replace_with: Option<String>,
    /// For textures: list (default), pack, unpack, set_colorspace, replace, reload.
    /// For texture_set: pack, invert, height_to_normal, resize, seamless,
    /// to_8bit or to_16bit.
    #[serde(default)]
    pub mode: Option<String>,
    /// For textures: image names or globs. Default: every image.
    #[serde(default)]
    pub images: Vec<String>,
    /// For textures set_colorspace and replace: e.g. "sRGB" or "Non-Color".
    #[serde(default)]
    pub colorspace: Option<String>,
    /// For list: materials to skip.
    #[serde(default)]
    pub offset: Option<usize>,
    /// For list: page size (default 200, max 1000).
    #[serde(default)]
    pub limit: Option<usize>,
    /// For list: all inputs; for textures, manifest: image sizes.
    #[serde(default)]
    pub detail: bool,
    /// For list: light-emitting only.
    #[serde(default)]
    pub emissive: bool,
    /// For repair: report only.
    #[serde(default)]
    pub dry_run: bool,
    /// For manifest: the file to write; for replace: the new image.
    #[serde(default)]
    pub path: Option<String>,
    /// For set: emission colour, kelvin 800-20000.
    #[serde(default)]
    pub temperature: Option<f64>,
    /// For reload, replace and unpack: go ahead even if edits or packed
    /// pixels would be lost.
    #[serde(default)]
    pub discard_changes: bool,
    /// For texture_set: the input image (PNG or JPEG) of every mode but pack.
    #[serde(default)]
    pub source: Option<String>,
    /// For texture_set pack: r/g/b/a to a file, a constant 0-1 or {path, channel: r|g|b|a|luma,
    /// invert}. For invert: channels to flip, e.g. {"g": true} (default rgb).
    #[serde(default)]
    pub channels: Map<String, Value>,
    /// For texture_set: the PNG to write. Default: next to the input.
    #[serde(default)]
    pub output: Option<String>,
    /// For texture_set resize: [w, h] (default: nearest powers of two); for pack: one common size.
    #[serde(default)]
    pub size: Option<[u32; 2]>,
    /// For texture_set resize: nearest, linear, cubic or lanczos (default).
    #[serde(default)]
    pub filter: Option<String>,
    /// For texture_set height_to_normal: bump strength (default 1).
    #[serde(default)]
    pub strength: Option<f64>,
    /// For texture_set height_to_normal: opengl (default, Blender) or directx.
    #[serde(default)]
    pub normal_format: Option<String>,
    /// For texture_set seamless: blended border, fraction of the image (default 0.15, max 0.5).
    #[serde(default)]
    pub blend: Option<f64>,
    /// For texture_set: wire the result into material `name`, input to image channel,
    /// e.g. {"roughness": "g", "metallic": "b"} or {"normal": "rgb"}.
    #[serde(default)]
    pub assign: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum MeshEditOp {
    /// Create a mesh object, or replace the geometry of an existing one, from
    /// verts and faces in one call: fast for any size. objects[0] names it.
    SetGeometry,
    /// Merge vertices closer than `distance` (default 0.0001).
    Merge,
    /// Recalculate normals to point outside.
    Normals,
    /// Flip all normals.
    Flip,
    Triangulate,
    /// Join triangles into quads where they are flat enough.
    Quads,
    /// Reduce triangles to `ratio` (0-1) or to about `target_tris`; with
    /// `angle`, dissolve flat regions instead.
    Decimate,
    /// Subdivision surface, `levels` times (mode "simple" keeps the shape).
    Subdivide,
    /// Rebuild as a uniform watertight mesh with cells of `voxel_size`.
    Remesh,
    FillHoles,
    /// Remove vertices and edges that belong to no face.
    DeleteLoose,
    /// Remove zero-area faces and zero-length edges.
    Degenerate,
    /// Dissolve edges between faces flatter than `angle` degrees (default 5).
    Dissolve,
    ShadeSmooth,
    ShadeFlat,
    /// Smooth, with edges sharper than `angle` degrees (default 30) kept hard.
    ShadeAuto,
    /// Replace the mesh with its convex hull (a collision shape).
    ConvexHull,
    /// Combine with `other`: mode union, difference or intersect.
    Boolean,
    /// Mirror one half onto the other: mode "+X to -X" style direction
    /// (POSITIVE_X, NEGATIVE_X, POSITIVE_Y, ...), default POSITIVE_X.
    Symmetrize,
    /// Split disconnected mesh islands into separate objects.
    SeparateLoose,
    /// Split faces into separate objects grouped by material slot.
    SeparateMaterial,
    /// Extrude the selected faces as one region by `distance` along their
    /// normal, or by `delta` (object space); `individual` extrudes each face
    /// along its own normal.
    Extrude,
    /// Inset the selected faces by `distance`, raised by `depth`;
    /// `individual` insets each face on its own.
    Inset,
    /// Bevel the selected edges (or vertices with select.domain "vert") by
    /// `distance`, with `segments` and `profile` (0-1, 0.5 = round).
    Bevel,
    /// Assign `material` to the selected faces, adding a slot when the object
    /// has none for it.
    SetFaceMaterial,
    /// Mark the selected edges sharp (mode "clear" makes them smooth again).
    /// With `angle`, only edges between faces sharper than that many degrees.
    SetSharp,
}

/// Which part of a mesh an operation acts on. Criteria combine: an element
/// must match all of the ones given. Faces chosen this way also select their
/// edges and vertices; vertices select the edges and faces they close.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MeshSelect {
    /// face, edge or vert. Default: face for extrude, inset and
    /// set_face_material, edge for bevel and set_sharp, else face.
    #[serde(default)]
    pub domain: Option<String>,
    /// Element indices in that domain.
    #[serde(default)]
    pub indices: Option<Vec<usize>>,
    /// Faces with this material (name or slot number); edges and vertices
    /// that touch such a face.
    #[serde(default)]
    pub material: Option<String>,
    /// Box [[min x, y, z], [max x, y, z]] that must contain the element's
    /// centre, in world space unless space is "local".
    #[serde(default)]
    pub bounds: Option<[[f64; 3]; 2]>,
    /// world (default) or local: the space of bounds.
    #[serde(default)]
    pub space: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MeshEditArgs {
    /// Mesh objects: names or globs. For set_geometry: the one object to
    /// create or whose geometry to replace (a name, not a glob).
    #[serde(default)]
    pub objects: Vec<String>,
    pub op: MeshEditOp,
    #[serde(default)]
    pub distance: Option<f64>,
    #[serde(default)]
    pub ratio: Option<f64>,
    #[serde(default)]
    pub target_tris: Option<usize>,
    #[serde(default)]
    pub levels: Option<u32>,
    #[serde(default)]
    pub voxel_size: Option<f64>,
    /// Degrees.
    #[serde(default)]
    pub angle: Option<f64>,
    /// For boolean: the cutter object. It is deleted afterwards unless
    /// keep_other is set, or a target did not change, changed the wrong way
    /// or could not be judged.
    #[serde(default)]
    pub other: Option<String>,
    #[serde(default)]
    pub keep_other: bool,
    #[serde(default)]
    pub mode: Option<String>,
    /// Act only on part of each mesh. Default: the whole mesh.
    #[serde(default)]
    pub select: Option<MeshSelect>,
    /// For extrude: offset in object space instead of along the normal.
    #[serde(default)]
    pub delta: Option<[f64; 3]>,
    /// For inset: how far the inset faces are raised (negative lowers them).
    #[serde(default)]
    pub depth: Option<f64>,
    /// For extrude and inset: treat each face on its own.
    #[serde(default)]
    pub individual: bool,
    /// For bevel: number of segments (default 1).
    #[serde(default)]
    pub segments: Option<u32>,
    /// For bevel: profile shape, 0-1 (default 0.5, round).
    #[serde(default)]
    pub profile: Option<f64>,
    /// For set_face_material: material name. For set_geometry: a material to
    /// assign (must exist).
    #[serde(default)]
    pub material: Option<String>,
    /// For triangulate, dissolve, quads, decimate and shade_auto: keep the
    /// mesh's custom split normals as they were.
    #[serde(default)]
    pub preserve_normals: bool,
    /// For boolean: add the modifier without applying it (the cutter is kept,
    /// shown as wire and hidden from renders).
    #[serde(default)]
    pub keep_modifier: bool,
    /// For boolean: EXACT (default), FAST or MANIFOLD (EXACT is used instead
    /// when only one of target and cutter is mirrored).
    #[serde(default)]
    pub solver: Option<String>,
    /// For set_geometry: vertex positions in object space: [[x, y, z], ...].
    #[serde(default)]
    pub verts: Vec<[f32; 3]>,
    /// For set_geometry: faces as lists of vertex indices, counter-clockwise
    /// seen from outside.
    #[serde(default)]
    pub faces: Vec<Vec<u32>>,
    /// For set_geometry: loose edges as vertex index pairs. Face edges are derived.
    #[serde(default)]
    pub edges: Vec<[u32; 2]>,
    /// For set_geometry: one [u, v] per face corner, in face order.
    #[serde(default)]
    pub uvs: Vec<[f32; 2]>,
    /// For set_geometry: shade smooth instead of flat.
    #[serde(default)]
    pub smooth: bool,
    /// For set_geometry: collection for a new object (default: the scene's).
    #[serde(default)]
    pub collection: Option<String>,
    /// For set_geometry: location of a new object.
    #[serde(default)]
    pub location: Option<[f32; 3]>,
}

impl MeshEditArgs {
    pub fn to_set_geometry(&self) -> MeshSetArgs {
        MeshSetArgs {
            object: self.objects.first().cloned().unwrap_or_default(),
            verts: self.verts.clone(),
            faces: self.faces.clone(),
            edges: self.edges.clone(),
            uvs: self.uvs.clone(),
            smooth: self.smooth,
            collection: self.collection.clone(),
            material: self.material.clone(),
            location: self.location,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum UvMethod {
    /// Automatic islands split by angle: good default for hard-surface models.
    #[default]
    Smart,
    /// Unwrap along the edges marked as seams (angle based).
    Unwrap,
    Cube,
    Cylinder,
    Sphere,
    /// Every face gets its own space: for lightmaps and baking.
    Lightmap,
    /// Keep the islands, only repack them into 0-1.
    Pack,
    /// Flat projection along `axis`; with `physical_scale` one UV tile
    /// covers that many metres, else the result fits 0-1.
    Planar,
    /// Scale, rotate and offset the existing UVs without unwrapping again.
    Transform,
    /// Copy the UV layout from the `source` object onto the objects
    /// (nearest face, interpolated).
    Transfer,
    /// Read-only report: UV layers, coverage, degenerate faces, islands
    /// outside 0-1, custom normals, texel density and, given `direction`,
    /// island angles from +U.
    Audit,
    /// Rotate islands (selected faces', else all) so `direction` (a vector:
    /// up to 180 degrees of turn) or `edge` runs along +U.
    Align,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct UvArgs {
    /// Mesh objects: names or globs.
    pub objects: Vec<String>,
    #[serde(default)]
    pub method: UvMethod,
    /// For smart: faces meeting at more than this many degrees are split
    /// (default 66).
    #[serde(default)]
    pub angle_limit: Option<f64>,
    /// Space between islands as a fraction of the UV square (default 0.01).
    #[serde(default)]
    pub margin: Option<f64>,
    /// UV layer to write, created if missing. Default: the active layer.
    #[serde(default)]
    pub layer: Option<String>,
    /// For planar: x, y, z, auto (default: the axis the faces mostly face)
    /// or normal (perpendicular to the average face normal).
    #[serde(default)]
    pub axis: Option<String>,
    /// For planar: metres covered by one UV tile [u, v], so textures keep a
    /// real-world size across objects.
    #[serde(default)]
    pub physical_scale: Option<[f64; 2]>,
    /// For transform: scale [u, v] about `pivot`.
    #[serde(default)]
    pub scale: Option<[f64; 2]>,
    /// For transform: offset [u, v] added after scaling and rotation.
    #[serde(default)]
    pub offset: Option<[f64; 2]>,
    /// For transform: rotation in degrees (counter-clockwise) about `pivot`.
    #[serde(default)]
    pub rotation: Option<f64>,
    /// For transform: centre of scale and rotation (default [0.5, 0.5]).
    #[serde(default)]
    pub pivot: Option<[f64; 2]>,
    /// For transfer: the object whose UVs are copied.
    #[serde(default)]
    pub source: Option<String>,
    /// For align and audit: world direction [x, y, z] along +U.
    #[serde(default)]
    pub direction: Option<[f64; 3]>,
    /// For align and audit: direction as an edge [v0, v1] of one mesh.
    #[serde(default)]
    pub edge: Option<[usize; 2]>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BakeArgs {
    /// The object that receives the texture. It needs UVs (see the uv tool).
    pub object: String,
    /// High-poly objects to bake from onto `object`. Empty bakes the
    /// object's own surface.
    #[serde(default)]
    pub from: Vec<String>,
    /// normal, ao, diffuse, roughness, emit, combined, shadow, glossy,
    /// transmission, position, uv, environment. Default normal with `from`,
    /// else diffuse. diffuse (also base_color, color, albedo) bakes the
    /// diffuse colour contribution without light or shadow, not the raw Base
    /// Color: a non-metallic, non-transmissive Principled surface at default
    /// settings bakes a few percent darker than its Base Color, Metallic
    /// scales it down, and Metallic 1 or Transmission Weight 1 bakes black.
    /// combined includes the lighting.
    #[serde(default)]
    pub kind: Option<String>,
    /// Texture size in pixels (default 1024).
    #[serde(default)]
    pub size: Option<u32>,
    /// Cycles samples (default 16; use more for ao and combined).
    #[serde(default)]
    pub samples: Option<u32>,
    /// Pixels the bake bleeds past island borders (default 16).
    #[serde(default)]
    pub margin: Option<u32>,
    /// For `from`: how far outward rays start from the low-poly surface
    /// (default 2% of the object size).
    #[serde(default)]
    pub extrusion: Option<f64>,
    /// File to save the image to (png, jpg, exr, tga). Default: kept packed
    /// in the .blend.
    #[serde(default)]
    pub output: Option<String>,
    /// Image name. Default: "<object>_<kind>".
    #[serde(default)]
    pub image: Option<String>,
    /// Wire the result into the object's material (normal map or base
    /// colour) when the kind allows it. Default: true when baking from other
    /// objects, false for a bake of the object itself.
    #[serde(default)]
    pub connect: Option<bool>,
    /// Longer side of the image returned to you (default 768, 0 = none).
    #[serde(default)]
    pub preview_size: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum AnimateAction {
    /// Animation channels of the target with their keyframes.
    #[default]
    Get,
    /// Insert keyframes.
    Key,
    /// Remove the keyframes of `path`, or all animation of the target.
    Clear,
    /// Set the frame range, frame rate and current frame of the scene.
    Range,
    /// Key a camera path and set the frame range to it (120 frames from
    /// frame_start, 48 per viewpoint move, or to frame_end). camera (default
    /// PathCamera, created) becomes the scene camera, its earlier path
    /// replaced. mode orbit (default): around targets (radius, height,
    /// degrees swept: 360, whole turns loop; start_angle from +X, default
    /// -90); viewpoints: through saved ones at key_frames; curve: along
    /// curve, looking at targets. ease: linear for whole turns, else
    /// ease_in_out.
    #[serde(rename = "camera_path")]
    CameraPath,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum CameraPathMode {
    #[default]
    Orbit,
    Viewpoints,
    Curve,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PathEase {
    // Constant speed.
    #[default]
    Linear,
    // Starts slowly.
    EaseIn,
    // Ends slowly.
    EaseOut,
    // Starts and ends slowly.
    EaseInOut,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct KeyDef {
    /// Property path on the target: location, rotation_euler, scale,
    /// hide_render, data.energy, modifiers["Wave"].height, ...
    pub path: String,
    pub frame: f64,
    /// Value to set before keying: a number or an array. Omit to key the
    /// current value.
    #[serde(default)]
    pub value: Option<Value>,
    /// Array element to key (0 = X). Default: all.
    #[serde(default)]
    pub index: Option<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AnimateArgs {
    #[serde(default)]
    pub action: AnimateAction,
    /// The animated datablock, addressed like inspect ("object:Cube",
    /// "material:Glow", "scene"). Not needed for range.
    #[serde(default)]
    pub target: Option<String>,
    /// For key.
    #[serde(default)]
    pub keys: Vec<KeyDef>,
    /// For key: BEZIER, LINEAR or CONSTANT for the new keyframes.
    #[serde(default)]
    pub interpolation: Option<String>,
    /// For clear: the property path whose keyframes are removed.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub frame_start: Option<i32>,
    #[serde(default)]
    pub frame_end: Option<i32>,
    #[serde(default)]
    pub fps: Option<f64>,
    /// For range: the frame to go to.
    #[serde(default)]
    pub frame: Option<i32>,
    #[serde(default)]
    pub mode: Option<CameraPathMode>,
    #[serde(default)]
    pub camera: Option<String>,
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub radius: Option<f64>,
    #[serde(default)]
    pub height: Option<f64>,
    #[serde(default)]
    pub degrees: Option<f64>,
    #[serde(default)]
    pub start_angle: Option<f64>,
    #[serde(default)]
    pub frames: Option<u32>,
    #[serde(default)]
    pub ease: Option<PathEase>,
    #[serde(default)]
    pub viewpoints: Vec<String>,
    #[serde(default)]
    pub key_frames: Vec<i32>,
    #[serde(default)]
    pub curve: Option<String>,
    #[serde(default)]
    pub lens: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct StageArgs {
    /// Objects the camera and lights are fitted to. Default: everything visible.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Place a perspective camera framing the targets and make it the scene
    /// camera: iso, iso_back, front, back, left, right, top, or [x, y, z]
    /// as the direction from the subject to the camera.
    #[serde(default)]
    pub camera: Option<Value>,
    /// Focal length in mm (default 50).
    #[serde(default)]
    pub lens: Option<f64>,
    /// Keep vertical lines strictly vertical (architectural 2-point perspective):
    /// levels the camera pitch to horizontal and shifts lens shift_y to keep
    /// the framed subject centered.
    #[serde(default)]
    pub two_point: bool,
    /// Camera clipping range [clip_start, clip_end] in scene units.
    #[serde(default)]
    pub clip: Option<[f64; 2]>,
    /// Camera lens shift [shift_x, shift_y]. Overrides the shift_y computed by
    /// two_point when both are given.
    #[serde(default)]
    pub shift: Option<[f64; 2]>,
    /// Depth-of-field focus distance in scene units (enables DOF on the camera).
    #[serde(default)]
    pub dof_distance: Option<f64>,
    /// Depth-of-field aperture f-stop (enables DOF on the camera; lower = shallower focus).
    #[serde(default)]
    pub dof_fstop: Option<f64>,
    /// studio (three soft area lights), sun (sun plus sky colour), or none
    /// (remove the stage lights).
    #[serde(default)]
    pub lighting: Option<String>,
    /// World background colour [r, g, b]. Mutually exclusive with `hdri`.
    #[serde(default)]
    pub world: Option<Vec<f64>>,
    #[serde(default)]
    pub world_strength: Option<f64>,
    /// Local HDRI/environment image path (.hdr, .exr, .png, ...) or existing
    /// image datablock name for World lighting. Mutually exclusive with `world`.
    #[serde(default)]
    pub hdri: Option<String>,
    /// World HDRI Z rotation in degrees. Works with `hdri` or on an existing
    /// HDRI world that has a Mapping node.
    #[serde(default)]
    pub hdri_rotation: Option<f64>,
    /// plane (a large floor under the targets), shadow_catcher (invisible
    /// floor that only shows shadows, with a transparent background), or none.
    #[serde(default)]
    pub ground: Option<String>,
    /// CYCLES, BLENDER_EEVEE or BLENDER_WORKBENCH.
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub samples: Option<u32>,
    /// [width, height] in pixels.
    #[serde(default)]
    pub resolution: Option<[u32; 2]>,
    /// Colour-management view transform (e.g. AgX, Filmic, Standard, Khronos PBR Neutral).
    #[serde(default)]
    pub view_transform: Option<String>,
    /// Colour-management exposure in EV stops.
    #[serde(default)]
    pub exposure: Option<f64>,
    /// Colour-management look (e.g. "None", "AgX - Medium High Contrast", "AgX - Punchy").
    #[serde(default)]
    pub look: Option<String>,
    /// Saved viewpoints, stored in the .blend: save (the scene camera's
    /// pose, lens, shift, clipping, depth of field, resolution and colour
    /// management), load (restore all of it), list, or delete. Runs after
    /// any staging given in the same call.
    #[serde(default)]
    pub viewpoint_action: Option<String>,
    /// Name of the viewpoint to save, load or delete.
    #[serde(default)]
    pub viewpoint: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum MeasureAction {
    /// World-space bounding box of each object and of all together.
    #[default]
    Bounds,
    /// Between the first two objects: origins, gap per axis, closest surface points.
    Distance,
    /// Cast a ray from origin along direction and report the first hit (including material).
    Raycast,
    /// Pairs of mesh objects whose surfaces intersect.
    Overlaps,
    /// Connected mesh components (islands) with face counts and world-space bounds.
    Islands,
    /// Closest surface point, normal and distance from each world-space point in `points`.
    Nearest,
    /// Cast ray(s) from the camera through normalized [x, y] image coordinates (0..1, top-left origin).
    CameraPick,
    /// A regular grid of rays over the bounds of objects (or bounds) along
    /// direction: hit count, height range and the sampled points.
    #[serde(rename = "surface_sample", alias = "surfacesample")]
    SurfaceSample,
    /// Cut meshes with the plane through origin whose normal is direction:
    /// segments, perimeter and the extent of the cut.
    Section,
    /// Audit how objects sit on ground: gap to the surface below, tilt from
    /// upright, overlap with exclude objects.
    Placement,
    /// Validate meshes or the whole scene (profile) and report concrete
    /// problems with counts: non-manifold and boundary edges, flipped normals,
    /// zero-area faces, duplicate and loose vertices, n-gons, UVs, scale and
    /// the budget of the destination. Reports only; mesh_edit does the fixing.
    Check,
}

/// One ray of a batch raycast.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RaySpec {
    /// World-space start of the ray.
    pub origin: [f64; 3],
    /// Default: the direction argument, or straight down.
    #[serde(default)]
    pub direction: Option<[f64; 3]>,
    /// Default: the max_distance argument, or unlimited.
    #[serde(default)]
    pub max_distance: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MeasureArgs {
    #[serde(default)]
    pub action: MeasureAction,
    /// Names or globs. Default for bounds and overlaps: all visible objects;
    /// for check: all visible meshes (rig: every object in the scene).
    #[serde(default)]
    pub objects: Vec<String>,
    /// For raycast, world space.
    #[serde(default)]
    pub origin: Option<[f64; 3]>,
    /// For raycast and surface_sample: the ray direction, default straight
    /// down. For section: the normal of the cutting plane, default +Z.
    #[serde(default)]
    pub direction: Option<[f64; 3]>,
    /// Optional distance limit for raycast, nearest, and camera_pick.
    #[serde(default)]
    pub max_distance: Option<f64>,
    /// For nearest: world-space points [[x, y, z], ...].
    #[serde(default)]
    pub points: Vec<[f64; 3]>,
    /// For camera_pick: normalized image coordinates [[x, y], ...] in 0..1 (top-left origin).
    #[serde(default)]
    pub pixels: Vec<[f64; 2]>,
    /// For camera_pick: camera object name (default: active scene camera).
    #[serde(default)]
    pub camera: Option<String>,
    /// For raycast: many rays cast in one call, each reported. With objects
    /// given, raycast and surface_sample only hit those objects.
    #[serde(default)]
    pub rays: Vec<RaySpec>,
    /// For surface_sample: the box [[min x, y, z], [max x, y, z]] to sample
    /// instead of the bounds of objects.
    #[serde(default)]
    pub bounds: Option<[[f64; 3]; 2]>,
    /// For surface_sample: grid step in metres (default: about 20 samples
    /// across; widened so the grid stays within 2500 samples).
    #[serde(default)]
    pub spacing: Option<f64>,
    /// For placement: the surfaces objects should stand on.
    #[serde(default)]
    pub ground: Vec<String>,
    /// For placement: objects nothing should stand on or cross (roads, walls).
    #[serde(default)]
    pub exclude: Vec<String>,
    /// For placement: largest tilt from upright in degrees (default 1).
    #[serde(default)]
    pub max_tilt_deg: Option<f64>,
    /// For placement: largest ground gap or sink in metres (default 0.01).
    #[serde(default)]
    pub tolerance: Option<f64>,
    /// For check: what the result is for (general, game, print, scene, heavy, rig).
    #[serde(default)]
    pub profile: CheckProfile,
    /// For check: check the mesh as exported, with modifiers applied
    /// (default true; rig: false).
    #[serde(default)]
    pub evaluated: Option<bool>,
    /// For check: triangle budget per object, overriding the profile's (heavy: 100000).
    #[serde(default)]
    pub max_tris: Option<usize>,
    /// For check heavy and rig: list length (default 20).
    #[serde(default)]
    pub top: Option<usize>,
    /// For check heavy: report render subdivision above this (default 2).
    #[serde(default)]
    pub max_subdiv: Option<u32>,
    /// For check rig: most bones that may move one vertex (default 4;
    /// Unreal's default limit is 8).
    #[serde(default)]
    pub max_influences: Option<usize>,
    /// For bounds: most objects listed (default 200; a long reply also
    /// stops near 100 KB).
    #[serde(default)]
    pub limit: Option<usize>,
    /// For bounds: objects to skip, for paging.
    #[serde(default)]
    pub offset: usize,
}

impl MeasureArgs {
    pub fn to_check(&self) -> CheckArgs {
        CheckArgs {
            objects: self.objects.clone(),
            profile: self.profile,
            evaluated: self.evaluated,
            max_tris: self.max_tris,
            top: self.top,
            max_subdiv: self.max_subdiv,
            max_influences: self.max_influences,
        }
    }
}

/// Tools that can be steps of a batch.
pub const BATCH_OPS: &[&str] = &[
    "object",
    "set",
    "modifier",
    "material",
    "mesh_edit",
    "nodes",
    "uv",
    "animate",
    "stage",
    "scene",
    "inspect",
    "measure",
    "file",
    "exec",
    "render",
];

/// Names of tools that were merged into others: the tool that took them over
/// and the argument that tells them apart, so plans written for the old names
/// still run.
const RENAMED_STEPS: &[(&str, &str, &str, &str)] = &[
    ("docs", "inspect", "action", "docs"),
    ("mesh_get", "inspect", "action", "mesh"),
    ("check", "measure", "action", "check"),
    ("export", "file", "action", "export"),
    ("import", "file", "action", "import"),
    ("mesh_set", "mesh_edit", "op", "set_geometry"),
];

/// Most steps one batch may hold.
pub const MAX_BATCH_STEPS: usize = 200;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BatchStep {
    /// The tool this step calls: object, set, modifier, material, mesh_edit,
    /// nodes, uv, animate, stage, scene, inspect, measure, file, exec, or
    /// render with action settings or configure.
    pub op: String,
    /// The arguments of that tool, exactly as it takes them on its own.
    #[serde(default)]
    pub args: Map<String, Value>,
    /// Optional label echoed back in this step's result.
    #[serde(default)]
    pub id: Option<String>,
}

impl BatchStep {
    /// The typed operation this step stands for, or why it cannot run.
    pub fn to_op(&self) -> Result<Op, String> {
        fn parse<T: serde::de::DeserializeOwned>(args: &Map<String, Value>) -> Result<T, String> {
            serde_json::from_value(Value::Object(args.clone()))
                .map_err(|e| format!("bad arguments: {e}"))
        }
        // Plans written for a tool that has since been merged into another.
        if let Some((_, tool, key, value)) = RENAMED_STEPS.iter().find(|r| r.0 == self.op) {
            let mut args = self.args.clone();
            if *key == "op"
                && let Some(Value::String(name)) = args.remove("object")
            {
                args.insert("objects".into(), Value::Array(vec![Value::String(name)]));
            }
            args.entry(key.to_string())
                .or_insert_with(|| Value::String(value.to_string()));
            return BatchStep {
                op: tool.to_string(),
                args,
                id: self.id.clone(),
            }
            .to_op();
        }
        let a = &self.args;
        Ok(match self.op.as_str() {
            "object" => Op::Object(parse(a)?),
            "set" => Op::Set(parse(a)?),
            "modifier" => Op::Modifier(parse(a)?),
            "material" => {
                let args: MaterialArgs = parse(a)?;
                if args.action == MaterialAction::TextureSet {
                    return Err(
                        "material action=texture_set runs in the server, not in a batch; call it on its own"
                            .into(),
                    );
                }
                Op::Material(args)
            }
            "mesh_edit" => Op::MeshEdit(parse(a)?),
            "nodes" => Op::Nodes(parse(a)?),
            "uv" => Op::Uv(parse(a)?),
            "animate" => Op::Animate(parse(a)?),
            "stage" => Op::Stage(parse(a)?),
            "scene" => Op::Scene(parse(a)?),
            "inspect" => Op::Inspect(parse(a)?),
            "measure" => Op::Measure(parse(a)?),
            "file" => Op::File(parse(a)?),
            "exec" => Op::Exec(parse(a)?),
            "render" => {
                let args: RenderArgs = parse(a)?;
                if !matches!(
                    args.action,
                    RenderAction::Settings | RenderAction::Configure
                ) {
                    return Err(
                        "only render action=settings and action=configure can run in a batch"
                            .into(),
                    );
                }
                Op::Render(args)
            }
            "batch" => return Err("a batch cannot contain another batch".into()),
            other => {
                return Err(format!(
                    "'{other}' cannot run in a batch. Steps can be: {}",
                    BATCH_OPS.join(", ")
                ));
            }
        })
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BatchArgs {
    /// The calls to make, in order (1 to 200).
    pub steps: Vec<BatchStep>,
    /// The scene revision the batch was planned against, as scene and file
    /// info report it. If the scene has changed since, nothing runs.
    #[serde(default)]
    pub expected_revision: Option<u64>,
    /// All or nothing (default true): the steps form one undo step, and if
    /// one fails every change is rolled back, or the error says it was not.
    /// With false each step is its own undo step and a failed step does not
    /// stop the ones after it. Files written by export or file save are not
    /// undone either way.
    #[serde(default = "yes")]
    pub atomic: bool,
    /// Only check that every step names a supported tool with valid
    /// arguments and is allowed; nothing runs.
    #[serde(default)]
    pub dry_run: bool,
    /// Name of the undo step.
    #[serde(default)]
    pub label: Option<String>,
}

impl Default for BatchArgs {
    fn default() -> Self {
        Self {
            steps: Vec::new(),
            expected_revision: None,
            atomic: true,
            dry_run: false,
            label: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn step(op: &str, args: Value) -> BatchStep {
        BatchStep {
            op: op.into(),
            args: args.as_object().cloned().unwrap_or_default(),
            id: None,
        }
    }

    #[test]
    fn batch_defaults_to_atomic() {
        let a: BatchArgs = serde_json::from_value(json!({"steps": []})).unwrap();
        assert!(a.atomic && !a.dry_run && a.expected_revision.is_none());
        assert!(BatchArgs::default().atomic);
    }

    #[test]
    fn batch_steps_parse_into_typed_ops() {
        let op = step("object", json!({"action": "create", "kind": "cube"}))
            .to_op()
            .unwrap();
        assert!(matches!(op, Op::Object(ref a) if a.kind.as_deref() == Some("cube")));
        assert!(op.mutates());
        let read = step("scene", json!({})).to_op().unwrap();
        assert!(!read.mutates());

        let bad = step("object", json!({"action": "explode"})).to_op();
        assert!(bad.unwrap_err().contains("bad arguments"));
        let missing = step("set", json!({"target": "scene"})).to_op();
        assert!(missing.unwrap_err().contains("values"));
        assert!(
            step("batch", json!({}))
                .to_op()
                .unwrap_err()
                .contains("another batch")
        );
        assert!(
            step("look", json!({}))
                .to_op()
                .unwrap_err()
                .contains("Steps can be")
        );
    }

    #[test]
    fn batch_mutates_only_when_a_step_does() {
        let mut a = BatchArgs {
            steps: vec![
                step("scene", json!({})),
                step("inspect", json!({"target": "scene"})),
            ],
            ..Default::default()
        };
        assert!(!Op::Batch(a.clone()).mutates());
        a.steps.push(step(
            "object",
            json!({"action": "delete", "objects": ["X"]}),
        ));
        assert!(Op::Batch(a.clone()).mutates());
        a.dry_run = true;
        assert!(!Op::Batch(a.clone()).mutates());
        a.dry_run = false;
        a.steps = vec![step("nope", json!({}))];
        assert!(Op::Batch(a).mutates());
    }

    #[test]
    fn texture_listing_and_uv_audit_are_read_only() {
        let material = |v: Value| Op::Material(serde_json::from_value(v).unwrap());
        assert!(!material(serde_json::json!({"action": "list"})).mutates());
        assert!(!material(serde_json::json!({"action": "textures"})).mutates());
        assert!(!material(serde_json::json!({"action": "textures", "mode": "list"})).mutates());
        assert!(material(serde_json::json!({"action": "textures", "mode": "pack"})).mutates());
        assert!(material(serde_json::json!({"action": "replace"})).mutates());
        assert!(material(serde_json::json!({"name": "M"})).mutates());
        let uv = |v: Value| Op::Uv(serde_json::from_value(v).unwrap());
        assert!(!uv(serde_json::json!({"objects": ["A"], "method": "audit"})).mutates());
        assert!(uv(serde_json::json!({"objects": ["A"], "method": "transform"})).mutates());
        assert!(uv(serde_json::json!({"objects": ["A"]})).mutates());
    }

    fn scene(action: Option<&str>) -> Op {
        Op::Scene(SceneArgs {
            view_layer_action: action.map(String::from),
            ..Default::default()
        })
    }

    fn stage(action: Option<&str>) -> Op {
        Op::Stage(StageArgs {
            viewpoint_action: action.map(String::from),
            ..Default::default()
        })
    }

    #[test]
    fn only_listing_sub_actions_are_read_only() {
        assert!(!scene(None).mutates());
        assert!(!scene(Some("list")).mutates());
        assert!(!scene(Some(" LIST ")).mutates());
        for action in ["create", "activate", "set", "delete", "bogus"] {
            assert!(scene(Some(action)).mutates(), "{action}");
        }
        assert!(stage(None).mutates());
        assert!(!stage(Some("list")).mutates());
        for action in ["save", "load", "delete", "bogus"] {
            assert!(stage(Some(action)).mutates(), "{action}");
        }
        let file = |action| {
            Op::File(FileArgs {
                action,
                ..Default::default()
            })
        };
        assert!(!file(FileAction::Validate).mutates());
        assert!(!file(FileAction::Info).mutates());
        assert!(file(FileAction::SaveCopy).mutates());
    }

    #[test]
    fn repair_dry_run_and_manifest_without_path_are_read_only() {
        let material = |v: Value| Op::Material(serde_json::from_value(v).unwrap());
        assert!(!material(json!({"action": "repair", "dry_run": true})).mutates());
        assert!(material(json!({"action": "repair"})).mutates());
        assert!(!material(json!({"action": "manifest"})).mutates());
        assert!(material(json!({"action": "manifest", "path": "/tmp/m.json"})).mutates());
        assert!(
            !material(
                json!({"action": "list", "detail": true, "emissive": true, "offset": 5, "limit": 2})
            )
            .mutates()
        );
        assert!(
            material(json!({"action": "textures", "mode": "replace", "path": "/x.png"})).mutates()
        );
        assert!(material(json!({"action": "textures", "mode": "reload"})).mutates());
        let uv = |v: Value| Op::Uv(serde_json::from_value(v).unwrap());
        assert!(uv(json!({"objects": ["A"], "method": "align", "direction": [1, 0, 0]})).mutates());
        assert!(
            !uv(json!({"objects": ["A"], "method": "audit", "direction": [1, 0, 0]})).mutates()
        );
        let step = step("material", json!({"action": "repair", "dry_run": true}));
        assert!(!step.to_op().unwrap().mutates());
    }

    #[test]
    fn inventory_arguments_are_optional() {
        let m: MaterialArgs = serde_json::from_str("{}").unwrap();
        assert!(m.offset.is_none() && m.limit.is_none() && !m.detail && !m.emissive);
        assert!(!m.dry_run && m.path.is_none() && m.temperature.is_none() && !m.discard_changes);
        let u: UvArgs = serde_json::from_str(r#"{"objects": []}"#).unwrap();
        assert!(u.direction.is_none() && u.edge.is_none());
        let o: ObjectArgs = serde_json::from_str(r#"{"action": "create"}"#).unwrap();
        assert!(o.temperature.is_none());
    }

    #[test]
    fn new_arguments_are_optional() {
        let a: SceneArgs = serde_json::from_str("{}").unwrap();
        assert!(a.view_layer_action.is_none() && a.collection_flags.is_empty());
        let s: StageArgs = serde_json::from_str("{}").unwrap();
        assert!(s.viewpoint_action.is_none() && s.viewpoint.is_none());
        let f: FileArgs = serde_json::from_str(r#"{"action": "validate"}"#).unwrap();
        assert_eq!(f.action, FileAction::Validate);
        assert!(!f.atomic && !f.cold_reopen && !f.empty);
    }

    #[test]
    fn exec_counts_as_mutating_whatever_its_read_only_flag() {
        // The flag is the caller's own and only skips the undo step.
        for read_only in [false, true] {
            let op = Op::Exec(ExecArgs {
                code: "1".into(),
                read_only,
                ..Default::default()
            });
            assert!(op.mutates(), "read_only={read_only}");
        }
    }

    #[test]
    fn render_settings_read_and_configure_writes() {
        let render =
            |action: &str| Op::Render(serde_json::from_value(json!({"action": action})).unwrap());
        assert!(!render("settings").mutates());
        assert!(!render("status").mutates());
        assert!(render("configure").mutates());
        assert!(render("run").mutates());
        // post writes files, and only the server runs it.
        assert!(render("post").mutates());
        let ok = |args: Value| step("render", args).to_op().is_ok();
        assert!(ok(json!({"action": "configure", "samples": 8})));
        assert!(ok(json!({"action": "settings"})));
        assert!(!ok(json!({"action": "run"})));
        assert!(!ok(
            json!({"action": "post", "files": ["a.exr"], "denoise": true})
        ));
        assert!(!ok(json!({})));
    }

    #[test]
    fn new_actions_parse_and_say_whether_they_change_anything() {
        let object = |v: Value| Op::Object(Box::new(serde_json::from_value(v).unwrap()));
        assert!(!object(json!({"action": "swap_prototype", "dry_run": true})).mutates());
        assert!(object(json!({"action": "swap_prototype", "prototype": "B"})).mutates());
        assert!(object(json!({"action": "cloth", "preset": "silk", "frames": [1, 20]})).mutates());
        // dry_run belongs to delete, swap_prototype and transfer_weights; other actions ignore it.
        assert!(!object(json!({"action": "delete", "dry_run": true})).mutates());
        assert!(object(json!({"action": "join", "dry_run": true})).mutates());

        let render = |v: Value| Op::Render(serde_json::from_value(v).unwrap());
        assert!(!render(json!({"action": "buffer"})).mutates());
        assert!(render(json!({"action": "buffer", "output": "/tmp/x"})).mutates());
        assert!(step("render", json!({"action": "buffer"})).to_op().is_err());

        let file: FileArgs = serde_json::from_value(json!({
            "action": "merge",
            "sources": [{"path": "a.blend", "collections": ["Set*"], "mode": "link"}],
            "on_conflict": "skip", "save_as": "out.blend"}))
        .unwrap();
        assert_eq!(file.action, FileAction::Merge);
        assert_eq!(file.sources[0].collections, vec!["Set*"]);
        assert!(Op::File(file).mutates());

        let m: MaterialArgs = serde_json::from_value(json!({
            "action": "texture_set", "mode": "pack",
            "channels": {"r": "ao.png", "g": {"path": "r.png", "invert": true}, "b": 0}}))
        .unwrap();
        assert_eq!(m.action, MaterialAction::TextureSet);
        assert!(Op::Material(m).mutates());
        let err = step(
            "material",
            json!({"action": "texture_set", "mode": "invert"}),
        )
        .to_op()
        .unwrap_err();
        assert!(err.contains("runs in the server"), "{err}");
        assert!(step("material", json!({"action": "list"})).to_op().is_ok());

        let lib = |action, catalog: Option<&str>| {
            Op::Library(LibraryArgs {
                action,
                catalog: catalog.map(String::from),
                ..Default::default()
            })
        };
        assert!(!lib(LibraryAction::InspectFile, None).mutates());
        assert!(!lib(LibraryAction::Catalogs, None).mutates());
        assert!(lib(LibraryAction::Catalogs, Some("A/B")).mutates());
        for action in [
            LibraryAction::Mark,
            LibraryAction::Unmark,
            LibraryAction::ImportAsset,
        ] {
            assert!(lib(action, None).mutates(), "{action:?}");
        }
        assert_eq!(lib(LibraryAction::Mark, None).name(), "library");
    }

    #[test]
    fn post_arguments_parse_with_nested_effects() {
        let a: RenderArgs = serde_json::from_value(json!({
            "action": "post",
            "files": ["renders/*.exr"],
            "denoise": true,
            "exposures": [-1, 0, 1],
            "effects": {"glare": "fog_glow", "vignette": 0.3},
            "sheet": true
        }))
        .unwrap();
        assert_eq!(a.action, RenderAction::Post);
        assert_eq!(a.files.as_deref(), Some(&["renders/*.exr".to_string()][..]));
        assert_eq!(a.exposures, [-1.0, 0.0, 1.0]);
        let fx = a.effects.unwrap();
        assert_eq!(fx.glare.as_deref(), Some("fog_glow"));
        assert_eq!(fx.vignette, Some(0.3));
        assert!(fx.sharpen.is_none() && a.sheet);
        let plain: RenderArgs = serde_json::from_value(json!({})).unwrap();
        assert!(!plain.sheet && plain.effects.is_none());
    }

    #[test]
    fn old_step_names_still_run_as_the_merged_tools() {
        let op = |name: &str, args: Value| step(name, args).to_op().unwrap();
        let Op::Measure(m) = op("check", json!({"profile": "print", "objects": ["A"]})) else {
            panic!("check is a measure action now");
        };
        assert_eq!(m.action, MeasureAction::Check);
        assert_eq!(m.to_check().profile, CheckProfile::Print);
        assert!(!Op::Measure(m).mutates());
        let Op::Measure(m) = op("check", json!({"profile": "rig", "max_influences": 8})) else {
            panic!("check is a measure action now");
        };
        let c = m.to_check();
        assert_eq!((c.profile, c.max_influences), (CheckProfile::Rig, Some(8)));
        // Left out, the profile picks the mesh it reads.
        assert_eq!(c.evaluated, None);
        assert!(!Op::Measure(m).mutates());

        let Op::MeshEdit(e) = op("mesh_set", json!({"object": "Quad", "verts": [[0, 0, 0]]}))
        else {
            panic!("mesh_set is a mesh_edit op now");
        };
        assert_eq!(e.op, MeshEditOp::SetGeometry);
        assert_eq!(e.to_set_geometry().object, "Quad");
        assert!(Op::MeshEdit(e).mutates());

        let Op::Inspect(i) = op("docs", json!({"query": "mesh.bevel"})) else {
            panic!("docs is an inspect action now");
        };
        assert_eq!(
            (i.action, i.to_docs().query.as_str()),
            (InspectAction::Docs, "mesh.bevel")
        );
        let Op::Inspect(i) = op("mesh_get", json!({"object": "Cube", "include": ["verts"]})) else {
            panic!("mesh_get is an inspect action now");
        };
        assert_eq!(i.action, InspectAction::Mesh);
        assert!(!Op::Inspect(i).mutates());

        let Op::File(f) = op("export", json!({"path": "a.glb", "preset": "unity"})) else {
            panic!("export is a file action now");
        };
        assert_eq!(f.action, FileAction::Export);
        assert_eq!(f.to_export().path, "a.glb");
        assert!(Op::File(f).mutates());
        let Op::File(f) = op("import", json!({"path": "a.blend", "link": true})) else {
            panic!("import is a file action now");
        };
        assert!(f.action == FileAction::Import && f.to_import().link);

        // The new names parse as they are, and an explicit action is kept.
        let Op::Inspect(i) = op("inspect", json!({"action": "docs", "query": "x"})) else {
            panic!()
        };
        assert_eq!(i.action, InspectAction::Docs);
        assert!(step("nope", json!({})).to_op().is_err());
    }

    #[test]
    fn review_and_camera_path_arguments_parse() {
        let l: LookArgs = serde_json::from_value(json!({
            "view": "viewpoints", "overlay": "/tmp/photo.jpg",
            "overlay_mode": "edges", "overlay_opacity": 0.7, "stats": true
        }))
        .unwrap();
        assert_eq!(l.view, LookView::Viewpoints);
        assert_eq!(l.overlay_mode, Some(OverlayMode::Edges));
        assert!(l.stats && l.pose.is_none() && l.section.is_none());
        let p: LookArgs =
            serde_json::from_value(json!({"pose": {"eye": [0, -5, 1.6], "target": [0, 0, 1]},
                   "section": {"point": [0, 0, 1], "normal": [0, 0, 1]}}))
            .unwrap();
        assert_eq!(p.pose.as_ref().unwrap().eye, [0.0, -5.0, 1.6]);
        assert!(p.pose.unwrap().lens.is_none());
        assert_eq!(p.section.unwrap().normal, [0.0, 0.0, 1.0]);
        for view in ["cameras", "pose", "section"] {
            let a: LookArgs = serde_json::from_value(json!({"view": view})).unwrap();
            assert!(!Op::Look(a).mutates(), "{view}");
        }

        let a: AnimateArgs = serde_json::from_value(json!({
            "action": "camera_path", "mode": "orbit", "frames": 48,
            "ease": "ease_in_out", "targets": ["Cube"]
        }))
        .unwrap();
        assert_eq!(a.action, AnimateAction::CameraPath);
        assert_eq!(a.mode, Some(CameraPathMode::Orbit));
        assert_eq!(a.ease, Some(PathEase::EaseInOut));
        assert_eq!(a.frames, Some(48));
        assert!(Op::Animate(a).mutates());
        let v: AnimateArgs = serde_json::from_value(
            json!({"action": "camera_path", "mode": "viewpoints", "viewpoints": ["A", "B"],
                   "key_frames": [1, 30]}),
        )
        .unwrap();
        assert_eq!(v.key_frames, vec![1, 30]);
        assert!(serde_json::from_value::<AnimateArgs>(json!({"action": "camerapath"})).is_err());

        let d: FileArgs =
            serde_json::from_value(json!({"action": "diff", "path": "/tmp/c.blend"})).unwrap();
        assert_eq!(d.action, FileAction::Diff);
        assert!(!Op::File(d).mutates(), "diff only reads");
        let step = BatchStep {
            op: "animate".into(),
            args: json!({"action": "camera_path", "mode": "curve", "curve": "Path"})
                .as_object()
                .cloned()
                .unwrap(),
            id: None,
        };
        assert!(step.to_op().unwrap().mutates());
    }

    #[test]
    fn old_render_arguments_still_parse_next_to_the_new_ones() {
        let old: RenderArgs = serde_json::from_value(serde_json::json!({
            "engine": "CYCLES", "samples": 1, "resolution": [96, 64],
            "camera": "Cam", "frame": 3, "output": "/tmp/x.png", "preview_size": 0
        }))
        .unwrap();
        assert_eq!(old.action, RenderAction::Run);
        assert!(old.passes.is_empty() && old.cameras.is_empty() && old.viewpoints.is_empty());
        assert!(old.exposures.is_empty() && !old.skip_existing);
        assert!(old.pass_format.is_none() && old.file_format.is_none() && old.region.is_none());
        let job: RenderArgs = serde_json::from_value(serde_json::json!({
            "action": "image", "job_id": "render-1-1", "crop": [0.0, 0.0, 0.5, 0.5]
        }))
        .unwrap();
        assert_eq!(job.action, RenderAction::Image);
        let new: RenderArgs = serde_json::from_value(serde_json::json!({
            "action": "start", "passes": ["z", "normal"], "pass_format": "png",
            "cameras": ["Cam*"], "viewpoints": ["front"], "skip_existing": true,
            "file_format": "exr", "color_depth": 32, "region": [0.1, 0.2, 0.6, 0.9],
            "crop_to_region": true, "denoise": false, "time_limit": 30.0, "device": "GPU",
            "exposures": [-1.0, 1.0], "index_passes": "auto", "light_groups": "per_light",
            "pass": "z"
        }))
        .unwrap();
        assert_eq!(new.color_depth, Some(32));
        assert_eq!(new.region, Some([0.1, 0.2, 0.6, 0.9]));
        let render = |action| {
            Op::Render(RenderArgs {
                action,
                ..Default::default()
            })
        };
        assert!(!render(RenderAction::Image).mutates());
        assert!(render(RenderAction::Run).mutates());
        assert!(render(RenderAction::Start).mutates());
    }
    #[test]
    fn bounds_pagination_is_optional_and_read_only() {
        let old: MeasureArgs =
            serde_json::from_value(serde_json::json!({"action": "bounds"})).unwrap();
        assert_eq!(old.limit, None);
        assert_eq!(old.offset, 0);
        let paged: MeasureArgs = serde_json::from_value(serde_json::json!({
            "action": "bounds", "limit": 17, "offset": 200
        }))
        .unwrap();
        assert_eq!(paged.limit, Some(17));
        assert_eq!(paged.offset, 200);
        assert!(!Op::Measure(paged).mutates());
    }
}
