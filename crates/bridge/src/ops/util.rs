//! Helpers shared by the structured tools.

use crate::error::{OpErr, describe, invalid};
use crate::kwargs;
use crate::px::{Obj, Px, bpy};
use pyo3::prelude::*;
use std::collections::{HashMap, HashSet};

/// Recomputes world matrices after data-level changes.
pub fn update(py: Python<'_>) {
    let _ = bpy(py).and_then(|b| b.path("context.view_layer")?.call_method0("update"));
}

/// Leaves edit, sculpt or paint mode: the structured tools work on object data.
pub fn object_mode(py: Python<'_>) -> Result<(), OpErr> {
    let bpy = bpy(py)?;
    let mode: String = bpy.path("context.mode")?.extract()?;
    if mode != "OBJECT" {
        bpy.path("ops.object.mode_set")?
            .call((), Some(&kwargs!(py, "mode" => "OBJECT")))
            .map_err(|e| invalid(format!("could not leave {mode} mode: {}", describe(py, &e))))?;
    }
    Ok(())
}

pub fn mode_set(py: Python<'_>, mode: &str) -> Result<(), OpErr> {
    bpy(py)?
        .path("ops.object.mode_set")?
        .call((), Some(&kwargs!(py, "mode" => mode)))
        .map_err(|e| invalid(format!("could not enter {mode} mode: {}", describe(py, &e))))?;
    Ok(())
}

fn is_selected(o: &Obj<'_>) -> bool {
    o.call_method0("select_get")
        .and_then(|s| s.is_truthy())
        .unwrap_or(false)
}

/// The selection as it was before select_only, to put back afterwards.
pub struct Selection<'py> {
    objects: Obj<'py>,
    selected: Vec<Obj<'py>>,
    active: Obj<'py>,
}

/// Selects exactly these objects and makes the first one active, which is
/// what operators act on.
pub fn select_only<'py>(py: Python<'py>, objs: &[Obj<'py>]) -> Result<Selection<'py>, OpErr> {
    let objects = bpy(py)?.path("context.view_layer.objects")?;
    let active = objects.g("active")?;
    let mut selected = Vec::new();
    for o in objects.each()? {
        if is_selected(&o) {
            let _ = o.call_method1("select_set", (false,));
            selected.push(o);
        }
    }
    let saved = Selection {
        active,
        objects: objects.clone(),
        selected,
    };
    for o in objs {
        let ok = o.call_method1("select_set", (true,)).is_ok() && is_selected(o);
        if !ok {
            let name = o.string("name").unwrap_or_default();
            saved.restore();
            return Err(invalid(format!(
                "'{name}' is hidden or not in the active view layer, so operators cannot act on it; make it visible first"
            )));
        }
    }
    if let Some(first) = objs.first()
        && let Err(err) = objects.setattr("active", first)
    {
        saved.restore();
        return Err(err.into());
    }
    Ok(saved)
}

impl Selection<'_> {
    /// Puts the earlier selection back. Objects that no longer exist are skipped.
    pub fn restore(self) {
        if let Ok(all) = self.objects.each() {
            for o in all {
                let _ = o.call_method1("select_set", (false,));
            }
        }
        for o in &self.selected {
            let _ = o.call_method1("select_set", (true,));
        }
        // A removed object raises on access: then leave the active one alone.
        if self.active.is_none() || self.active.getattr("name").is_ok() {
            let _ = self.objects.setattr("active", &self.active);
        }
    }
}

pub fn matrix(o: &Obj<'_>) -> PyResult<Vec<Vec<f64>>> {
    o.g("matrix_world")?.extract()
}

pub fn translation(o: &Obj<'_>) -> PyResult<[f64; 3]> {
    let m = matrix(o)?;
    Ok([m[0][3], m[1][3], m[2][3]])
}

/// The collection with this name, created under the scene collection if missing.
pub fn ensure_collection<'py>(py: Python<'py>, name: &str) -> PyResult<Obj<'py>> {
    let bpy = bpy(py)?;
    let scene_coll = bpy.path("context.scene.collection")?;
    if name == scene_coll.string("name")? {
        return Ok(scene_coll);
    }
    let colls = bpy.path("data.collections")?;
    let found = colls.call_method1("get", (name,))?;
    if !found.is_none() {
        return Ok(found);
    }
    let made = colls.call_method1("new", (name,))?;
    scene_coll.g("children")?.call_method1("link", (&made,))?;
    Ok(made)
}

