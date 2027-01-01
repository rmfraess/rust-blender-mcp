//! Visual feedback: renders the scene from one or more viewpoints so the
//! model can check its own work. Works with or without a window.

use crate::error::{OpResult, invalid};
use crate::ops::look_sheets::{
    MAX_SHEET_VIEWS, apply_viewpoint, axes_matrix, camera_info, effective_view, overlay_photo,
    overlay_report, pose_lens, section_frame, viewpoint_colors,
};
use crate::ops::stage::{look_at, read_viewpoints};
use crate::px::{Obj, Px, Saved, bpy, num};
use crate::{ctx, kwargs, lookup, runtime};
use bmcp_proto::{Blob, LookArgs, LookView, Reply, Shading};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use std::ffi::CStr;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) type V3 = [f64; 3];
static SERIAL: AtomicU64 = AtomicU64::new(0);

pub(crate) fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
pub(crate) fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
pub(crate) fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
pub(crate) fn norm(a: V3) -> V3 {
    let l = dot(a, a).sqrt().max(1e-12);
    [a[0] / l, a[1] / l, a[2] / l]
}

/// Direction from the subject towards the camera for a named view.
pub(crate) fn angle_dir(name: &str) -> Option<V3> {
    Some(match name {
        "front" => [0.0, -1.0, 0.0],
        "back" => [0.0, 1.0, 0.0],
        "right" => [1.0, 0.0, 0.0],
        "left" => [-1.0, 0.0, 0.0],
        "top" => [0.0, 0.0, 1.0],
        "bottom" => [0.0, 0.0, -1.0],
        "iso" => norm([1.0, -1.0, 0.75]),
        "iso_back" => norm([-1.0, 1.0, 0.75]),
        _ => return None,
    })
}

pub struct Bounds {
    pub corners: Vec<V3>,
    pub min: V3,
    pub max: V3,
}

impl Bounds {
    pub fn center(&self) -> V3 {
        [
            (self.min[0] + self.max[0]) / 2.0,
            (self.min[1] + self.max[1]) / 2.0,
            (self.min[2] + self.max[2]) / 2.0,
        ]
    }
    pub fn size(&self) -> V3 {
        sub(self.max, self.min)
    }
}

/// World-space bounds of objects with modifiers applied.
pub fn bounds(py: Python<'_>, objects: &[Obj<'_>]) -> PyResult<Option<Bounds>> {
    let depsgraph = bpy(py)?
        .path("context")?
        .call_method0("evaluated_depsgraph_get")?;
    let mut corners = Vec::new();
    for o in objects {
        let ev = o.call_method1("evaluated_get", (&depsgraph,))?;
        let m: Vec<Vec<f64>> = ev.g("matrix_world")?.extract()?;
        let bb: Vec<Vec<f64>> = ev.g("bound_box")?.extract()?;
        for c in bb {
            corners.push([
                m[0][0] * c[0] + m[0][1] * c[1] + m[0][2] * c[2] + m[0][3],
                m[1][0] * c[0] + m[1][1] * c[1] + m[1][2] * c[2] + m[1][3],
                m[2][0] * c[0] + m[2][1] * c[1] + m[2][2] * c[2] + m[2][3],
            ]);
        }
    }
    if corners.is_empty() {
        return Ok(None);
    }
    let mut min = [f64::MAX; 3];
    let mut max = [f64::MIN; 3];
    for c in &corners {
        for i in 0..3 {
            min[i] = min[i].min(c[i]);
            max[i] = max[i].max(c[i]);
        }
    }
    Ok(Some(Bounds { corners, min, max }))
}

pub fn pick_targets<'py>(
    py: Python<'py>,
    names: &[String],
) -> Result<Vec<Obj<'py>>, crate::error::OpErr> {
    if !names.is_empty() {
        return lookup::objects(py, names);
    }
    let mut out = Vec::new();
    for o in bpy(py)?.path("context.scene.objects")?.each()? {
        let kind = o.string("type")?;
        if matches!(
            kind.as_str(),
            "CAMERA" | "LIGHT" | "SPEAKER" | "LIGHT_PROBE"
        ) {
            continue;
        }
        // What the stage tool adds is scenery, not the subject.
        if o.string("name")?.starts_with("Stage_") {
            continue;
        }
        if o.call_method0("visible_get")
            .and_then(|v| v.is_truthy())
            .unwrap_or(true)
        {
            out.push(o);
        }
    }
    Ok(out)
}

pub(crate) struct TempCamera<'py> {
    pub(crate) object: Obj<'py>,
    pub(crate) data: Obj<'py>,
}

impl<'py> TempCamera<'py> {
    fn new(py: Python<'py>, scene: &Obj<'py>) -> PyResult<Self> {
        let d = bpy(py)?.g("data")?;
        let data = d.g("cameras")?.call_method1("new", ("_bmcp_look",))?;
        let object = d.g("objects")?.call_method1("new", ("_bmcp_look", &data))?;
        scene
            .path("collection.objects")?
            .call_method1("link", (&object,))?;
        Ok(Self { object, data })
    }

    /// Orthographic camera looking at the bounds from direction dir.
    fn aim(&self, b: &Bounds, dir: V3) -> PyResult<()> {
        let py = self.object.py();
        let up_hint = if dir[2].abs() > 0.99 {
            [0.0, 1.0, 0.0]
        } else {
            [0.0, 0.0, 1.0]
        };
        let right = norm(cross(up_hint, dir));
        let up = cross(dir, right);
        let center = b.center();
        let (mut w, mut h, mut depth) = (0.0f64, 0.0f64, 0.0f64);
        for c in &b.corners {
            let rel = sub(*c, center);
            w = w.max(dot(rel, right).abs());
            h = h.max(dot(rel, up).abs());
            depth = depth.max(dot(rel, dir).abs());
        }
        let extent = (w.max(h) * 2.0).max(1e-4);
        let dist = depth + extent + 1.0;
        let pos = [
            center[0] + dir[0] * dist,
            center[1] + dir[1] * dist,
            center[2] + dir[2] * dist,
        ];
        // Camera looks down its local -Z, so local Z points back along dir.
        let rows = vec![
            vec![right[0], up[0], dir[0], pos[0]],
            vec![right[1], up[1], dir[1], pos[1]],
            vec![right[2], up[2], dir[2], pos[2]],
            vec![0.0, 0.0, 0.0, 1.0],
        ];
        let matrix = py.import("mathutils")?.getattr("Matrix")?.call1((rows,))?;
        self.object.setattr("matrix_world", matrix)?;
        self.data.setattr("type", "ORTHO")?;
        self.data.setattr("ortho_scale", extent * 1.12)?;
        self.data
            .setattr("clip_start", (dist - depth - extent * 0.5).max(0.001))?;
        self.data.setattr("clip_end", dist + depth + extent)?;
        Ok(())
    }

    fn remove(self) {
        let py = self.object.py();
        let _ = bpy(py).and_then(|b| {
            let d = b.g("data")?;
            d.g("objects")?.call_method1("remove", (&self.object,))?;
            d.g("cameras")?.call_method1("remove", (&self.data,))
        });
    }
}

pub(crate) fn eevee_id(render: &Obj<'_>) -> &'static str {
    // The engine id changed between releases: use whichever this build accepts.
    let ids: Vec<String> = render
        .path("bl_rna.properties")
        .and_then(|p| p.get_item("engine"))
        .and_then(|e| e.g("enum_items"))
        .and_then(|i| i.each())
        .map(|items| {
            items
                .iter()
                .filter_map(|i| i.string("identifier").ok())
                .collect()
        })
        .unwrap_or_default();
    if ids.iter().any(|i| i == "BLENDER_EEVEE_NEXT") && !ids.iter().any(|i| i == "BLENDER_EEVEE") {
        "BLENDER_EEVEE_NEXT"
    } else {
        "BLENDER_EEVEE"
    }
}

/// Everything a capture changes or adds, undone once it is over.
#[derive(Default)]
struct Scratch<'py> {
    saved: Saved<'py>,
    camera: Option<TempCamera<'py>>,
    wires: Vec<Obj<'py>>,
    /// Temporary datablocks: (bpy.data collection, datablock).
    temps: Vec<(&'static str, Obj<'py>)>,
}

