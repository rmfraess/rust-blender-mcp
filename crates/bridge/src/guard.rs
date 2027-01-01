//! Guarded exec policy: a restricted builtins table and import hook enforced
//! at run time inside Blender, plus a static pass over the AST that gives
//! early, readable errors. It limits what a script can be talked into doing;
//! it is not a sandbox against a determined attacker.

use crate::px::{Obj, Px};
use pyo3::exceptions::PyAttributeError;
use pyo3::exceptions::{PyImportError, PyPermissionError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyTuple};
use std::sync::OnceLock;

/// Objects resolved before any script runs: inside a guarded frame even our
/// own imports would go through the guarded import hook.
struct Real {
    import: Py<PyAny>,
    os_stub: Py<PyAny>,
    path_stub: Py<PyAny>,
}

static REAL: OnceLock<Real> = OnceLock::new();

fn real(py: Python<'_>) -> PyResult<&'static Real> {
    if let Some(r) = REAL.get() {
        return Ok(r);
    }
    let module_type = py.import("types")?.getattr("ModuleType")?;
    let stub = module_type.call1(("os",))?;
    let path_stub = module_type.call1(("os.path",))?;
    let os = py.import("os")?;
    let path = os.getattr("path")?;
    // Only string handling: no environment lookup and no disk probing.
    for attr in [
        "join", "basename", "dirname", "split", "splitext", "normpath", "isabs", "sep", "altsep",
        "pathsep", "curdir", "pardir", "extsep",
    ] {
        path_stub.setattr(attr, path.getattr(attr)?)?;
    }
    for attr in [
        "sep", "altsep", "pathsep", "linesep", "curdir", "pardir", "extsep",
    ] {
        stub.setattr(attr, os.getattr(attr)?)?;
    }
    stub.setattr("path", &path_stub)?;
    let import = py.import("builtins")?.getattr("__import__")?;
    Ok(REAL.get_or_init(|| Real {
        import: import.unbind(),
        os_stub: stub.unbind(),
        path_stub: path_stub.unbind(),
    }))
}

pub const ALLOWED_MODULES: &[&str] = &[
    "bpy",
    "bmesh",
    "mathutils",
    "bpy_extras",
    "bl_math",
    "gpu",
    "gpu_extras",
    "blf",
    "idprop",
    "numpy",
    "math",
    "cmath",
    "random",
    "itertools",
    "functools",
    "operator",
    "collections",
    "dataclasses",
    "typing",
    "enum",
    "json",
    "re",
    "string",
    "textwrap",
    "time",
    "datetime",
    "copy",
    "colorsys",
    "statistics",
    "fractions",
    "decimal",
    "heapq",
    "bisect",
    "array",
    "struct",
    "hashlib",
    "base64",
    "uuid",
    "abc",
    "contextlib",
    "os",
];

const DENY_NAMES: &[&str] = &[
    "eval",
    "exec",
    "compile",
    "__import__",
    "open",
    "input",
    "breakpoint",
    "globals",
    "locals",
    "vars",
    "help",
    "exit",
    "quit",
    "__builtins__",
    "__loader__",
    "__spec__",
];

/// Attribute names refused on any object: module handles that leak out of
/// allowed modules, code-execution and persistence hooks, and operators that
/// open, reset, save or run files, open URLs, install add-ons or quit Blender.
const DENY_ATTRS: &[&str] = &[
    "os",
    "sys",
    "subprocess",
    "importlib",
    "builtins",
    "ctypes",
    "socket",
    "shutil",
    "nt",
    "posix",
    "pathlib",
    "io",
    "pickle",
    "marshal",
    "runpy",
    "codeop",
    "modules",
    "meta_path",
    "as_module",
    "execfile",
    "driver_namespace",
    "handlers",
    "timers",
    "register_class",
    "unregister_class",
    "load_scripts",
    "python_file_run",
    "run_script",
    "url_open",
    "url_open_preset",
    "path_open",
    "external_operation",
    "quit_blender",
    "addon_install",
    "addon_enable",
    "app_template_install",
    "package_install",
    "package_install_files",
    "repo_add",
    "tofile",
    "fromfile",
    "loadtxt",
    "genfromtxt",
    "open_memmap",
    "ctypeslib",
    "attrgetter",
    "methodcaller",
    "execute_preset",
    "open_mainfile",
    "read_factory_settings",
    "read_homefile",
    "read_factory_userpref",
    "read_userpref",
    "recover_auto_save",
    "recover_last_session",
    "revert_mainfile",
    "save_as_mainfile",
    "save_homefile",
    "save_mainfile",
    "save_userpref",
    "expandvars",
    "expanduser",
    "savetxt",
    "savez",
    "savez_compressed",
    "memmap",
];

/// bpy.ops groups refused wholesale.
const DENY_OP_GROUPS: &[&str] = &["script", "console", "preferences", "extensions", "text"];

const ALLOW_DUNDER: &[&str] = &[
    "__init__",
    "__name__",
    "__doc__",
    "__len__",
    "__repr__",
    "__str__",
    "__post_init__",
];

fn attr_denied(name: &str) -> bool {
    if name.starts_with("__") {
        return !ALLOW_DUNDER.contains(&name);
    }
    DENY_ATTRS.contains(&name)
}

fn module_allowed(name: &str) -> bool {
    let root = name.split('.').next().unwrap_or(name);
    ALLOWED_MODULES.contains(&root) && (root != "os" || name == "os" || name == "os.path")
}

const HINT: &str =
    "Blocked by the guarded exec policy. Restart the server with --exec full to lift it.";

fn line_of(node: &Obj<'_>) -> String {
    node.i("lineno")
        .map(|l| format!("line {l}: "))
        .unwrap_or_default()
}

/// Static pass over an ast.Module.
pub fn check(py: Python<'_>, tree: &Obj<'_>) -> PyResult<Result<(), String>> {
    let walk = py.import("ast")?.getattr("walk")?.call1((tree,))?;
    for node in walk.try_iter()? {
        let node = node?;
        let problem = match node.type_name().as_str() {
            "Import" => {
                let mut bad = None;
                for alias in node.g("names")?.each()? {
                    let name = alias.string("name")?;
                    if !module_allowed(&name) {
                        bad = Some(format!("import of '{name}' is not allowed"));
                    }
                }
                bad
            }
            "ImportFrom" => {
                let module: Option<String> = node.g("module")?.extract()?;
                let module = module.unwrap_or_default();
                if node.i("level")? > 0 {
                    Some("relative imports are not allowed".to_string())
                } else if !module_allowed(&module) {
                    Some(format!("import from '{module}' is not allowed"))
                } else {
                    let mut bad = None;
                    for alias in node.g("names")?.each()? {
                        let name = alias.string("name")?;
                        if attr_denied(&name) || (module == "os" && name != "path") {
                            bad = Some(format!("'from {module} import {name}' is not allowed"));
                        }
                    }
                    bad
                }
            }
            "Attribute" => {
                let attr = node.string("attr")?;
                let value = node.g("value")?;
                let own = value.type_name() == "Name"
                    && matches!(value.string("id")?.as_str(), "self" | "cls");
                if attr_denied(&attr) {
                    Some(format!("access to '.{attr}' is not allowed"))
                } else if attr.starts_with('_') && !own {
                    Some(format!(
                        "access to private attribute '.{attr}' is not allowed"
                    ))
                } else if DENY_OP_GROUPS.contains(&attr.as_str())
                    && value.type_name() == "Attribute"
                    && value.string("attr")? == "ops"
                {
                    Some(format!("bpy.ops.{attr} operators are not allowed"))
                } else {
                    None
                }
            }
            "MatchClass" => {
                // `case object(_os=o)` reads attributes by name, outside Attribute nodes.
                let mut bad = None;
                for attr in node.g("kwd_attrs")?.each()? {
                    let attr: String = attr.extract()?;
                    if attr_denied(&attr) || attr.starts_with('_') {
                        bad = Some(format!("access to '.{attr}' is not allowed"));
                    }
                }
                bad
            }
            "Name" => {
                let id = node.string("id")?;
                DENY_NAMES
                    .contains(&id.as_str())
                    .then(|| format!("use of '{id}' is not allowed"))
            }
            _ => None,
        };
        if let Some(p) = problem {
            return Ok(Err(format!("{}{p}. {HINT}", line_of(&node))));
        }
    }
    Ok(Ok(()))
}

fn deny(what: String) -> PyErr {
    PyPermissionError::new_err(format!("{what}. {HINT}"))
}

fn check_attr_name(name: &Obj<'_>) -> PyResult<()> {
    if let Ok(s) = name.extract::<String>()
        && (attr_denied(&s) || s.starts_with('_'))
    {
        return Err(deny(format!("access to attribute '{s}' is not allowed")));
    }
    Ok(())
}

#[pyfunction]
#[pyo3(signature = (name, globals=None, locals=None, fromlist=None, level=0))]
fn guarded_import<'py>(
    py: Python<'py>,
    name: String,
    globals: Option<Obj<'py>>,
    locals: Option<Obj<'py>>,
    fromlist: Option<Obj<'py>>,
    level: i32,
) -> PyResult<Obj<'py>> {
    if level != 0 || !module_allowed(&name) {
        return Err(PyImportError::new_err(format!(
            "import of '{name}' is not allowed. {HINT}"
        )));
    }
    let wants_names = fromlist
        .as_ref()
        .is_some_and(|f| f.is_truthy().unwrap_or(false));
    let real = real(py)?;
    if name == "os" || (name == "os.path" && !wants_names) {
        // A stand-in exposing only os.path.
        return Ok(real.os_stub.bind(py).clone());
    }
    if name == "os.path" {
        return Ok(real.path_stub.bind(py).clone());
    }
    if let Some(list) = &fromlist
        && let Ok(iter) = list.try_iter()
    {
        for item in iter {
            check_attr_name(&item?)?;
        }
    }
    let none = py.None().into_bound(py);
    real.import.bind(py).call1((
        name,
        globals.unwrap_or_else(|| none.clone()),
        locals.unwrap_or_else(|| none.clone()),
        fromlist.unwrap_or_else(|| PyTuple::empty(py).into_any()),
        level,
    ))
}