/// The collections a move leaves an object in: the ones that make up a
/// scene's physics world are not how the object is organised.
fn physics_collections(py: Python<'_>) -> PyResult<HashSet<usize>> {
    let mut out = HashSet::new();
    for scene in bpy(py)?.path("data.scenes")?.each()? {
        if let Some(world) = scene.opt("rigidbody_world")? {
            for attr in ["collection", "constraints"] {
                if let Some(c) = world.opt(attr)? {
                    out.insert(pointer(&c)?);
                }
            }
        }
    }
    Ok(out)
}

fn link_once(coll: &Obj<'_>, o: &Obj<'_>) -> PyResult<()> {
    let objects = coll.g("objects")?;
    if !objects.contains(o.string("name")?)? {
        objects.call_method1("link", (o,))?;
    }
    Ok(())
}

/// Moves an object so that it is in this collection only.
pub fn move_to_collection(o: &Obj<'_>, coll: &Obj<'_>) -> PyResult<()> {
    let physics = physics_collections(o.py())?;
    for c in o.g("users_collection")?.each()? {
        if !physics.contains(&pointer(&c)?) {
            c.g("objects")?.call_method1("unlink", (o,))?;
        }
    }
    link_once(coll, o)
}

/// One collection of a [`UsersCollection`] map.
pub struct Holder<'py> {
    pub coll: Obj<'py>,
    pub name: String,
    pub name_full: String,
}

/// The collections that hold each object, in the order `users_collection`
/// lists them: bpy.data.collections, then each scene's master collection.
/// `users_collection` scans every collection on each call, so a loop that
/// reads it per object is O(objects x collections) (minutes on a scene of
/// 20,000 objects); this map reads every collection once per call.
/// Valid until collections are added, removed or relinked, except that
/// moving or unlinking an object leaves the other objects' entries right.
pub struct UsersCollection<'py> {
    holders: Vec<Holder<'py>>,
    of: HashMap<usize, Vec<u32>>,
    physics: HashSet<usize>,
}

/// The address of a Blender struct, unique while it lives.
pub fn pointer(o: &Obj<'_>) -> PyResult<usize> {
    o.call_method0("as_pointer")?.extract()
}

impl<'py> UsersCollection<'py> {
    pub fn new(py: Python<'py>) -> PyResult<Self> {
        let data = bpy(py)?.g("data")?;
        let mut colls = data.g("collections")?.each()?;
        for scene in data.g("scenes")?.each()? {
            colls.push(scene.g("collection")?);
        }
        let mut holders = Vec::with_capacity(colls.len());
        let mut of: HashMap<usize, Vec<u32>> = HashMap::new();
        for (at, coll) in colls.into_iter().enumerate() {
            for o in coll.g("objects")?.try_iter()? {
                of.entry(pointer(&o?)?).or_default().push(at as u32);
            }
            holders.push(Holder {
                name: coll.string("name")?,
                name_full: coll.string("name_full")?,
                coll,
            });
        }
        let physics = physics_collections(py)?;
        Ok(Self {
            holders,
            of,
            physics,
        })
    }

    /// The collections that hold `o` (none for an object in no collection).
    pub fn of(&self, o: &Obj<'_>) -> PyResult<Vec<&Holder<'py>>> {
        Ok(self
            .of
            .get(&pointer(o)?)
            .map(|at| at.iter().map(|i| &self.holders[*i as usize]).collect())
            .unwrap_or_default())
    }

    /// The names of the collections that hold `o`.
    pub fn names(&self, o: &Obj<'_>) -> PyResult<Vec<String>> {
        Ok(self.of(o)?.iter().map(|h| h.name.clone()).collect())
    }

    /// move_to_collection, with this map instead of users_collection.
    pub fn move_to(&self, o: &Obj<'_>, coll: &Obj<'_>) -> PyResult<()> {
        for h in self.of(o)? {
            if !self.physics.contains(&pointer(&h.coll)?) {
                h.coll.g("objects")?.call_method1("unlink", (o,))?;
            }
        }
        link_once(coll, o)
    }
}

/// Sets or clears the parent without moving the child in world space.
/// World matrices must be current (call update first).
pub fn set_parent<'py>(child: &Obj<'py>, parent: Option<&Obj<'py>>) -> Result<(), OpErr> {
    let py = child.py();
    let world = child.g("matrix_world")?.call_method0("copy")?;
    match parent {
        Some(p) => {
            child.setattr("parent", p)?;
            let now = child.g("parent")?;
            if now.is_none() || now.string("name")? != p.string("name")? {
                return Err(invalid(format!(
                    "cannot parent '{}' to '{}' (that would make a loop)",
                    child.string("name")?,
                    p.string("name")?
                )));
            }
            child.setattr(
                "matrix_parent_inverse",
                p.g("matrix_world")?.call_method0("inverted")?,
            )?;
        }
        None => child.setattr("parent", py.None())?,
    }
    child.setattr("matrix_world", world)?;
    Ok(())
}

