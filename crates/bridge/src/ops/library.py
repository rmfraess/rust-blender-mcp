# Blender asset library helpers for the assets tool. Every entry point takes
# one dict of arguments, returns JSON-ready data and raises ValueError for
# bad arguments. Catalog files are read and written by the Rust side.
import bpy
import fnmatch
import os

KINDS = {
    "object": "objects",
    "collection": "collections",
    "material": "materials",
    "node_group": "node_groups",
    "world": "worlds",
    "action": "actions",
}
ALIASES = {"node_tree": "node_group", "nodegroup": "node_group", "group": "node_group"}


def kind_of(k):
    k = (k or "").strip().lower().replace(" ", "_")
    k = ALIASES.get(k, k)
    if k.endswith("s") and k[:-1] in KINDS:
        k = k[:-1]
    if k not in KINDS:
        raise ValueError("unknown type '%s' (%s)" % (k, ", ".join(KINDS)))
    return k


def is_glob(name):
    return any(c in name for c in "*?[")


def resolve(targets):
    if not targets:
        raise ValueError("targets is empty: give \"kind:Name\" entries such as \"object:Chair\" or \"collection:Set*\"")
    out = []
    for t in targets:
        if ":" not in t:
            raise ValueError("target '%s' must be kind:Name, e.g. object:Chair or material:Oak*" % t)
        k, name = t.split(":", 1)
        k = kind_of(k)
        coll = getattr(bpy.data, KINDS[k])
        if is_glob(name):
            hits = [i for i in coll if fnmatch.fnmatchcase(i.name.lower(), name.lower())]
        else:
            i = coll.get(name)
            hits = [i] if i is not None else []
        if not hits:
            have = sorted(i.name for i in coll)[:20]
            raise ValueError("no %s matches '%s'. Existing: %s" % (k, name, ", ".join(have) or "none"))
        for i in hits:
            if i.library is not None:
                raise ValueError("%s '%s' is linked from %s; mark it in that file" % (k, i.name, i.library.filepath))
            if not any(i == j for _, j in out):
                out.append((k, i))
    return out


def info(k, i):
    ad = i.asset_data
    return {
        "name": i.name,
        "type": k,
        "catalog_id": ad.catalog_id if ad else None,
        "tags": [t.name for t in ad.tags] if ad else [],
        "description": ad.description if ad else "",
        "author": ad.author if ad else "",
    }


def mark(a):
    found = resolve(a.get("targets") or [])
    preview = a.get("preview")
    preview = True if preview is None else bool(preview)
    out = []
    for k, i in found:
        was = i.asset_data is not None
        i.asset_mark()
        ad = i.asset_data
        if ad is None:
            raise ValueError("%s '%s' cannot be an asset" % (k, i.name))
        if a.get("catalog_id"):
            ad.catalog_id = a["catalog_id"]
        if a.get("description") is not None:
            ad.description = a["description"]
        if a.get("author") is not None:
            ad.author = a["author"]
        for tag in a.get("tags") or []:
            ad.tags.new(tag, skip_if_exists=True)
        previewed = False
        if preview:
            try:
                i.asset_generate_preview()
                previewed = True
            except Exception:
                previewed = False
        d = info(k, i)
        d["was_asset"] = was
        d["preview"] = previewed
        out.append(d)
    return out


def unmark(a):
    out = []
    for k, i in resolve(a.get("targets") or []):
        was = i.asset_data is not None
        if was:
            i.asset_clear()
        out.append({"name": i.name, "type": k, "was_asset": was})
    return out


def local_assets(a):
    """Assets of the open file: what catalogs reports per catalog."""
    out = []
    for k, attr in KINDS.items():
        for i in getattr(bpy.data, attr):
            if i.asset_data is not None and i.library is None:
                out.append(info(k, i))
    return out


def same_file(a, b):
    try:
        return os.path.samefile(a, b)
    except OSError:
        return False


def kinds_of(a):
    return [kind_of(a["id_type"])] if a.get("id_type") else list(KINDS)


def inspect_file(a):
    path = os.path.abspath(bpy.path.abspath(a["path"]))
    if not os.path.isfile(path):
        raise ValueError("file not found: %s" % path)
    kinds = kinds_of(a)
    if bpy.data.filepath and same_file(bpy.data.filepath, path):
        return [d for d in local_assets(a) if d["type"] in kinds]
    out = []
    with bpy.data.temp_data() as td:
        with td.libraries.load(path, link=True, assets_only=True) as (src, dst):
            for k in kinds:
                setattr(dst, KINDS[k], list(getattr(src, KINDS[k])))
        for k in kinds:
            out += [info(k, x) for x in getattr(dst, KINDS[k]) if x is not None]
        # Nothing may point into the temporary data once it is freed.
        del src, dst
    return out


def import_asset(a):
    path = os.path.abspath(bpy.path.abspath(a.get("path") or ""))
    name = a.get("name")
    if not a.get("path") or not os.path.isfile(path):
        raise ValueError("import_asset needs path: an existing .blend (got '%s')" % (a.get("path") or ""))
    if not name:
        raise ValueError("import_asset needs name: the asset to bring in (inspect_file lists them)")
    if bpy.data.filepath and same_file(bpy.data.filepath, path):
        raise ValueError("%s is the open file: its assets are already here" % path)
    link = bool(a.get("link"))
    kinds = kinds_of(a)
    with bpy.data.libraries.load(path, link=False, assets_only=True) as (src, _dst):
        listed = {k: list(getattr(src, KINDS[k])) for k in kinds}
    found = [k for k in kinds if name in listed[k]]
    if not found:
        near = sorted(n for k in kinds for n in listed[k])[:30]
        raise ValueError("no asset '%s' in %s%s. Assets: %s" % (
            name, path, " of type " + kinds[0] if a.get("id_type") else "", ", ".join(near) or "none"))
    if len(found) > 1:
        raise ValueError("'%s' is an asset of several types (%s); pass type" % (name, ", ".join(found)))
    k = found[0]
    attr = KINDS[k]
    before = set(i.as_pointer() for i in getattr(bpy.data, attr))
    with bpy.data.libraries.load(path, link=link, assets_only=True, clear_asset_data=not link) as (src, dst):
        setattr(dst, attr, [name])
    got = [i for i in getattr(dst, attr) if i is not None]
    if not got:
        raise ValueError("Blender could not load %s '%s' from %s" % (k, name, path))
    item = got[0]
    reused = item.as_pointer() in before
    target = bpy.context.scene.collection
    if a.get("collection"):
        target = bpy.data.collections.get(a["collection"])
        if target is None:
            target = bpy.data.collections.new(a["collection"])
            bpy.context.scene.collection.children.link(target)
    out = {"name": item.name, "type": k, "linked": item.library is not None, "reused": reused,
           "collection": target.name}
    if a.get("instance") and k != "collection":
        raise ValueError("as_instance=true needs a collection asset; '%s' is a %s" % (name, k))
    if k == "object":
        if item.name not in target.objects:
            target.objects.link(item)
    elif k == "collection":
        if a.get("instance"):
            empty = bpy.data.objects.new(item.name, None)
            empty.instance_type = "COLLECTION"
            empty.instance_collection = item
            target.objects.link(empty)
            out["instance"] = empty.name
        elif item.name not in target.children:
            target.children.link(item)
        out["objects"] = len(item.all_objects)
    return out