#[pyfunction]
#[pyo3(signature = (obj, name, *default))]
fn guarded_getattr<'py>(
    obj: Obj<'py>,
    name: Obj<'py>,
    default: &Bound<'py, PyTuple>,
) -> PyResult<Obj<'py>> {
    check_attr_name(&name)?;
    let py = obj.py();
    match obj.getattr(name.cast::<pyo3::types::PyString>()?) {
        Err(e) if default.len() == 1 && e.is_instance_of::<PyAttributeError>(py) => {
            default.get_item(0)
        }
        other => other,
    }
}

#[pyfunction]
fn guarded_setattr<'py>(obj: Obj<'py>, name: Obj<'py>, value: Obj<'py>) -> PyResult<()> {
    check_attr_name(&name)?;
    obj.setattr(name.cast::<pyo3::types::PyString>()?, value)
}

#[pyfunction]
fn guarded_delattr<'py>(obj: Obj<'py>, name: Obj<'py>) -> PyResult<()> {
    check_attr_name(&name)?;
    obj.delattr(name.cast::<pyo3::types::PyString>()?)
}

#[pyfunction]
fn guarded_hasattr<'py>(obj: Obj<'py>, name: Obj<'py>) -> PyResult<bool> {
    check_attr_name(&name)?;
    obj.hasattr(name.cast::<pyo3::types::PyString>()?)
}