pub fn run(py: Python<'_>, a: &LookArgs) -> OpResult {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let mut scratch = Scratch::default();
    let frame0 = scene.i("frame_current")?;
    let had_render_result = render_result(&bpy)?.is_some();
    let ov = ctx::enter(py)?;
    let result = shoot(py, a, &scene, &mut scratch);
    let Scratch {
        saved,
        camera,
        wires,
        temps,
    } = scratch;
    // A cancel from here on must not keep anything from being put back.
    let _shield = crate::runtime::shield(py);
    // Overrides point at the temporary datablocks: unset them first.
    saved.restore();
    for o in wires {
        let _ = o.g("modifiers").and_then(|m| {
            let w = m.call_method1("get", (WIRE,))?;
            if w.is_none() {
                Ok(w)
            } else {
                m.call_method1("remove", (w,))
            }
        });
    }
    if let Some(cam) = camera {
        cam.remove();
    }
    for (collection, block) in temps.into_iter().rev() {
        let _ = bpy
            .path("data")
            .and_then(|d| d.g(collection)?.call_method1("remove", (block,)));
    }
    if scene.i("frame_current").unwrap_or(frame0) != frame0 {
        let _ = scene.call_method1("frame_set", (frame0,));
    }
    // A headless capture renders, which adds a `Render Result` image that the
    // next `undo` would report as a change of its own (issue 33).
    if !had_render_result && let Ok(Some(image)) = render_result(&bpy) {
        let _ = bpy
            .path("data.images")
            .and_then(|images| images.call_method1("remove", (image,)));
    }
    ov.exit();
    result
}

fn render_result<'py>(bpy: &Obj<'py>) -> PyResult<Option<Obj<'py>>> {
    let image = bpy
        .path("data.images")?
        .call_method1("get", ("Render Result",))?;
    Ok((!image.is_none()).then_some(image))
}

const WIRE: &str = "_bmcp_wire";

/// Shows topology by turning every edge into a thin strut for the duration
/// of the capture (the render engines have no wireframe mode of their own).
fn add_wires<'py>(scene: &Obj<'py>, extent: f64, wires: &mut Vec<Obj<'py>>) -> PyResult<usize> {
    let mut skipped = 0;
    for o in scene.g("objects")?.each()? {
        if o.string("type")? != "MESH" || o.b("hide_render")? {
            continue;
        }
        if o.path("data.polygons")?.len()? > 400_000 {
            skipped += 1;
            continue;
        }
        let scale: Vec<f64> = o.g("scale")?.extract()?;
        let s = scale.iter().map(|v| v.abs()).fold(0.0, f64::max).max(1e-6);
        let m = o.g("modifiers")?.call_method1("new", (WIRE, "WIREFRAME"))?;
        wires.push(o.clone());
        m.setattr("thickness", extent * 0.004 / s)?;
        m.setattr("use_replace", true)?;
        m.setattr("use_boundary", true)?;
        let _ = m.setattr("use_even_offset", false);
    }
    Ok(skipped)
}

/// Largest render side a crop may zoom to.
const MAX_ZOOM_SIDE: f64 = 8192.0;
/// Most labels returned and drawn per view.
const MAX_LABELS: usize = 64;

fn check_crop(c: [f64; 4]) -> Result<[f64; 4], crate::error::OpErr> {
    let ok = c.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v))
        && c[2] - c[0] >= 0.01
        && c[3] - c[1] >= 0.01;
    if ok {
        Ok(c)
    } else {
        Err(invalid(
            "crop must be [min_x, min_y, max_x, max_y] with 0 <= min < max <= 1 (x from the left, y from the top) and at least 0.01 wide and tall",
        ))
    }
}

fn check_clip(c: [f64; 2]) -> Result<[f64; 2], crate::error::OpErr> {
    if c.iter().all(|v| v.is_finite()) && c[0] > 0.0 && c[1] > c[0] {
        Ok(c)
    } else {
        Err(invalid(
            "clip must be [clip_start, clip_end] in metres with 0 < clip_start < clip_end",
        ))
    }
}

pub(crate) fn shading_name(s: Shading) -> &'static str {
    match s {
        Shading::Solid => "solid",
        Shading::Material => "material",
        Shading::Rendered => "rendered",
        Shading::Wireframe => "wireframe",
        Shading::Xray => "xray",
        Shading::Clay => "clay",
        Shading::FaceOrientation => "face_orientation",
        Shading::MaterialId => "material_id",
        Shading::UvChecker => "uv_checker",
    }
}

/// Shows stored colours as they are, not through the scene's film look.
fn true_colors<'py>(scene: &Obj<'py>, saved: &mut Saved<'py>) -> PyResult<()> {
    let view = scene.g("view_settings")?;
    // A look is only valid under some view transforms: restore it after them.
    let _ = saved.remember(&view, "look");
    saved.try_set(&view, "view_transform", "Standard");
    saved.try_set(&view, "look", "None");
    saved.try_set(&view, "exposure", 0.0);
    saved.try_set(&view, "gamma", 1.0);
    Ok(())
}

/// Evenly spread, saturated colours: the i-th of a golden-ratio hue walk.
fn palette(i: usize) -> [f64; 3] {
    let h = (0.13 + i as f64 * 0.618_033_988_75).fract() * 6.0;
    let (s, v) = if (i / 7).is_multiple_of(2) {
        (0.75, 0.95)
    } else {
        (0.55, 0.7)
    };
    let c = v * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    [r + m, g + m, b + m]
}

