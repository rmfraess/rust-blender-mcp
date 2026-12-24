//! Unkeyed changes a render will not keep. Blender renders animated
//! properties from their keys: a value changed without a key (a pose
//! adjusted for a check, a shape key tried out) reads back and shows in the
//! viewport, but rendering evaluates the keys, draws the keyed value and
//! writes it back into the property. This compares each animated property
//! of the scene's objects, their data and shape keys with what the active
//! action gives at the current animation time, then words each difference
//! for the frames being rendered. Scene frames (what a render is asked for)
//! and animation time (what keys are evaluated at) differ when the scene
//! remaps time; values are only predicted where they are the same. It only
//! reads: nothing is keyed, cleared or muted.

use crate::px::{Obj, Px, num};
use pyo3::exceptions::{PyLookupError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyFloat, PyInt, PyString};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Curves and drivers read at most; past it the scan stops and says so.
const MAX_CURVES: usize = 50_000;
/// Warning lines with a single difference; the rest are counted.
const MAX_LINES: usize = 8;
/// Entries kept in `differs` and in `unchecked`; the totals are reported.
const MAX_ENTRIES: usize = 200;
/// Object names kept per datablock (a mesh can have thousands of users).
const MAX_USERS: usize = 8;

/// The frames a render shows, as the render will set them.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Frames {
    /// The current frame (no frame given).
    Current,
    /// One frame given (frame=N).
    Still(i32),
    /// A range given (frames=[start, end, step]).
    Range([i32; 3]),
}

impl Frames {
    /// True when the scene's current frame (and subframe) is among the
    /// rendered ones: a frame or range sets whole frames.
    fn includes(self, frame: i64, subframe: f64) -> bool {
        let whole = subframe == 0.0;
        match self {
            Frames::Current => true,
            Frames::Still(f) => whole && frame == i64::from(f),
            Frames::Range([s, e, step]) => {
                let (s, e, step) = (i64::from(s), i64::from(e), i64::from(step).max(1));
                whole && frame >= s && frame <= e && (frame - s) % step == 0
            }
        }
    }

    fn describe(self) -> String {
        match self {
            Frames::Current => "the current frame".into(),
            Frames::Still(f) => format!("frame {f}"),
            Frames::Range([s, e, _]) if s == e => format!("frame {s}"),
            Frames::Range([s, e, 1]) => format!("frames {s}-{e}"),
            Frames::Range([s, e, step]) => format!("frames {s}-{e} (every {step})"),
        }
    }
}

/// Who asks: only a blocking render's reply carries `keyed_pose`, and a job
/// is compared once, when it is planned.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Caller {
    Reply,
    Plan,
    Worker,
}

/// What is being rendered, for the wording.
#[derive(Clone, Copy)]
pub(crate) struct Ask {
    pub frames: Frames,
    /// Verified outputs are kept: whether anything renders is not known yet.
    pub skip_existing: bool,
    /// The text goes to a job, whose replies do not carry `keyed_pose`.
    pub job: bool,
}

/// What the scan found: `data` for the reply (None when nothing in scope is
/// animated) and the warning lines.
#[derive(Default)]
pub(crate) struct Scan {
    pub data: Option<Value>,
    pub warnings: Vec<String>,
}

enum Read {
    Num(Current),
    /// A fixed kind and the reason.
    Unchecked(&'static str, &'static str),
}

struct Current {
    value: f64,
    kind: Kind,
    /// Whether the path names an array element.
    array: bool,
    /// The range Blender clamps keyed values to.
    min: f64,
    max: f64,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Float,
    Int,
    Bool,
}

/// One named property on the way along a path: where it is and its name.
type Step<'a> = (&'a str, &'a str);

