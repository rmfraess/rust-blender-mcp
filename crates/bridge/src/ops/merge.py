# Helpers for file action=merge: read the collections of a .blend without
# opening it, and bring planned collections into the open scene.
import bpy
import os


def same_file(a, b):
    try:
        return os.path.samefile(a, b)
    except OSError:
        return False


def list_collections(a):
    """Collection names of a file and whether each sits inside another."""
    path = os.path.abspath(bpy.path.abspath(a["path"]))
    if not os.path.isfile(path):
        raise ValueError("source not found: %s" % path)
    if bpy.data.filepath and same_file(bpy.data.filepath, path):
        raise ValueError("%s is the open file; merge brings in other files" % path)
    out = []
    with bpy.data.temp_data() as td:
        with td.libraries.load(path, link=True) as (src, dst):
            dst.collections = list(src.collections)
        loaded = [c for c in dst.collections if c is not None]
        children = set()
        for c in loaded:
            for ch in c.children:
                children.add(ch.name)
        out = [{"name": c.name, "top": c.name not in children, "objects": len(c.all_objects)} for c in loaded]
        del src, dst, loaded
    return out


def local_collections(a):
    return [c.name for c in bpy.data.collections if c.library is None]


def remove_collection(name):
    """Removes a local collection, its child collections and the objects
    that live only inside them. Returns how many objects went."""
    coll = bpy.data.collections.get(name)
    if coll is None or coll.library is not None:
        return 0
    tree = [coll]
    i = 0
    while i < len(tree):
        for ch in tree[i].children:
            if ch.library is None and ch not in tree:
                tree.append(ch)
        i += 1
    inside = set(c.name for c in tree)
    objs = [o for o in coll.all_objects
            if all(uc.name in inside for uc in o.users_collection)]
    n = len(objs)
    for o in objs:
        bpy.data.objects.remove(o)
    for c in reversed(tree):
        bpy.data.collections.remove(c)
    return n


def execute(a):
    target = bpy.context.scene.collection
    if a.get("collection"):
        target = bpy.data.collections.get(a["collection"])
        if target is None:
            target = bpy.data.collections.new(a["collection"])
            bpy.context.scene.collection.children.link(target)
    report = []
    removed = {}
    for name in a.get("replace") or []:
        removed[name] = remove_collection(name)
    for src_plan in a["sources"]:
        bring = src_plan["bring"]
        if not bring:
            continue
        path = src_plan["path"]
        link = src_plan["mode"] == "link"
        with bpy.data.libraries.load(path, link=link) as (src, dst):
            dst.collections = [b["name"] for b in bring]
        for b, coll in zip(bring, dst.collections):
            entry = {"source": path, "name": b["name"], "mode": src_plan["mode"], "action": b["action"]}
            if coll is None:
                entry["error"] = "Blender could not load it"
                report.append(entry)
                continue
            if not link and coll.name != b["as"]:
                coll.name = b["as"]
            if coll.name not in target.children:
                target.children.link(coll)
            entry["as"] = coll.name
            entry["objects"] = len(coll.all_objects)
            if b["name"] in removed:
                entry["replaced_objects"] = removed[b["name"]]
            report.append(entry)
    return {"target": target.name, "brought": report, "removed": removed}