fn srgb_to_linear(c: f64) -> f64 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Every material on a rendered object gets a distinct flat colour for the
/// capture (Workbench draws the viewport display colour). Returns the legend.
/// Materials on the objects a render shows, each once.
fn shown_materials<'py>(scene: &Obj<'py>) -> PyResult<Vec<(String, Obj<'py>)>> {
    let mut mats: Vec<(String, Obj<'py>)> = Vec::new();
    for o in scene.g("objects")?.each()? {
        if o.b("hide_render").unwrap_or(false) {
            continue;
        }
        let Ok(slots) = o.g("material_slots") else {
            continue;
        };
        for slot in slots.each()? {
            if let Some(m) = slot.opt("material")? {
                let name = m.string("name")?;
                if !mats.iter().any(|(n, _)| *n == name) {
                    mats.push((name, m));
                }
            }
        }
    }
    Ok(mats)
}

const BASE_COLOR: &CStr = cr#"
def principled(m):
    if not getattr(m, "use_nodes", True) or m.node_tree is None:
        return None
    nodes = m.node_tree.nodes
    p = None
    for n in nodes:
        if n.type == "OUTPUT_MATERIAL" and n.is_active_output:
            s = n.inputs["Surface"]
            if s.is_linked and s.links[0].from_node.type == "BSDF_PRINCIPLED":
                p = s.links[0].from_node
            break
    if p is None:
        p = next((n for n in nodes if n.type == "BSDF_PRINCIPLED"), None)
    return p

def texture_class(n):
    return n.type.startswith("TEX_") and n.type != "TEX_COORD"

def key(n):
    return n.as_pointer()

# Modifiers that neither add nor drop UV maps.
KEEPS_UVS = {
    "ARMATURE", "BEVEL", "CORRECTIVE_SMOOTH", "CURVE", "DECIMATE", "DISPLACE",
    "EDGE_SPLIT", "LATTICE", "MASK", "MIRROR", "MULTIRES", "SHRINKWRAP",
    "SIMPLE_DEFORM", "SMOOTH", "SOLIDIFY", "SUBSURF", "TRIANGULATE",
    "WEIGHTED_NORMAL", "WELD",
}

def textured(o):
    # Whether Workbench draws images on this object (ObjectState in
    # workbench_state.cc) or its viewport colour; None when the final mesh
    # may differ from the one Python sees.
    if o.display_type != "TEXTURED":
        return False
    if o.type != "MESH" or o.mode != "OBJECT" or o.data.is_editmode:
        return None
    if any(m.type not in KEEPS_UVS for m in o.modifiers):
        return None
    return len(o.data.uv_layers) > 0

class TooComplex(Exception):
    # Groups nested over DEPTH levels below the material, or a tree with
    # over OUTCOMES nodes that may be the one drawn.
    pass

class TooDeep(TooComplex):
    # Depends on how deep the caller is, so never cached for the group.
    pass

class Exhausted(Exception):
    # The request's group budget ran out; another material may still fit.
    pass

class Picker:
    # Mirrors node_get_active (nodes/shader/node_shader_util.cc), which picks
    # the node Workbench draws in texture colour mode. Gives every node it
    # may pick: one when the pick is certain, several when it rests on
    # Blender's internal node order, which Python does not see. Results are
    # cached per group with the levels read below it, so the depth limit
    # holds whichever material comes first. At most GROUPS groups are read
    # per look; past a limit the answer is unknown rather than a guess.
    GROUPS = 1024
    DEPTH = 100
    OUTCOMES = 64

    def __init__(self, scene):
        self.scene = scene
        self.users = None
        self.memo = {}
        self.visiting = set()
        self.evaluated = 0

    def on_objects(self, m):
        # textured() of the objects with this material: True or False when
        # they all agree, else None.
        if self.users is None:
            self.users = {}
            for o in self.scene.objects:
                if not o.hide_render:
                    for s in o.material_slots:
                        if s.material is not None:
                            self.users.setdefault(key(s.material), set()).add(textured(o))
        states = self.users[key(m)]
        return next(iter(states)) if len(states) == 1 else None

    def pick(self, tree, depth=0):
        # The nodes that may be drawn, and how many group levels below this
        # tree were read to tell.
        if tree is None:
            return {0: None}, -1
        k = key(tree)
        found = self.memo.get(k)
        if found is TooComplex:
            raise TooComplex
        if found is not None:
            if depth + found[1] > self.DEPTH:
                raise TooDeep
            return found
        if k in self.visiting or depth > self.DEPTH:
            raise TooDeep
        if depth > 0:
            # Material trees are free: a direct texture is always read.
            if self.evaluated >= self.GROUPS:
                raise Exhausted
            self.evaluated += 1
        self.visiting.add(k)
        try:
            out = self.evaluate(tree, depth)
            if len(out[0]) > self.OUTCOMES:
                raise TooComplex
        except TooDeep:
            raise
        except TooComplex:
            self.memo[k] = TooComplex
            raise
        finally:
            self.visiting.discard(k)
        self.memo[k] = out
        return out

    def evaluate(self, tree, depth):
        nodes = list(tree.nodes)
        active = tree.nodes.active
        if active is not None and active.show_texture:
            return {key(active): active}, 0
        flagged = [n for n in nodes if n.show_texture]
        groups = [n for n in nodes if n.type == "GROUP" and not n.show_texture]
        loose = {key(n): n for n in nodes if not n.show_texture and texture_class(n)}
        out, levels = {}, 0
        if active is not None and active.type == "GROUP":
            inner, below = self.pick(active.node_tree, depth + 1)
            levels = below + 1
            out.update((k, n) for k, n in inner.items() if n is not None)
            if 0 not in inner:
                return out, levels
        if flagged:
            out.update((key(n), n) for n in flagged)
            return out, levels
        others = [g for g in groups if g != active]
        if others:
            certain = False
            for g in others:
                inner, below = self.pick(g.node_tree, depth + 1)
                levels = max(levels, below + 1)
                ok = {k: n for k, n in inner.items()
                      if n is not None and (n.show_texture or not loose)}
                out.update(ok)
                certain = certain or (ok and len(ok) == len(inner))
            if certain:
                return out, levels
        out.update(loose or {0: None})
        return out, levels

def describe(m, picker, textures):
    # (unlinked colour, what is linked straight into Base Color, its image,
    # predicted picture, its image, reason) for a material with a Principled
    # BSDF, else None. Links through other nodes are not followed.
    p = principled(m)
    if p is None:
        return None
    s = p.inputs["Base Color"]
    colour, base, base_img = None, "nodes", None
    if not s.is_linked:
        colour, base = tuple(s.default_value), "colour"
    else:
        n = s.links[0].from_node
        if n.type in ("TEX_IMAGE", "TEX_ENVIRONMENT"):
            alpha = s.links[0].from_socket.identifier != "Color"
            base = "empty_image" if n.image is None else "image_alpha" if alpha else "image"
            base_img = n.image.name if n.image is not None else None
    if not textures:
        return (colour, base, base_img, None, None, None)
    try:
        drawn = picker.pick(m.node_tree)[0].values()
    except TooComplex:
        return (colour, base, base_img, "unknown", None, "too_complex")
    except Exhausted:
        return (colour, base, base_img, "unknown", None, "group_budget")
    shown = set()
    for n in drawn:
        image = None
        if n is not None and n.type in ("TEX_IMAGE", "TEX_ENVIRONMENT"):
            image = n.image
        shown.add(image.name if image is not None else None)
    if shown == {None}:
        return (colour, base, base_img, "viewport_colour", None, None)
    on = picker.on_objects(m)
    if on is False:
        return (colour, base, base_img, "viewport_colour", None, "object_state")
    if len(shown) > 1:
        return (colour, base, base_img, "unknown", None, "node_order")
    image = shown.pop()
    if on is None:
        return (colour, base, base_img, "unknown", image, "object_state")
    return (colour, base, base_img, "image", image, None)
"#;

/// What `look` says about materials whose picture may not be their
/// Principled Base Color.
#[derive(Default)]
struct NodeColors {
    /// A sentence and the materials it is about.
    notes: Vec<(&'static str, Vec<String>)>,
    /// One entry per material above (material shading only).
    data: Vec<serde_json::Value>,
}

/// Workbench colours a material by its viewport colour, which stays grey
/// when only the node tree's Base Color was set. Shows each unlinked
/// Principled Base Color instead, and names the materials whose colour comes
/// from other nodes and so cannot be shown. Material shading (`textures`)
/// draws each material's active Image Texture node in place of that colour,
/// whatever feeds Base Color. The picture is predicted from the node tree and
/// the objects, and named unless it is what is linked straight into Base Color.
fn node_colors<'py>(
    py: Python<'py>,
    scene: &Obj<'py>,
    saved: &mut Saved<'py>,
    textures: bool,
) -> PyResult<NodeColors> {
    let scope = PyDict::new(py);
    py.run(BASE_COLOR, Some(&scope), None)?;
    let mut out = NodeColors::default();
    let (Some(describe), Some(picker)) = (scope.get_item("describe")?, scope.get_item("Picker")?)
    else {
        return Ok(out);
    };
    // One picker per look, so node groups shared by materials are read once.
    let picker = picker.call1((scene,))?;
    for (name, m) in shown_materials(scene)? {
        let d = describe.call1((&m, &picker, textures))?;
        if d.is_none() {
            // No Principled BSDF: nothing to compare the picture with.
            continue;
        }
        let colour = d.get_item(0)?;
        let (base, base_img, shows, image, reason): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = (
            d.get_item(1)?.extract()?,
            d.get_item(2)?.extract()?,
            d.get_item(3)?.extract()?,
            d.get_item(4)?.extract()?,
            d.get_item(5)?.extract()?,
        );
        if !colour.is_none() {
            saved.try_set(&m, "diffuse_color", colour);
        }
        let matches = match shows.as_deref() {
            Some("image") => base == "image" && base_img == image,
            Some("viewport_colour") | None => base == "colour",
            _ => false,
        };
        if matches {
            continue;
        }
        let mut item = name.clone();
        let about = match (shows.as_deref(), base.as_str(), reason.as_deref()) {
            (Some("image"), ..) => {
                let input = match (base.as_str(), &base_img) {
                    ("colour", _) => "unlinked colour".to_string(),
                    ("image", Some(i)) => format!("image '{i}'"),
                    ("image_alpha", Some(i)) => format!("Alpha of image '{i}'"),
                    ("empty_image", _) => "an Image Texture node without an image".to_string(),
                    _ => "linked from another node, not compared".to_string(),
                };
                let shown = image.as_deref().unwrap_or_default();
                item = format!("{name} shows image '{shown}' (Base Color: {input})");
                "Predicted from the nodes: material shading draws each material's active Image \
                 Texture node, whatever feeds Base Color (shading=rendered shows the shader)"
            }
            (None, ..) | (Some("viewport_colour"), "nodes", _) => {
                "Shown in their viewport colour (Base Color comes from other nodes)"
            }
            (Some("viewport_colour"), _, Some(_)) => {
                "Shown in their viewport colour (their objects have no UV map, or a display type \
                 below Textured)"
            }
            (Some("viewport_colour"), "empty_image", _) => {
                "Shown in their viewport colour (their Base Color Image Texture node has no image)"
            }
            (Some("viewport_colour"), ..) => {
                "Shown in their viewport colour (their Base Color image is not the active Image \
                 Texture node)"
            }
            (_, _, Some("object_state")) => {
                "Could not confirm that all objects with these materials show the active image: \
                 one without a UV map or with a display type below Textured shows the viewport \
                 colour"
            }
            (_, _, Some("too_complex")) => {
                "Too complex to tell which image node, if any, material shading draws (node groups \
                 nested over 100 deep, or over 64 possible outcomes)"
            }
            (_, _, Some("group_budget")) => {
                "Not checked which image node, if any, material shading draws: this look already \
                 read its limit of 1024 node groups"
            }
            _ => {
                "Several nodes could be the one material shading uses, and look could not tell which \
                 image, if any, it shows"
            }
        };
        match out.notes.iter_mut().find(|(a, _)| *a == about) {
            Some((_, items)) => items.push(item),
            None => out.notes.push((about, vec![item])),
        }
        let Some(shows) = shows else { continue };
        let mut entry = serde_json::json!({"material": name, "shows": shows, "base_color": base});
        for (key, value) in [
            ("image", image),
            ("base_image", base_img),
            ("reason", reason),
        ] {
            if let Some(v) = value {
                entry[key] = v.into();
            }
        }
        out.data.push(entry);
    }
    Ok(out)
}

/// Joins names for a note, at most 12 of them.
fn name_list(names: &[String]) -> String {
    let mut s = names
        .iter()
        .take(12)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > 12 {
        s.push_str(&format!(", and {} more", names.len() - 12));
    }
    s
}

fn material_ids<'py>(scene: &Obj<'py>, saved: &mut Saved<'py>) -> PyResult<Vec<serde_json::Value>> {
    let mut mats = shown_materials(scene)?;
    // Sorted by name, so the same materials always get the same colours.
    mats.sort_by(|a, b| a.0.cmp(&b.0));
    let mut legend = Vec::new();
    for (i, (name, m)) in mats.iter().enumerate() {
        let c = palette(i);
        let lin = (
            srgb_to_linear(c[0]),
            srgb_to_linear(c[1]),
            srgb_to_linear(c[2]),
            1.0,
        );
        if saved.set(m, "diffuse_color", lin).is_err() {
            continue;
        }
        let hex = format!(
            "#{:02x}{:02x}{:02x}",
            (c[0] * 255.0).round() as u8,
            (c[1] * 255.0).round() as u8,
            (c[2] * 255.0).round() as u8
        );
        legend.push(serde_json::json!({"material": name, "color": hex}));
    }
    Ok(legend)
}