/// Splits an RNA path without resolving it: every property on the way, in
/// order, and what the path ends in (Ok: a property, Err: a [key]).
fn steps(path: &str) -> (Vec<Step<'_>>, Result<Step<'_>, Step<'_>>) {
    let b = path.as_bytes();
    let owner = |start: usize| path[..start].strip_suffix('.').unwrap_or("");
    let (mut on_the_way, mut key) = (Vec::new(), ("", ""));
    let (mut i, mut start) = (0, 0);
    while i < b.len() {
        if matches!(b[i], b'.' | b'[') && i > start {
            on_the_way.push((owner(start), &path[start..i]));
        }
        if b[i] == b'.' {
            start = i + 1;
        } else if b[i] == b'[' {
            let open = i;
            let mut quoted = false;
            i += 1;
            while i < b.len() && (quoted || b[i] != b']') {
                match b[i] {
                    b'\\' if quoted => i += 1,
                    b'"' => quoted = !quoted,
                    _ => {}
                }
                i += 1;
            }
            key = (&path[..open], path.get(open + 1..i).unwrap_or(""));
            start = (i + 1).min(b.len());
        }
        i += 1;
    }
    let end = if start < b.len() {
        Ok((owner(start), &path[start..]))
    } else {
        Err(key)
    };
    (on_the_way, end)
}

/// What a property's definition says, found without reading the property.
#[derive(Clone, Copy)]
enum Definition {
    /// Registered while Blender runs: reading it can run a Python getter.
    Runtime,
    Range(f64, f64),
}

/// Built-in properties whose range depends on other data and is not in
/// their definition.
const DEPENDENT: &[(&str, &str)] = &[
    ("MultiresModifier", "levels"),
    ("MultiresModifier", "sculpt_levels"),
    ("MultiresModifier", "render_levels"),
    ("ShapeKey", "slider_min"),
    ("ShapeKey", "slider_max"),
];

/// Definitions already read, by the owner's class and the property's name.
type Definitions = HashMap<(usize, String), Definition>;

fn owner<'py>(id: &Obj<'py>, path: &str) -> PyResult<Obj<'py>> {
    if path.is_empty() {
        return Ok(id.clone());
    }
    let at = id.call_method1("path_resolve", (path, false))?;
    if at.is_none() {
        return Err(PyValueError::new_err("nothing there"));
    }
    Ok(at)
}

fn definition(owner: &Obj<'_>, name: &str, known: &mut Definitions) -> PyResult<Definition> {
    let key = (owner.get_type().as_ptr() as usize, name.to_string());
    if let Some(d) = known.get(&key) {
        return Ok(*d);
    }
    let p = owner.path("bl_rna.properties")?.get_item(name)?;
    let d = if p.b("is_runtime")? {
        Definition::Runtime
    } else if matches!(p.string("type")?.as_str(), "FLOAT" | "INT") {
        Definition::Range(p.f("hard_min")?, p.f("hard_max")?)
    } else {
        Definition::Range(f64::NEG_INFINITY, f64::INFINITY)
    };
    known.insert(key, d);
    Ok(d)
}

/// An optional property, read only when it is one of the type's own: an
/// add-on can register the same name on a type that lacks it.
fn built_in<'py>(owner: &Obj<'py>, name: &str, known: &mut Definitions) -> Option<Obj<'py>> {
    match definition(owner, name, known) {
        Ok(Definition::Range(..)) => owner.opt(name).ok().flatten(),
        _ => None,
    }
}