/// Removes datablocks nothing uses any more.
pub fn remove_orphans(py: Python<'_>, ids: Vec<Obj<'_>>) {
    let orphans: Vec<&Obj<'_>> = ids
        .iter()
        .filter(|d| d.i("users").is_ok_and(|u| u == 0))
        .collect();
    if !orphans.is_empty() {
        let _ = bpy(py).and_then(|b| b.g("data")?.call_method1("batch_remove", (orphans,)));
    }
}

/// Assigns a material: to one slot, or replacing every slot.
pub fn assign_material(o: &Obj<'_>, material: &Obj<'_>, slot: Option<usize>) -> Result<(), OpErr> {
    let name = o.string("name")?;
    let mats = o
        .opt("data")?
        .and_then(|d| d.getattr("materials").ok())
        .ok_or_else(|| {
            invalid(format!(
                "'{name}' ({}) cannot take a material",
                o.string("type").unwrap_or_default()
            ))
        })?;
    match slot {
        None => {
            mats.call_method0("clear")?;
            mats.call_method1("append", (material,))?;
        }
        Some(i) => {
            // Blender holds at most 32767 slots per object.
            if i >= 32_767 {
                return Err(invalid(format!("slot {i} is out of range (0 to 32766)")));
            }
            while mats.len()? <= i {
                let before = mats.len()?;
                mats.call_method1("append", (o.py().None(),))?;
                if mats.len()? == before {
                    return Err(invalid(format!(
                        "'{name}' cannot hold {} material slots",
                        i + 1
                    )));
                }
            }
            mats.set_item(i, material)?;
        }
    }
    Ok(())
}

/// Users of a datablock that are real objects or materials: a fake user only
/// keeps the data alive and does not make it shared.
pub fn real_users(data: &Obj<'_>) -> PyResult<i64> {
    let users = data.i("users")?;
    let fake = data.b("use_fake_user").unwrap_or(false);
    Ok(users - i64::from(fake))
}

pub fn rad(v: f64) -> f64 {
    v.to_radians()
}

/// Runs `func` of an embedded Python helper module with JSON arguments and
/// returns its result as JSON. The helper raises ValueError for bad
/// arguments, which becomes an Invalid failure with its message; anything
/// else stays a Python error (a cancel stays a cancel).
pub fn py_helper(
    py: Python<'_>,
    module: &std::ffi::CStr,
    func: &str,
    args: &serde_json::Value,
) -> Result<serde_json::Value, OpErr> {
    let scope = pyo3::types::PyDict::new(py);
    py.run(module, Some(&scope), None)?;
    let f = scope
        .get_item(func)?
        .ok_or_else(|| invalid(format!("bridge bug: helper '{func}' is missing")))?;
    let out = f.call1((crate::px::json_to_py(py, args)?,)).map_err(|e| {
        if e.is_instance_of::<pyo3::exceptions::PyValueError>(py) {
            invalid(e.value(py).str().map(|s| s.to_string()).unwrap_or_default())
        } else {
            OpErr::Py(e)
        }
    })?;
    let text: String = py
        .import("json")?
        .call_method1("dumps", (out,))?
        .extract()?;
    serde_json::from_str(&text).map_err(|e| invalid(format!("bridge bug: helper '{func}': {e}")))
}

/// An embedded Python source as the C string `py.run` takes.
#[macro_export]
macro_rules! py_source {
    ($file:literal) => {
        match std::ffi::CStr::from_bytes_with_nul(concat!(include_str!($file), "\0").as_bytes()) {
            Ok(c) => c,
            Err(_) => panic!("embedded Python must not contain NUL bytes"),
        }
    };
}