/// Finds a socket by identifier (names repeat across a Mix node's types).
fn socket<'py>(sockets: &Obj<'py>, id: &str) -> PyResult<Obj<'py>> {
    for s in sockets.each()? {
        if s.string("identifier")? == id {
            return Ok(s);
        }
    }
    sockets.get_item(id)
}

/// A temporary emission material for the whole view layer: face
/// orientation (front blue, back red) or a UV grid, darkened towards grazing
/// angles so the form still reads.
fn diagnostic_material<'py>(
    py: Python<'py>,
    kind: Shading,
    temps: &mut Vec<(&'static str, Obj<'py>)>,
) -> PyResult<Obj<'py>> {
    let data = bpy(py)?.g("data")?;
    let mat = data
        .g("materials")?
        .call_method1("new", ("_bmcp_look_diagnostic",))?;
    temps.push(("materials", mat.clone()));
    if mat.g("node_tree")?.is_none() {
        mat.setattr("use_nodes", true)?;
    }
    let tree = mat.g("node_tree")?;
    let nodes = tree.g("nodes")?;
    nodes.call_method0("clear")?;
    let links = tree.g("links")?;
    let link = |from: &Obj<'py>, out: &str, to: &Obj<'py>, input: &str| -> PyResult<()> {
        links.call_method1(
            "new",
            (
                socket(&from.g("outputs")?, out)?,
                socket(&to.g("inputs")?, input)?,
            ),
        )?;
        Ok(())
    };
    let new = |t: &str| nodes.call_method1("new", (t,));
    let mix = |blend: &str| -> PyResult<Obj<'py>> {
        let m = new("ShaderNodeMix")?;
        m.setattr("data_type", "RGBA")?;
        m.setattr("blend_type", blend)?;
        Ok(m)
    };

    let (base, base_out) = if kind == Shading::UvChecker {
        let img = data
            .g("images")?
            .call_method("new", ("_bmcp_look_uv_grid", 1024, 1024), None)?;
        temps.push(("images", img.clone()));
        img.setattr("generated_type", "COLOR_GRID")?;
        let tex = new("ShaderNodeTexImage")?;
        tex.setattr("image", img)?;
        tex.setattr("interpolation", "Closest")?;
        (tex, "Color")
    } else {
        let geo = new("ShaderNodeNewGeometry")?;
        let pick = mix("MIX")?;
        socket(&pick.g("inputs")?, "A_Color")?.setattr("default_value", (0.02, 0.12, 1.0, 1.0))?;
        socket(&pick.g("inputs")?, "B_Color")?.setattr("default_value", (1.0, 0.02, 0.02, 1.0))?;
        link(&geo, "Backfacing", &pick, "Factor_Float")?;
        (pick, "Result_Color")
    };
    let facing = new("ShaderNodeLayerWeight")?;
    let shade = mix("MULTIPLY")?;
    socket(&shade.g("inputs")?, "B_Color")?.setattr("default_value", (0.3, 0.3, 0.3, 1.0))?;
    link(&facing, "Facing", &shade, "Factor_Float")?;
    link(&base, base_out, &shade, "A_Color")?;
    let emit = new("ShaderNodeEmission")?;
    link(&shade, "Result_Color", &emit, "Color")?;
    let out = new("ShaderNodeOutputMaterial")?;
    link(&emit, "Emission", &out, "Surface")?;
    Ok(mat)
}

/// Where the targets' centres land in the picture of one view.
struct Projector<'py> {
    w2c: Obj<'py>,
    vector: Obj<'py>,
    /// Full frame in pixels, before cropping.
    full: [f64; 2],
    crop: [f64; 4],
}

impl<'py> Projector<'py> {
    fn new(py: Python<'py>, render: &Obj<'py>, crop: [f64; 4]) -> PyResult<Self> {
        Ok(Self {
            w2c: py
                .import("bpy_extras.object_utils")?
                .getattr("world_to_camera_view")?,
            vector: py.import("mathutils")?.getattr("Vector")?,
            full: [render.f("resolution_x")?, render.f("resolution_y")?],
            crop,
        })
    }