/// The property's current value, as a number of a known kind, and its range.
/// `passed` keeps, per datablock, whether a property on the way is a
/// registered one: looking into it can run Python too.
fn current<'py>(
    id: &Obj<'py>,
    path: &str,
    index: i64,
    known: &mut Definitions,
    passed: &mut HashMap<String, bool>,
) -> PyResult<Read> {
    const RUNTIME: Read = Read::Unchecked(
        "runtime property",
        "registered while Blender runs (by an add-on, for example); not read, because that can run its code",
    );
    let (on_the_way, end) = steps(path);
    for (at, name) in on_the_way {
        let key = format!("{at}.{name}");
        let runtime = match passed.get(&key) {
            Some(r) => *r,
            None => {
                let d = definition(&owner(id, at)?, name, known)?;
                let r = matches!(d, Definition::Runtime);
                passed.insert(key, r);
                r
            }
        };
        if runtime {
            return Ok(RUNTIME);
        }
    }
    // A custom property's own limits stay unknown: asking for them creates
    // its UI data where it has none.
    let (mut min, mut max) = (f64::NEG_INFINITY, f64::INFINITY);
    if let Ok((at, name)) = end {
        let holder = owner(id, at)?;
        match definition(&holder, name, known)? {
            Definition::Runtime => return Ok(RUNTIME),
            Definition::Range(a, b) => (min, max) = (a, b),
        }
        let class = holder.type_name();
        if DEPENDENT.contains(&(class.as_str(), name)) {
            return Ok(Read::Unchecked(
                "range set by other data",
                "the values Blender accepts here depend on other data; not compared",
            ));
        }
        if class == "ShapeKey" && name == "value" {
            (min, max) = (holder.f("slider_min")?, holder.f("slider_max")?);
        }
    } else if !path.ends_with("\"]") {
        return Ok(Read::Unchecked(
            "unreadable",
            "the path names an array element; not compared",
        ));
    }
    let v = id.call_method1("path_resolve", (path,))?;
    let number = |v: &Obj<'py>| -> PyResult<Option<(f64, Kind)>> {
        Ok(if v.is_instance_of::<PyBool>() {
            Some((f64::from(u8::from(v.extract::<bool>()?)), Kind::Bool))
        } else if v.is_instance_of::<PyInt>() {
            Some((v.extract::<i64>()? as f64, Kind::Int))
        } else if v.is_instance_of::<PyFloat>() {
            Some((v.extract::<f64>()?, Kind::Float))
        } else {
            None
        })
    };
    let text = "not a number (a text or enum property)";
    let (found, array) = match number(&v)? {
        Some(n) => (Some(n), false),
        None if v.is_instance_of::<PyString>() => {
            return Ok(Read::Unchecked("not a number", text));
        }
        None if index < 0 => {
            return Ok(Read::Unchecked("not a number", "negative array index"));
        }
        None => (number(&v.get_item(index)?)?, true),
    };
    let Some((value, kind)) = found else {
        return Ok(Read::Unchecked("not a number", "not a number"));
    };
    Ok(Read::Num(Current {
        value,
        kind,
        array,
        min,
        max,
    }))
}

/// A number as the property holds it: keyed values are written to integer
/// and boolean properties discretised.
fn value(v: f64, kind: Kind) -> Value {
    match kind {
        Kind::Float => json!(v),
        Kind::Int => json!(v.round() as i64),
        Kind::Bool => json!(v >= 0.5),
    }
}

/// True when Blender would write a different value from the keys.
fn differs(current: f64, keyed: f64, kind: Kind) -> bool {
    match kind {
        Kind::Float => (current - keyed).abs() > 1e-4 * keyed.abs().max(1.0),
        Kind::Int | Kind::Bool => value(current, kind) != value(keyed, kind),
    }
}

fn show(v: &Value) -> String {
    match v {
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        v => num(v.as_f64().unwrap_or(f64::NAN)),
    }
}

fn pointer(id: &Obj<'_>) -> Option<usize> {
    id.call_method0("as_pointer").ok()?.extract().ok()
}

fn id_name(id: &Obj<'_>) -> String {
    id.string("name").unwrap_or_default()
}

/// One datablock to compare and the objects that use it.
struct Holder<'py> {
    ptr: usize,
    id: Obj<'py>,
    users: Vec<String>,
    user_count: usize,
}