/// The __builtins__ table handed to guarded scripts.
pub fn builtins(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    let dict = py.import("builtins")?.getattr("__dict__")?;
    let table = dict.call_method0("copy")?.cast_into::<PyDict>()?;
    for name in DENY_NAMES {
        if table.contains(name)? {
            table.del_item(name)?;
        }
    }
    real(py)?;
    table.set_item("__import__", wrap_pyfunction!(guarded_import, py)?)?;
    table.set_item("getattr", wrap_pyfunction!(guarded_getattr, py)?)?;
    table.set_item("setattr", wrap_pyfunction!(guarded_setattr, py)?)?;
    table.set_item("delattr", wrap_pyfunction!(guarded_delattr, py)?)?;
    table.set_item("hasattr", wrap_pyfunction!(guarded_hasattr, py)?)?;
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destructive_wm_operators_are_denied() {
        for name in [
            "open_mainfile",
            "read_factory_userpref",
            "read_userpref",
            "recover_auto_save",
            "recover_last_session",
            "read_factory_settings",
            "read_homefile",
            "revert_mainfile",
            "save_as_mainfile",
            "save_homefile",
            "save_mainfile",
            "save_userpref",
        ] {
            assert!(attr_denied(name), "{name} must be denied");
        }
    }

    #[test]
    fn ordinary_operator_names_stay_allowed() {
        for name in [
            "wm",
            "ops",
            "primitive_cube_add",
            "select_all",
            "transform_apply",
            "redraw_timer",
        ] {
            assert!(!attr_denied(name), "{name} must stay allowed");
        }
    }

    #[test]
    fn dunder_attributes_stay_denied() {
        assert!(attr_denied("__class__"));
        assert!(attr_denied("__globals__"));
        assert!(!attr_denied("__len__"));
    }
}