    fn project(
        &self,
        py: Python<'py>,
        scene: &Obj<'py>,
        targets: &[Obj<'py>],
        view: &str,
        out: &mut Vec<serde_json::Value>,
    ) -> PyResult<()> {
        let Some(cam) = scene.opt("camera")? else {
            return Ok(());
        };
        let c = self.crop;
        let (cw, ch) = ((c[2] - c[0]) * self.full[0], (c[3] - c[1]) * self.full[1]);
        let r1 = |v: f64| (v * 10.0).round() / 10.0;
        let r4 = |v: f64| (v * 10000.0).round() / 10000.0;
        for o in targets.iter().take(MAX_LABELS) {
            let Some(b) = bounds(py, std::slice::from_ref(o))? else {
                continue;
            };
            let p: Vec<f64> = self
                .w2c
                .call1((scene, &cam, self.vector.call1((b.center().to_vec(),))?))?
                .extract()?;
            let (u, v, depth) = (p[0], 1.0 - p[1], p[2]);
            let (x, y) = ((u - c[0]) * self.full[0], (v - c[1]) * self.full[1]);
            let in_view = depth > 0.0 && (0.0..=cw).contains(&x) && (0.0..=ch).contains(&y);
            out.push(serde_json::json!({
                "view": view,
                "object": o.string("name")?,
                "x": r1(x),
                "y": r1(y),
                "u": r4(u),
                "v": r4(v),
                "depth": r4(depth),
                "in_view": in_view,
            }));
        }
        Ok(())
    }
}

fn shoot<'py>(
    py: Python<'py>,
    a: &LookArgs,
    scene: &Obj<'py>,
    scratch: &mut Scratch<'py>,
) -> OpResult {
    let bpy = bpy(py)?;
    let background: bool = bpy.path("app.background")?.extract()?;
    let size = a.size.unwrap_or(512).clamp(128, 1536) as i64;
    let view = effective_view(a).map_err(invalid)?;
    let crop = a.crop.map(check_crop).transpose()?;
    let clip = a.clip.map(check_clip).transpose()?;
    let framed = !matches!(
        view,
        LookView::Viewport | LookView::Image | LookView::Compare
    );
    if !framed && (a.labels || crop.is_some() || clip.is_some()) {
        return Err(invalid(
            "labels, crop and clip work with view=camera, angles, frames, viewpoints, cameras, pose or section",
        ));
    }
    let Scratch {
        saved,
        camera,
        wires,
        temps,
    } = scratch;
    let render = scene.g("render")?;
    let image = render.g("image_settings")?;
    let shading = scene.path("display.shading")?;

    // The format setters change these too: remember them first, so that they
    // are restored last.
    for attr in ["color_mode", "color_depth"] {
        let _ = saved.remember(&image, attr);
    }
    saved.try_set(&image, "media_type", "IMAGE");
    // Stored images keep their alpha, so they go out as PNG. Views of the
    // scene are opaque: JPEG is what the client receives anyway, and Blender
    // writes it faster.
    let as_png = matches!(view, LookView::Image | LookView::Compare);
    saved.set(&image, "file_format", if as_png { "PNG" } else { "JPEG" })?;
    // Statistics leave transparent pixels out, so the picture keeps its alpha.
    saved.try_set(
        &image,
        "color_mode",
        if as_png && a.stats { "RGBA" } else { "RGB" },
    );
    if as_png {
        saved.try_set(&image, "compression", 15);
    } else {
        saved.try_set(&image, "quality", 92);
    }
    saved.set(&render, "resolution_percentage", 100)?;
    saved.set(&render, "use_file_extension", true)?;
    saved.try_set(&render, "film_transparent", false);
    let viewport = view == LookView::Viewport;
    // The node-based diagnostics need a render engine that runs materials.
    let shaded = matches!(
        a.shading,
        Shading::Rendered | Shading::FaceOrientation | Shading::UvChecker
    );
    // With a window, the solid previews are drawn by the viewport's own
    // drawing code instead of a full render: the same picture, without
    // starting the render pipeline for every view. A crop needs the render
    // border, which only the render pipeline honours.
    let offscreen = !viewport && !background && !shaded && crop.is_none();
    // Hidden first, so the shading notes below leave out the objects this
    // hides. The views reuse the targets resolved here.
    let mut isolated = None;
    if a.isolate
        && !a.targets.is_empty()
        && matches!(
            view,
            LookView::Camera
                | LookView::Pose
                | LookView::Section
                | LookView::Angles
                | LookView::Frames
        )
    {
        let targets = pick_targets(py, &a.targets)?;
        isolate(scene, &targets, saved, offscreen)?;
        isolated = Some(targets);
    }
    let mut note = String::new();
    let mut data = serde_json::Map::new();
    if !viewport && as_png {
        // Images are shown as stored; the scene's shading does not apply.
    } else if !viewport {
        match a.shading {
            Shading::Rendered => saved.set(&render, "engine", eevee_id(&render))?,
            Shading::FaceOrientation | Shading::UvChecker => {
                let (major, _, _): (u32, u32, u32) = bpy.path("app.version")?.extract()?;
                // Eevee gained view-layer material overrides in Blender 5.0.
                // Use Cycles on 4.x so the diagnostic works without replacing
                // materials on objects or shared meshes.
                if major < 5 {
                    saved.set(&render, "engine", "CYCLES")?;
                    let cycles = scene.g("cycles")?;
                    saved.set(&cycles, "device", "CPU")?;
                    saved.set(&cycles, "samples", 4)?;
                    saved.set(&cycles, "use_denoising", false)?;
                } else {
                    saved.set(&render, "engine", eevee_id(&render))?;
                    if let Ok(eevee) = scene.g("eevee") {
                        saved.try_set(&eevee, "taa_render_samples", 4);
                    }
                }
                true_colors(scene, saved)?;
                let mat = diagnostic_material(py, a.shading, temps)?;
                for layer in scene.g("view_layers")?.each()? {
                    saved.set(&layer, "material_override", &mat)?;
                }
                if a.shading == Shading::UvChecker {
                    let mut missing = Vec::new();
                    for o in scene.g("objects")?.each()? {
                        if o.string("type")? == "MESH"
                            && !o.b("hide_render")?
                            && o.path("data.uv_layers")?.len()? == 0
                        {
                            missing.push(o.string("name")?);
                        }
                    }
                    if !missing.is_empty() {
                        note.push_str(&format!(
                            " Without UVs (one flat colour): {}.",
                            missing.join(", ")
                        ));
                        data.insert("no_uv".into(), missing.into());
                    }
                }
            }
            other => {
                saved.set(&render, "engine", "BLENDER_WORKBENCH")?;
                saved.try_set(&shading, "light", "STUDIO");
                let color_type = match other {
                    Shading::Material => "TEXTURE",
                    Shading::Clay => "SINGLE",
                    _ => "MATERIAL",
                };
                saved.try_set(&shading, "color_type", color_type);
                saved.try_set(&shading, "show_xray", other == Shading::Xray);
                saved.try_set(&shading, "show_cavity", other != Shading::MaterialId);
                saved.try_set(&shading, "show_object_outline", true);
                if other == Shading::Clay {
                    saved.try_set(&shading, "single_color", (0.8, 0.8, 0.8));
                    saved.try_set(&shading, "light", "MATCAP");
                    if saved
                        .set(&shading, "studio_light", "clay_studio.exr")
                        .is_err()
                    {
                        saved.try_set(&shading, "light", "STUDIO");
                    }
                }
                if matches!(other, Shading::Solid | Shading::Material) {
                    let found = node_colors(py, scene, saved, other == Shading::Material)?;
                    for (about, items) in &found.notes {
                        note.push_str(&format!(" {about}: {}.", name_list(items)));
                    }
                    if !found.data.is_empty() {
                        data.insert("material_preview".into(), found.data.into());
                    }
                }
                if other == Shading::MaterialId {
                    saved.try_set(&shading, "light", "FLAT");
                    true_colors(scene, saved)?;
                    let legend = material_ids(scene, saved)?;
                    if !legend.is_empty() {
                        let shown: Vec<String> = legend
                            .iter()
                            .take(24)
                            .map(|l| {
                                format!(
                                    "{} {}",
                                    l["material"].as_str().unwrap_or(""),
                                    l["color"].as_str().unwrap_or("")
                                )
                            })
                            .collect();
                        note.push_str(&format!(
                            " Material colours: {}{}.",
                            shown.join(", "),
                            if legend.len() > shown.len() {
                                ", ..."
                            } else {
                                ""
                            }
                        ));
                    }
                    data.insert("materials".into(), legend.into());
                }
            }
        }
        if !matches!(
            a.shading,
            Shading::Solid | Shading::Material | Shading::Rendered | Shading::Xray
        ) {
            data.insert("shading".into(), shading_name(a.shading).into());
        }
    } else if background {
        return Err(invalid(
            "view=viewport needs an interactive Blender; this instance is headless. Use angles or camera.",
        ));
    }

    let stem = std::env::temp_dir().join(format!(
        "bmcp_look_{}_{}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    let stem_s = stem.to_string_lossy().replace('\\', "/");
    saved.set(&render, "filepath", &stem_s)?;

    if as_png {
        let png = std::path::PathBuf::from(format!("{stem_s}.png"));
        if view == LookView::Compare {
            if a.targets.len() != 2 {
                return Err(invalid(
                    "view=compare needs exactly two targets: the image names or image files to compare, [left, right]",
                ));
            }
            let mut reply = show_images(py, a, scene, saved, &png)?;
            reply.text = format!(
                "Comparison of {} (left) and {} (right), with their difference amplified.\n{}",
                a.targets[0], a.targets[1], reply.text
            );
            reply.data = Some(serde_json::json!({
                "compare": {"left": a.targets[0], "right": a.targets[1]}
            }));
            return Ok(reply);
        }
        return show_images(py, a, scene, saved, &png);
    }
    let shot = std::path::PathBuf::from(format!("{stem_s}.jpg"));

    if let Some(c) = crop {
        // Blender's border runs bottom to top.
        saved.set(&render, "use_border", true)?;
        saved.set(&render, "use_crop_to_border", true)?;
        saved.set(&render, "border_min_x", c[0])?;
        saved.set(&render, "border_max_x", c[2])?;
        saved.set(&render, "border_min_y", 1.0 - c[3])?;
        saved.set(&render, "border_max_y", 1.0 - c[1])?;
    } else if a.labels {
        // Positions are measured on the whole frame.
        saved.try_set(&render, "use_border", false);
    }
    let crop_box = crop.unwrap_or([0.0, 0.0, 1.0, 1.0]);

    let mut blobs = Vec::new();
    let mut capture = |label: &str| -> Result<(), crate::error::OpErr> {
        if viewport || offscreen {
            bpy.path("ops.render.opengl")?.call(
                (),
                Some(&kwargs!(py, "write_still" => true, "view_context" => viewport)),
            )?;
        } else {
            bpy.path("ops.render.render")?
                .call((), Some(&kwargs!(py, "write_still" => true)))?;
        }
        crate::prof::mark("draw+write");
        let bytes = std::fs::read(&shot)
            .map_err(|e| invalid(format!("Blender did not write the image ({e})")))?;
        crate::prof::mark("read");
        let _ = std::fs::remove_file(&shot);
        blobs.push(Blob {
            name: label.to_string(),
            mime: "image/jpeg".into(),
            bytes,
        });
        Ok(())
    };

    // Fits the longer side to size, then zooms so the crop gets that many
    // pixels instead of the whole frame.
    let fit = |saved: &mut Saved<'py>, w: f64, h: f64| -> PyResult<()> {
        let k = size as f64 / w.max(h).max(1.0);
        let (mut w, mut h) = (w * k, h * k);
        if let Some(c) = crop {
            let zoom = (size as f64 / (w * (c[2] - c[0])).max(h * (c[3] - c[1])))
                .min(MAX_ZOOM_SIDE / w.max(h));
            w *= zoom;
            h *= zoom;
        }
        saved.set(&render, "resolution_x", (w.round() as i64).max(16))?;
        saved.set(&render, "resolution_y", (h.round() as i64).max(16))
    };
    let set_square = |saved: &mut Saved<'py>| fit(saved, 1.0, 1.0);
    let set_scene_aspect = |saved: &mut Saved<'py>| -> PyResult<()> {
        let (w, h) = (render.f("resolution_x")?, render.f("resolution_y")?);
        fit(saved, w, h)
    };
    // The scene camera keeps its own clipping unless clip overrides it.
    let clip_scene_camera = |saved: &mut Saved<'py>| -> PyResult<()> {
        if let (Some(c), Some(cam)) = (clip, scene.opt("camera")?) {
            let data = cam.g("data")?;
            if data.hasattr("clip_start")? {
                saved.set(&data, "clip_start", c[0])?;
                saved.set(&data, "clip_end", c[1])?;
            }
        }
        Ok(())
    };
    let clip_temp = |cam: &TempCamera<'py>| -> PyResult<()> {
        if let Some(c) = clip {
            cam.data.setattr("clip_start", c[0])?;
            cam.data.setattr("clip_end", c[1])?;
        }
        Ok(())
    };
    let mut labels: Vec<serde_json::Value> = Vec::new();
    let mut label_targets: Vec<Obj<'py>> = Vec::new();

    let mut summary;
    // The picture an overlay goes under.
    let mut overlay_view: Option<&str> = None;
    match view {
        LookView::Image | LookView::Compare => unreachable!("handled above"),
        LookView::Viewport => {
            set_scene_aspect(saved)?;
            capture("viewport")?;
            summary = "The user's 3D viewport.".to_string();
        }
        LookView::Camera => {
            if scene.g("camera")?.is_none() {
                return Err(invalid(
                    "the scene has no camera; add one or use view=angles",
                ));
            }
            set_scene_aspect(saved)?;
            clip_scene_camera(saved)?;
            if a.labels || a.shading == Shading::Wireframe {
                label_targets = resolved(py, &a.targets, &mut isolated)?;
            }
            if a.shading == Shading::Wireframe
                && let Some(b) = bounds(py, &label_targets)?
            {
                let s = b.size();
                let skipped = add_wires(scene, s[0].max(s[1]).max(s[2]), wires)?;
                if skipped > 0 {
                    note.push_str(&format!(" {skipped} very dense mesh(es) are shown solid."));
                }
            }
            if a.labels {
                Projector::new(py, &render, crop_box)?.project(
                    py,
                    scene,
                    &label_targets,
                    "camera",
                    &mut labels,
                )?;
            }
            capture("camera")?;
            if let Some(cam) = scene.opt("camera")? {
                data.insert("camera".into(), camera_info(&cam)?);
            }
            overlay_view = Some("camera");
            summary = format!("Scene camera at frame {}.", scene.i("frame_current")?);
        }
        LookView::Pose => {
            let pose = a.pose.as_ref().expect("checked by effective_view");
            let lens = pose_lens(pose).map_err(invalid)?;
            let cam = TempCamera::new(py, scene)?;
            saved.set(scene, "camera", &cam.object)?;
            let cam = camera.insert(cam);
            cam.object
                .setattr("matrix_world", look_at(py, pose.eye, pose.target)?)?;
            cam.data.setattr("lens", lens)?;
            clip_temp(cam)?;
            set_scene_aspect(saved)?;
            if a.labels || a.shading == Shading::Wireframe {
                label_targets = resolved(py, &a.targets, &mut isolated)?;
            }
            if a.shading == Shading::Wireframe
                && let Some(b) = bounds(py, &label_targets)?
            {
                let s = b.size();
                let skipped = add_wires(scene, s[0].max(s[1]).max(s[2]), wires)?;
                if skipped > 0 {
                    note.push_str(&format!(" {skipped} very dense mesh(es) are shown solid."));
                }
            }
            if a.labels {
                Projector::new(py, &render, crop_box)?.project(
                    py,
                    scene,
                    &label_targets,
                    "pose",
                    &mut labels,
                )?;
            }
            capture("pose")?;
            let mut info = camera_info(&cam.object)?;
            info["name"] = serde_json::Value::Null;
            data.insert("camera".into(), info);
            data.insert(
                "pose".into(),
                serde_json::json!({"eye": pose.eye, "target": pose.target, "lens": lens}),
            );
            overlay_view = Some("pose");
            summary = format!(
                "Free view from ({}, {}, {}) towards ({}, {}, {}) at {} mm; no scene camera moved.",
                num(pose.eye[0]),
                num(pose.eye[1]),
                num(pose.eye[2]),
                num(pose.target[0]),
                num(pose.target[1]),
                num(pose.target[2]),
                num(lens)
            );
        }
        LookView::Section => {
            let section = a.section.as_ref().expect("checked by effective_view");
            let targets = resolved(py, &a.targets, &mut isolated)?;
            let corners = bounds(py, &targets)?.map(|b| b.corners).unwrap_or_default();
            let f = section_frame(&corners, section.point, section.normal).map_err(invalid)?;
            let cam = TempCamera::new(py, scene)?;
            saved.set(scene, "camera", &cam.object)?;
            let cam = camera.insert(cam);
            cam.object.setattr(
                "matrix_world",
                axes_matrix(py, f.right, f.up, f.back, f.position)?,
            )?;
            cam.data.setattr("type", "ORTHO")?;
            let (w, h) = (f.half_width.max(1e-3), f.half_height.max(1e-3));
            let aspect = (w / h).clamp(0.25, 4.0);
            fit(saved, aspect, 1.0)?;
            // The longer side of the picture spans the scale: fit both.
            cam.data.setattr(
                "ortho_scale",
                2.0 * w.max(h * aspect).max(h.max(w / aspect)) * 1.04,
            )?;
            cam.data.setattr("clip_start", f.near)?;
            cam.data.setattr("clip_end", f.far)?;
            if a.shading == Shading::Wireframe {
                let skipped = add_wires(scene, 2.0 * w.max(h), wires)?;
                if skipped > 0 {
                    note.push_str(&format!(" {skipped} very dense mesh(es) are shown solid."));
                }
            }
            if a.labels {
                Projector::new(py, &render, crop_box)?.project(
                    py,
                    scene,
                    &targets,
                    "section",
                    &mut labels,
                )?;
            }
            capture("section")?;
            let mut info = camera_info(&cam.object)?;
            info["name"] = serde_json::Value::Null;
            data.insert("camera".into(), info);
            data.insert(
                "section".into(),
                serde_json::json!({
                    "point": section.point,
                    "normal": f.back,
                    "width": (2.0 * w * 1e4).round() / 1e4,
                    "height": (2.0 * h * 1e4).round() / 1e4,
                    "depth": (f.depth * 1e4).round() / 1e4,
                }),
            );
            summary = format!(
                "Section through ({}, {}, {}) looking along -({}, {}, {}): {} x {} m across, {} m deep behind the plane (cut faces show open).",
                num(section.point[0]),
                num(section.point[1]),
                num(section.point[2]),
                num(f.back[0]),
                num(f.back[1]),
                num(f.back[2]),
                num(2.0 * w),
                num(2.0 * h),
                num(f.depth)
            );
            label_targets = targets;
        }
        LookView::Viewpoints => {
            let map = read_viewpoints(scene)?;
            let available = || {
                if map.is_empty() {
                    "none saved: use stage viewpoint_action=save".to_string()
                } else {
                    map.keys().cloned().collect::<Vec<_>>().join(", ")
                }
            };
            let names: Vec<String> = if a.targets.is_empty() {
                let mut all: Vec<String> = map.keys().cloned().collect();
                all.sort();
                all
            } else {
                a.targets.clone()
            };
            if names.is_empty() {
                return Err(invalid(format!("no viewpoints to show ({})", available())));
            }
            if names.len() > MAX_SHEET_VIEWS {
                return Err(invalid(format!(
                    "{} viewpoints is more than one sheet holds ({MAX_SHEET_VIEWS}); name the ones to show in targets",
                    names.len()
                )));
            }
            for n in &names {
                if !map.contains_key(n) {
                    return Err(invalid(format!("no viewpoint '{n}' ({})", available())));
                }
            }
            sheet_scenery(py, a, scene, &mut label_targets, wires, &mut note)?;
            let cam = TempCamera::new(py, scene)?;
            saved.set(scene, "camera", &cam.object)?;
            let cam = camera.insert(cam);
            let mut views = Vec::new();
            for name in &names {
                let vp = &map[name];
                apply_viewpoint(py, &cam.object, &cam.data, name, vp)?;
                clip_temp(cam)?;
                let (w, h) = (
                    vp["resolution_x"].as_f64().unwrap_or(1920.0),
                    vp["resolution_y"].as_f64().unwrap_or(1080.0),
                );
                fit(saved, w.max(1.0), h.max(1.0))?;
                if a.shading == Shading::Rendered {
                    viewpoint_colors(scene, saved, vp);
                }
                if a.labels {
                    Projector::new(py, &render, crop_box)?.project(
                        py,
                        scene,
                        &label_targets,
                        name,
                        &mut labels,
                    )?;
                }
                capture(name)?;
                let mut info = camera_info(&cam.object)?;
                info["name"] = vp["camera"].clone();
                views.push(serde_json::json!({
                    "label": name,
                    "camera": info,
                    "resolution": [vp["resolution_x"], vp["resolution_y"]],
                }));
                if runtime::cancelled() {
                    break;
                }
            }
            data.insert("views".into(), views.into());
            summary = format!(
                "{} saved viewpoint(s) on one sheet: {}. No camera in the scene moved.",
                names.len(),
                names.join(", ")
            );
        }
        LookView::Cameras => {
            let cams: Vec<Obj<'py>> = if a.targets.is_empty() {
                let mut all: Vec<(String, Obj<'py>)> = scene
                    .g("objects")?
                    .each()?
                    .into_iter()
                    .filter(|o| o.string("type").is_ok_and(|t| t == "CAMERA"))
                    .filter_map(|o| Some((o.string("name").ok()?, o)))
                    .collect();
                all.sort_by(|x, y| x.0.cmp(&y.0));
                all.into_iter().map(|(_, o)| o).collect()
            } else {
                let found = lookup::objects(py, &a.targets)?;
                for o in &found {
                    let kind = o.string("type")?;
                    if kind != "CAMERA" {
                        return Err(invalid(format!(
                            "'{}' is a {kind}, not a camera; targets of view=cameras name cameras",
                            o.string("name")?
                        )));
                    }
                }
                found
            };
            if cams.is_empty() {
                return Err(invalid(
                    "the scene has no cameras; add one or use view=angles or pose",
                ));
            }
            if cams.len() > MAX_SHEET_VIEWS {
                return Err(invalid(format!(
                    "{} cameras is more than one sheet holds ({MAX_SHEET_VIEWS}); name the ones to show in targets",
                    cams.len()
                )));
            }
            sheet_scenery(py, a, scene, &mut label_targets, wires, &mut note)?;
            set_scene_aspect(saved)?;
            let mut views = Vec::new();
            let mut names = Vec::new();
            for cam in &cams {
                let name = cam.string("name")?;
                saved.set(scene, "camera", cam)?;
                clip_scene_camera(saved)?;
                if a.labels {
                    Projector::new(py, &render, crop_box)?.project(
                        py,
                        scene,
                        &label_targets,
                        &name,
                        &mut labels,
                    )?;
                }
                capture(&name)?;
                views.push(serde_json::json!({"label": name, "camera": camera_info(cam)?}));
                names.push(name);
                if runtime::cancelled() {
                    break;
                }
            }
            data.insert("views".into(), views.into());
            summary = format!(
                "{} camera(s) on one sheet: {}. The scene camera is unchanged.",
                names.len(),
                names.join(", ")
            );
        }
        LookView::Angles | LookView::Frames => {
            let targets = resolved(py, &a.targets, &mut isolated)?;
            let Some(b) = bounds(py, &targets)? else {
                return Err(invalid(
                    "nothing to look at: the scene has no visible objects",
                ));
            };
            let s = b.size();
            let c = b.center();
            if a.shading == Shading::Wireframe {
                let skipped = add_wires(scene, s[0].max(s[1]).max(s[2]), wires)?;
                if skipped > 0 {
                    note.push_str(&format!(" {skipped} very dense mesh(es) are shown solid."));
                }
            }
            let subject = format!(
                "{} object(s), bounds {} x {} x {}, centre ({}, {}, {})",
                targets.len(),
                num(s[0]),
                num(s[1]),
                num(s[2]),
                num(c[0]),
                num(c[1]),
                num(c[2])
            );
            if a.view == LookView::Angles {
                let names: Vec<String> = if a.angles.is_empty() {
                    ["iso", "front", "right", "top"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect()
                } else {
                    a.angles.clone()
                };
                let cam = TempCamera::new(py, scene)?;
                saved.set(scene, "camera", &cam.object)?;
                set_square(saved)?;
                let projector = if a.labels {
                    Some(Projector::new(py, &render, crop_box)?)
                } else {
                    None
                };
                let cam = camera.insert(cam);
                for name in &names {
                    let Some(dir) = angle_dir(&name.to_lowercase()) else {
                        return Err(invalid(format!(
                            "unknown angle '{name}' (front, back, left, right, top, bottom, iso, iso_back)"
                        )));
                    };
                    cam.aim(&b, dir)?;
                    clip_temp(cam)?;
                    if let Some(p) = &projector {
                        p.project(py, scene, &targets, name, &mut labels)?;
                    }
                    capture(name)?;
                    if runtime::cancelled() {
                        break;
                    }
                }
                summary = format!("Orthographic views ({}) of {subject}.", names.join(", "));
            } else {
                let frames: Vec<i64> = if a.frames.is_empty() {
                    let (s0, e0) = (scene.i("frame_start")?, scene.i("frame_end")?);
                    (0..6).map(|i| s0 + (e0 - s0) * i / 5).collect()
                } else {
                    a.frames.iter().map(|f| *f as i64).collect()
                };
                let own_camera = !scene.g("camera")?.is_none();
                let mut frame_cameras = Vec::new();
                if own_camera {
                    set_scene_aspect(saved)?;
                    clip_scene_camera(saved)?;
                } else {
                    let cam = TempCamera::new(py, scene)?;
                    saved.set(scene, "camera", &cam.object)?;
                    set_square(saved)?;
                    *camera = Some(cam);
                }
                let projector = if a.labels {
                    Some(Projector::new(py, &render, crop_box)?)
                } else {
                    None
                };
                for f in &frames {
                    scene.call_method1("frame_set", (*f,))?;
                    if let Some(cam) = camera.as_ref() {
                        // Re-frame every time: the subject may move.
                        if let Some(b) = bounds(py, &targets)? {
                            cam.aim(&b, angle_dir("iso").unwrap())?;
                        }
                        clip_temp(cam)?;
                    }
                    let label = format!("f{f}");
                    if let Some(p) = &projector {
                        p.project(py, scene, &targets, &label, &mut labels)?;
                    }
                    capture(&label)?;
                    if let Some(cam) = scene.opt("camera")? {
                        let mut info = camera_info(&cam)?;
                        if !own_camera {
                            info["name"] = serde_json::Value::Null;
                        }
                        frame_cameras.push(serde_json::json!({"frame": f, "camera": info}));
                    }
                    if runtime::cancelled() {
                        break;
                    }
                }
                data.insert("frames".into(), frame_cameras.into());
                summary = format!(
                    "Frames {} through {}.",
                    frames
                        .iter()
                        .map(|f| f.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    if own_camera {
                        "the scene camera".to_string()
                    } else {
                        format!("an automatic iso camera on {subject}")
                    }
                );
            }
            label_targets = targets;
        }
    }
    // A sheet that a cancel cut short.
    super::io::check_cancel(py)?;
    if let (Some(path), Some(under)) = (&a.overlay, overlay_view) {
        let frame = [render.i("resolution_x")?, render.i("resolution_y")?];
        let png = std::path::PathBuf::from(format!("{stem_s}_overlay.png"));
        let (bytes, photo) = overlay_photo(py, scene, saved, path, &png)?;
        let (mut report, warning) = overlay_report(a, photo, frame);
        report["view"] = under.into();
        if let Some(w) = warning {
            note.push(' ');
            note.push_str(&w);
        } else {
            note.push_str(&format!(" Laid over {path} ({}x{}).", photo[0], photo[1]));
        }
        data.insert("overlay".into(), report);
        blobs.push(Blob {
            name: "overlay".into(),
            mime: "image/png".into(),
            bytes,
        });
    }
    if let Some(c) = crop {
        let full = [render.i("resolution_x")?, render.i("resolution_y")?];
        let w = ((c[2] - c[0]) * full[0] as f64).round() as i64;
        let h = ((c[3] - c[1]) * full[1] as f64).round() as i64;
        note.push_str(&format!(
            " Cropped to [{}, {}, {}, {}] of a {}x{} frame ({w}x{h} pixels).",
            num(c[0]),
            num(c[1]),
            num(c[2]),
            num(c[3]),
            full[0],
            full[1]
        ));
        data.insert("crop".into(), serde_json::json!(c));
        data.insert("full_size".into(), serde_json::json!(full));
        data.insert("crop_size".into(), serde_json::json!([w, h]));
    }
    if let Some(c) = clip {
        note.push_str(&format!(" Clipped to {} - {} m.", num(c[0]), num(c[1])));
        data.insert("clip".into(), serde_json::json!(c));
    }
    if a.labels {
        let shown = labels.iter().filter(|l| l["in_view"] == true).count();
        note.push_str(&format!(" {shown} label(s) in view."));
        if label_targets.len() > MAX_LABELS {
            note.push_str(&format!(
                " Only the first {MAX_LABELS} of {} objects are labelled.",
                label_targets.len()
            ));
        }
        data.insert("labels".into(), labels.into());
    }
    summary.push_str(&note);
    Ok(Reply {
        text: summary,
        data: if data.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(data))
        },
        blobs,
    })
}