/// Why a whole datablock's keys cannot be compared one by one, if so, as a
/// fixed kind and a detail: Blender blends something else in, or the action
/// has a layout this does not read.
fn blended(ad: &Obj<'_>, action: Option<&Obj<'_>>) -> Option<(&'static str, String)> {
    if ad.b("use_tweak_mode").unwrap_or(true) {
        return Some((
            "NLA tweak mode",
            "NLA tweak mode blends other actions in; not compared".into(),
        ));
    }
    if ad.b("use_nla").unwrap_or(true) {
        // A muted track or one with no strips adds nothing.
        let Ok(tracks) = ad.g("nla_tracks").and_then(|t| t.each()) else {
            return Some((
                "unreadable",
                "its NLA tracks could not be read; not compared".into(),
            ));
        };
        let active = tracks.iter().any(|t| {
            !t.b("mute").unwrap_or(false)
                && t.g("strips").and_then(|s| s.len()).map_or(true, |n| n > 0)
        });
        if active {
            return Some((
                "NLA",
                "NLA strips animate it (with or without an active action); not compared".into(),
            ));
        }
        if !tracks.is_empty() && action.is_some() {
            let influence = ad.f("action_influence").unwrap_or(0.0);
            let blend = ad.string("action_blend_type").unwrap_or_default();
            if influence != 1.0 || blend != "REPLACE" {
                return Some((
                    "action blended over NLA",
                    format!(
                        "the action is blended over NLA ({blend}, influence {}); not compared",
                        num(influence)
                    ),
                ));
            }
        }
    }
    let action = action?;
    // Older Blender has neither slots nor layers of its own.
    if ad.hasattr("action_slot").unwrap_or(false)
        && let Ok(layers) = action.g("layers")
    {
        let layers = layers.each().unwrap_or_default();
        let simple = layers.len() <= 1
            && layers.iter().all(|l| {
                l.g("strips").and_then(|s| s.each()).is_ok_and(|s| {
                    s.len() <= 1
                        && s.iter()
                            .all(|s| s.string("type").is_ok_and(|t| t == "KEYFRAME"))
                })
            });
        if !simple {
            return Some((
                "layered action",
                "a layered action (several layers or strips); not compared".into(),
            ));
        }
    }
    None
}

/// The curves of the action's slot for this datablock: layered actions
/// (Blender 4.4+) through the slot's channelbag, older ones as a flat list.
fn action_curves<'py>(ad: &Obj<'py>, action: &Obj<'py>) -> PyResult<Option<Obj<'py>>> {
    if ad.hasattr("action_slot")? {
        let Some(slot) = ad.opt("action_slot")? else {
            return Ok(None);
        };
        for layer in action.g("layers")?.each()? {
            for strip in layer.g("strips")?.each()? {
                let bag = strip.call_method1("channelbag", (slot.clone(),))?;
                if !bag.is_none() {
                    return Ok(Some(bag.g("fcurves")?));
                }
            }
        }
        return Ok(None);
    }
    action.opt("fcurves")
}

struct Found {
    differs: Vec<Value>,
    differs_total: usize,
    unchecked: Vec<Value>,
    unchecked_total: usize,
    /// Counts per fixed kind; the details stay in the capped entries.
    reasons: BTreeMap<&'static str, usize>,
}

impl Found {
    fn unchecked(&mut self, mut entry: Map<String, Value>, code: &'static str, reason: &str) {
        self.unchecked_total += 1;
        *self.reasons.entry(code).or_default() += 1;
        if self.unchecked.len() < MAX_ENTRIES {
            entry.insert("code".into(), json!(code));
            entry.insert("reason".into(), json!(reason));
            self.unchecked.push(Value::Object(entry));
        }
    }
}

/// The one line about what could not be compared, by kind.
fn summary(total: usize, reasons: &BTreeMap<&'static str, usize>, job: bool) -> String {
    format!(
        "{total} animated channel(s) or datablock(s) could not be compared with their keys: {}{}",
        reasons
            .iter()
            .map(|(r, n)| format!("{n} x {r}"))
            .collect::<Vec<_>>()
            .join(", "),
        listed("unchecked", job)
    )
}

/// Where the reply lists the rest; a job's replies do not.
fn listed(field: &str, job: bool) -> String {
    if job {
        return String::new();
    }
    format!(" (keyed_pose.{field} lists up to {MAX_ENTRIES})")
}

/// Reads the scene's animated properties; call before anything changes
/// them. `viewpoint_cameras` names the cameras a saved viewpoint sets for
/// the render (their object and camera data keys are detached there).
pub(crate) fn scan<'py>(
    scene: &Obj<'py>,
    ask: Ask,
    viewpoint_cameras: &[String],
) -> PyResult<Scan> {
    let frames = ask.frames;
    // Scene frame (what a render asks for) and animation time (where keys
    // are evaluated): different when the scene remaps time.
    let scene_frame = scene.i("frame_current")?;
    let subframe = scene.f("frame_subframe").unwrap_or(0.0);
    let frame = scene_frame as f64 + subframe;
    let time = scene.f("frame_current_final")?;
    let render = scene.g("render")?;
    let mapped = (time - frame).abs() > 1e-6
        || render.i("frame_map_old").ok() != render.i("frame_map_new").ok();
    let shown = frames.includes(scene_frame, subframe);
    // Datablocks a viewpoint detaches, by pointer: shared camera data is
    // reached from any object using it.
    let mut detached: HashMap<usize, String> = HashMap::new();
    for name in viewpoint_cameras {
        if let Ok(ob) = scene.g("objects")?.get_item(name.as_str()) {
            for id in [Some(ob.clone()), ob.opt("data").ok().flatten()]
                .into_iter()
                .flatten()
            {
                if let Some(p) = pointer(&id) {
                    detached.insert(p, name.clone());
                }
            }
        }
    }
    let mut at: HashMap<usize, usize> = HashMap::new();
    let mut holders: Vec<Holder<'py>> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut known = Definitions::new();
    for ob in scene.g("objects")?.each()? {
        let name = id_name(&ob);
        let mut add = |id: Obj<'py>| {
            let Some(p) = pointer(&id) else { return };
            if let Some(&i) = at.get(&p) {
                let h = &mut holders[i];
                h.user_count += 1;
                if h.users.len() < MAX_USERS {
                    h.users.push(name.clone());
                }
            } else {
                at.insert(p, holders.len());
                holders.push(Holder {
                    ptr: p,
                    id,
                    users: vec![name.clone()],
                    user_count: 1,
                });
            }
        };
        add(ob.clone());
        if let Ok(Some(data)) = ob.opt("data") {
            if let Some(keys) = built_in(&data, "shape_keys", &mut known) {
                add(data.clone());
                add(keys);
            } else {
                add(data);
            }
        }
    }
    let (mut checked, mut muted, mut driven, mut visited, mut animated) = (0, 0, 0, 0, 0);
    let mut complete = true;
    let mut f = Found {
        differs: Vec::new(),
        differs_total: 0,
        unchecked: Vec::new(),
        unchecked_total: 0,
        reasons: BTreeMap::new(),
    };
    'ids: for h in &holders {
        let id = &h.id;
        let Some(ad) = built_in(id, "animation_data", &mut known) else {
            continue;
        };
        let action = ad.opt("action").ok().flatten();
        let blend = blended(&ad, action.as_ref());
        // Drivers alone re-evaluate on every update, so what is shown is
        // what renders; muted or empty NLA tracks add nothing.
        if action.is_none() && blend.is_none() {
            continue;
        }
        animated += 1;
        let id_type = id.string("id_type").unwrap_or_default();
        let base = |path: Option<&str>, index: Option<i64>| {
            let mut m = Map::new();
            m.insert("id".into(), json!(id_name(id)));
            m.insert("id_type".into(), json!(id_type));
            m.insert("objects".into(), json!(h.users));
            if h.user_count > h.users.len() {
                m.insert("object_count".into(), json!(h.user_count));
            }
            m.insert("data_path".into(), json!(path));
            m.insert("index".into(), json!(index));
            m
        };
        if let Some(camera) = detached.get(&h.ptr) {
            if !skipped.contains(camera) {
                skipped.push(camera.clone());
            }
            f.unchecked(
                base(None, None),
                "viewpoint camera",
                "a saved viewpoint sets this camera for the render, so its keys are detached there; whether the scene keeps an unkeyed edit is not checked",
            );
            continue;
        }
        if let Some((code, reason)) = blend {
            f.unchecked(base(None, None), code, &reason);
            continue;
        }
        let Some(action) = action else { continue };
        // Channels a driver controls: the driver, not the keys, renders.
        let mut drivers: HashSet<(String, i64)> = HashSet::new();
        if let Ok(list) = ad.g("drivers") {
            for d in list.try_iter()? {
                let d = d?;
                visited += 1;
                if visited > MAX_CURVES {
                    complete = false;
                    break 'ids;
                }
                if !d.b("mute").unwrap_or(false)
                    && let (Ok(p), Ok(i)) = (d.string("data_path"), d.i("array_index"))
                {
                    drivers.insert((p, i));
                }
            }
        }
        let curves = match action_curves(&ad, &action) {
            Ok(Some(c)) => c,
            Ok(None) => continue,
            Err(e) => {
                let reason = format!("could not read its curves: {e}");
                f.unchecked(base(None, None), "unreadable", &reason);
                continue;
            }
        };
        let mut passed = HashMap::new();
        for fc in curves.try_iter()? {
            let fc = fc?;
            visited += 1;
            if visited > MAX_CURVES {
                complete = false;
                break 'ids;
            }
            if fc.b("mute").unwrap_or(false) {
                muted += 1;
                continue;
            }
            // No keys and no modifier that makes values: Blender skips it.
            if fc.b("is_empty")? {
                continue;
            }
            let (Ok(path), Ok(index)) = (fc.string("data_path"), fc.i("array_index")) else {
                continue;
            };
            let mut skip_with = |code: &'static str, reason: &str| {
                f.unchecked(base(Some(&path), Some(index)), code, reason);
            };
            if drivers.contains(&(path.clone(), index)) {
                driven += 1;
                skip_with("driver", "a driver controls it; not compared");
                continue;
            }
            let c = match current(id, &path, index, &mut known, &mut passed) {
                Ok(Read::Num(c)) => c,
                // Blender skips curves whose path does not resolve.
                Err(e)
                    if e.is_instance_of::<PyValueError>(id.py())
                        || e.is_instance_of::<PyLookupError>(id.py()) =>
                {
                    continue;
                }
                Err(_) => {
                    skip_with("unreadable", "the property could not be read");
                    continue;
                }
                Ok(Read::Unchecked(code, why)) => {
                    skip_with(code, why);
                    continue;
                }
            };
            let (now, kind) = (c.value, c.kind);
            // As Blender applies it: clamped to the property's range.
            let eval = |t: f64| {
                fc.call_method1("evaluate", (t,))
                    .and_then(|k| k.extract::<f64>())
                    .map(|k| {
                        if k.is_finite() {
                            k.max(c.min).min(c.max)
                        } else {
                            k
                        }
                    })
            };
            let keyed = match eval(time) {
                Ok(k) if k.is_finite() && now.is_finite() => k,
                Ok(_) => {
                    skip_with("not finite", "the value or its keys are not finite");
                    continue;
                }
                Err(_) => {
                    skip_with("unreadable", "its curve could not be evaluated");
                    continue;
                }
            };
            checked += 1;
            if !differs(now, keyed, kind) {
                continue;
            }
            f.differs_total += 1;
            if f.differs.len() >= MAX_ENTRIES {
                continue;
            }
            let mut e = base(Some(&path), c.array.then_some(index));
            e.insert("frame".into(), json!(frame));
            e.insert("time".into(), json!(time));
            e.insert("current".into(), value(now, kind));
            e.insert("keyed".into(), value(keyed, kind));
            if shown {
                let effect = if ask.skip_existing {
                    "would_render_keyed"
                } else {
                    "rendered_keyed"
                };
                e.insert("effect".into(), json!(effect));
            } else {
                e.insert("effect".into(), json!("not_rendered"));
                // The value at another frame only where frames are times.
                if let Frames::Still(n) = frames
                    && !mapped
                    && let Ok(k) = eval(f64::from(n))
                    && k.is_finite()
                {
                    e.insert("render_frame".into(), json!(n));
                    e.insert("keyed_at_render".into(), value(k, kind));
                }
            }
            f.differs.push(Value::Object(e));
        }
    }
    if animated == 0 {
        return Ok(Scan {
            data: None,
            warnings: Vec::new(),
        });
    }
    let mut warnings: Vec<String> = f
        .differs
        .iter()
        .take(MAX_LINES)
        .map(|d| line(d, ask))
        .collect();
    if f.differs_total > MAX_LINES {
        warnings.push(format!(
            "{} more unkeyed changes differ from their keys and {}{}",
            f.differs_total - MAX_LINES,
            if ask.skip_existing {
                "would not be kept by a new render"
            } else {
                "are not kept by this render"
            },
            listed("differs", ask.job)
        ));
    }
    if f.unchecked_total > 0 {
        warnings.push(summary(f.unchecked_total, &f.reasons, ask.job));
    }
    if !complete {
        warnings.push(format!(
            "stopped after reading {MAX_CURVES} animation curves and drivers ({checked} compared with their keys); the rest were not checked"
        ));
    }
    Ok(Scan {
        data: Some(json!({
            "frame": frame,
            "time": time,
            "time_mapped": mapped,
            "render_frames": frames.describe(),
            "visited": visited.min(MAX_CURVES),
            "checked": checked,
            "muted": muted,
            "driven": driven,
            "differs": f.differs,
            "differs_total": f.differs_total,
            "unchecked": f.unchecked,
            "unchecked_total": f.unchecked_total,
            "viewpoint_cameras": skipped,
            "complete": complete,
            "covered": complete && f.unchecked_total == 0,
            "scope": "objects in the scene, their data and shape keys; the active action of each",
        })),
        warnings,
    })
}