/// Hides everything but the targets (and lights and cameras) from the
/// capture.
fn isolate<'py>(
    scene: &Obj<'py>,
    targets: &[Obj<'py>],
    saved: &mut Saved<'py>,
    offscreen: bool,
) -> PyResult<()> {
    let keep: std::collections::HashSet<String> = targets
        .iter()
        .filter_map(|t| t.string("name").ok())
        .collect();
    for o in scene.g("objects")?.each()? {
        if !keep.contains(&o.string("name")?)
            && !matches!(o.string("type")?.as_str(), "LIGHT" | "CAMERA")
        {
            if !o.b("hide_render")? {
                saved.set(&o, "hide_render", true)?;
            }
            // The offscreen drawing follows the viewport's flag.
            if offscreen && !o.b("hide_viewport")? {
                saved.set(&o, "hide_viewport", true)?;
            }
        }
    }
    Ok(())
}

/// The targets: those already resolved for isolation, else resolved now.
fn resolved<'py>(
    py: Python<'py>,
    names: &[String],
    cached: &mut Option<Vec<Obj<'py>>>,
) -> Result<Vec<Obj<'py>>, crate::error::OpErr> {
    match cached.take() {
        Some(t) => Ok(t),
        None => pick_targets(py, names),
    }
}

/// For sheets whose targets name views: the objects to label are all the
/// visible ones, and a wireframe sheet gets its struts sized to them.
fn sheet_scenery<'py>(
    py: Python<'py>,
    a: &LookArgs,
    scene: &Obj<'py>,
    label_targets: &mut Vec<Obj<'py>>,
    wires: &mut Vec<Obj<'py>>,
    note: &mut String,
) -> Result<(), crate::error::OpErr> {
    if !(a.labels || a.shading == Shading::Wireframe) {
        return Ok(());
    }
    *label_targets = pick_targets(py, &[])?;
    if a.shading == Shading::Wireframe
        && let Some(b) = bounds(py, label_targets)?
    {
        let s = b.size();
        let skipped = add_wires(scene, s[0].max(s[1]).max(s[2]), wires)?;
        if skipped > 0 {
            note.push_str(&format!(" {skipped} very dense mesh(es) are shown solid."));
        }
    }
    Ok(())
}