fn line(d: &Value, ask: Ask) -> String {
    let frames = ask.frames;
    let id = d["id"].as_str().unwrap_or("?");
    let kind = match d["id_type"].as_str().unwrap_or("") {
        "" => "ID".to_string(),
        t => {
            let mut s = t.to_lowercase();
            s[..1].make_ascii_uppercase();
            s
        }
    };
    let objects: Vec<&str> = d["objects"]
        .as_array()
        .map(|a| a.iter().filter_map(|o| o.as_str()).collect())
        .unwrap_or_default();
    let more = d["object_count"]
        .as_u64()
        .map(|n| format!(" and {} more", n as usize - objects.len()))
        .unwrap_or_default();
    let owner = if kind == "Object" || objects.is_empty() {
        String::new()
    } else {
        format!(" (object \"{}\"{more})", objects.join("\", \""))
    };
    let path = d["data_path"].as_str().unwrap_or("");
    // Array properties name their element; single values have no index.
    let index = d["index"]
        .as_i64()
        .map(|i| format!("[{i}]"))
        .unwrap_or_default();
    let at = d["frame"].as_f64().unwrap_or(0.0);
    let time = d["time"].as_f64().unwrap_or(at);
    let mut frame = num(at);
    if (time - at).abs() > 1e-6 {
        frame = format!("{frame} (animation time {})", num(time));
    }
    let (now, keyed) = (show(&d["current"]), show(&d["keyed"]));
    let limits = if path.ends_with("\"]") {
        ", before any limit set on this custom property"
    } else {
        ""
    };
    if d["effect"] != "not_rendered" {
        let render = if ask.skip_existing {
            "a new render would use"
        } else {
            "the render uses"
        };
        return format!(
            "{kind} \"{id}\"{owner}: {path}{index} is {now} here, but its keyed animation gives {keyed} at frame {frame}{limits}; {render} the keyed value (insert a key to render this one)"
        );
    }
    let render = if ask.skip_existing {
        format!("a new render of {} would use", frames.describe())
    } else {
        format!("rendering {} uses", frames.describe())
    };
    let there = match (frames, d["keyed_at_render"].is_null()) {
        (Frames::Still(_), false) => {
            format!("{render} the keys there ({})", show(&d["keyed_at_render"]))
        }
        (Frames::Still(_), true) => format!("{render} its keys there"),
        _ => format!("{render} the keys of each frame"),
    };
    format!(
        "{kind} \"{id}\"{owner}: {path}{index} is {now} at frame {frame} without a key (its keys give {keyed} there{limits}); {there}, not this edit (a frame change discards unkeyed edits; insert a key to keep it)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_frames_are_whole_scene_frames() {
        assert!(Frames::Current.includes(7, 0.5));
        assert!(Frames::Still(10).includes(10, 0.0));
        assert!(!Frames::Still(10).includes(10, 0.5));
        assert!(!Frames::Still(10).includes(5, 0.0));
        let r = Frames::Range([-4, 8, 3]);
        assert!(r.includes(-4, 0.0) && r.includes(2, 0.0) && r.includes(8, 0.0));
        assert!(!r.includes(3, 0.0) && !r.includes(11, 0.0) && !r.includes(2, 0.25));
        assert_eq!(Frames::Range([5, 5, 1]).describe(), "frame 5");
        assert_eq!(Frames::Range([1, 9, 2]).describe(), "frames 1-9 (every 2)");
    }

    #[test]
    fn integers_and_booleans_compare_as_blender_writes_them() {
        assert!(!differs(3.0, 3.4, Kind::Int) && differs(3.0, 3.6, Kind::Int));
        assert!(!differs(1.0, 0.6, Kind::Bool) && differs(1.0, 0.4, Kind::Bool));
        assert!(!differs(1000.0, 1000.05, Kind::Float) && differs(0.0, 0.001, Kind::Float));
    }

    fn ask(frames: Frames) -> Ask {
        Ask {
            frames,
            skip_existing: false,
            job: false,
        }
    }

    fn entry(effect: &str, time: f64, keyed_at_render: Value) -> Value {
        json!({"id": "Rig", "id_type": "OBJECT", "objects": ["Rig"], "data_path": "location",
               "index": 1, "frame": 5.0, "time": time, "current": 2.0, "keyed": 1.0,
               "effect": effect, "keyed_at_render": keyed_at_render})
    }

    #[test]
    fn lines_name_mapped_time_and_predict_only_unmapped_frames() {
        let l = line(
            &entry("rendered_keyed", 2.5, Value::Null),
            ask(Frames::Current),
        );
        assert!(
            l.contains("gives 1 at frame 5 (animation time 2.5); the render uses"),
            "{l}"
        );
        let l = line(
            &entry("not_rendered", 5.0, json!(4.0)),
            ask(Frames::Still(10)),
        );
        assert!(l.contains("at frame 5 without a key (its keys give 1 there); rendering frame 10 uses the keys there (4), not this edit"), "{l}");
        let l = line(
            &entry("not_rendered", 2.5, Value::Null),
            ask(Frames::Still(10)),
        );
        assert!(
            l.contains("rendering frame 10 uses its keys there, not this edit"),
            "{l}"
        );
        assert!(!l.contains("reset in the scene"), "{l}");
        let l = line(
            &entry("not_rendered", 5.0, Value::Null),
            ask(Frames::Range([10, 11, 1])),
        );
        assert!(
            l.contains("rendering frames 10-11 uses the keys of each frame, not this edit"),
            "{l}"
        );
    }

    #[test]
    fn paths_split_before_anything_is_read() {
        assert_eq!(steps("location"), (vec![], Ok(("", "location"))));
        assert_eq!(
            steps("pose.bones[\"a].\\\"b\"].grp.v"),
            (
                vec![
                    ("", "pose"),
                    ("pose", "bones"),
                    ("pose.bones[\"a].\\\"b\"]", "grp")
                ],
                Ok(("pose.bones[\"a].\\\"b\"].grp", "v"))
            )
        );
        assert_eq!(
            steps("modifiers[\"M\"][\"S\"]"),
            (vec![("", "modifiers")], Err(("modifiers[\"M\"]", "\"S\"")))
        );
        assert_eq!(steps("ptr.v"), (vec![("", "ptr")], Ok(("ptr", "v"))));
        assert_eq!(steps("[\"p\"]"), (vec![], Err(("", "\"p\""))));
        assert_eq!(steps("vec[0]"), (vec![("", "vec")], Err(("vec", "0"))));
    }

    #[test]
    fn the_summary_is_one_bucket_per_kind() {
        let mut r = BTreeMap::new();
        r.insert("action blended over NLA", 300);
        r.insert("NLA", 1);
        let s = summary(301, &r, false);
        assert_eq!(
            s,
            "301 animated channel(s) or datablock(s) could not be compared with their keys: 1 x NLA, 300 x action blended over NLA (keyed_pose.unchecked lists up to 200)"
        );
        assert!(summary(301, &r, true).ends_with("300 x action blended over NLA"));
    }
}