/// Image datablocks or files, written out as PNG tiles.
fn show_images<'py>(
    py: Python<'py>,
    a: &LookArgs,
    scene: &Obj<'py>,
    saved: &mut Saved<'py>,
    png: &std::path::Path,
) -> OpResult {
    if a.targets.is_empty() {
        return Err(invalid(
            "view=image needs targets: image names or image file paths",
        ));
    }
    let images = bpy(py)?.path("data.images")?;
    // Show stored colours as they are, not through the scene's film look.
    if !a
        .targets
        .iter()
        .any(|t| t == "Render Result" || t == "Viewer Node")
    {
        true_colors(scene, saved)?;
    }
    let png_s = png.to_string_lossy().replace('\\', "/");
    let mut blobs = Vec::new();
    let mut lines = Vec::new();
    // With stats, one entry per picture; the server measures the pixels.
    let mut stats = Vec::new();
    for t in &a.targets {
        let mut img = images.call_method1("get", (t.as_str(),))?;
        let mut loaded = false;
        if img.is_none() {
            if !std::path::Path::new(t).is_file() {
                return Err(lookup::by_name(&images, "image", t).err().unwrap());
            }
            let n = images.len()?;
            img = images
                .call_method(
                    "load",
                    (t.as_str(),),
                    Some(&kwargs!(py, "check_existing" => true)),
                )
                .map_err(|e| {
                    invalid(format!(
                        "cannot load {t}: {}",
                        crate::error::describe(py, &e)
                    ))
                })?;
            loaded = images.len()? > n;
        }
        let name = img.string("name")?;
        let written = img
            .call_method("save_render", (), Some(&kwargs!(py, "filepath" => &png_s)))
            .map_err(|e| {
                invalid(format!(
                    "image '{name}' has no pixels to show ({})",
                    crate::error::describe(py, &e)
                ))
            })
            .and_then(|_| {
                std::fs::read(png)
                    .map_err(|e| invalid(format!("Blender did not write '{name}' ({e})")))
            });
        let size: Vec<i64> = img.g("size")?.extract().unwrap_or_default();
        let info = format!(
            "{name}: {}x{}, {} channels, {}{}",
            size.first().copied().unwrap_or(0),
            size.get(1).copied().unwrap_or(0),
            img.i("channels").unwrap_or(0),
            img.path("colorspace_settings.name")
                .and_then(|c| c.extract::<String>())
                .unwrap_or_default(),
            if img.b("is_float").unwrap_or(false) {
                ", float"
            } else {
                ""
            }
        );
        if a.stats {
            stats.push(serde_json::json!({
                "image": name,
                "size": [size.first().copied().unwrap_or(0), size.get(1).copied().unwrap_or(0)],
                "channels": img.i("channels").unwrap_or(0),
                "colorspace": img
                    .path("colorspace_settings.name")
                    .and_then(|c| c.extract::<String>())
                    .unwrap_or_default(),
                "float": img.b("is_float").unwrap_or(false),
            }));
        }
        if loaded {
            let _ = images.call_method1("remove", (&img,));
        }
        let _ = std::fs::remove_file(png);
        blobs.push(Blob {
            name: name.chars().take(28).collect(),
            mime: "image/png".into(),
            bytes: written?,
        });
        lines.push(info);
    }
    Ok(Reply {
        text: lines.join("\n"),
        data: a.stats.then(|| serde_json::json!({"stats": stats})),
        blobs,
    })
}
