# object action=swap_prototype: change what collection-instance empties and
# Geometry Nodes instancers instance.
import bpy
import fnmatch

SOCKETS = {"NodeSocketObject": "object", "NodeSocketCollection": "collection"}


def matches(name, pattern):
    return pattern is None or fnmatch.fnmatchcase(name.lower(), pattern.lower())


def count(table, name):
    table[name] = table.get(name, 0) + 1


def input_slot(m, ident):
    """Blender 5.2+ keeps Geometry Nodes input values in
    modifier.properties.inputs; older versions as ID properties."""
    values = getattr(getattr(m, "properties", None), "inputs", None)
    if values is not None:
        return getattr(values, ident, None)
    return None


def get_input(m, ident):
    slot = input_slot(m, ident)
    if slot is not None:
        return slot.value
    try:
        return m[ident]
    except (KeyError, TypeError):
        return None


def set_input(m, ident, value):
    slot = input_slot(m, ident)
    if slot is not None:
        slot.value = value
    else:
        m[ident] = value


def run(a):
    proto = a.get("prototype")
    if not proto:
        raise ValueError("swap_prototype needs prototype: the collection (or object) to instance instead")
    new_coll = bpy.data.collections.get(proto)
    new_obj = bpy.data.objects.get(proto)
    if new_coll is None and new_obj is None:
        have = sorted(c.name for c in bpy.data.collections)[:30]
        raise ValueError("no collection or object named '%s'. Collections: %s" % (proto, ", ".join(have) or "none"))
    frm = a.get("from_prototype")
    socket = a.get("socket")
    dry = bool(a.get("dry_run"))
    before, after = {}, {}
    changes, skipped = [], []
    socket_seen = False
    for name in a["objects"]:
        o = bpy.data.objects[name]
        if o.instance_type == "COLLECTION" and o.instance_collection is not None and socket is None:
            cur = o.instance_collection
            count(before, cur.name)
            target = cur
            if not matches(cur.name, frm):
                pass
            elif new_coll is None:
                skipped.append({"object": o.name, "reason": "instances a collection, but '%s' is an object" % proto})
            elif cur != new_coll:
                if o.name in new_coll.all_objects:
                    raise ValueError("'%s' is inside '%s': instancing it would make a loop" % (o.name, new_coll.name))
                changes.append({"object": o.name, "kind": "collection_instance", "from": cur.name, "to": new_coll.name})
                target = new_coll
                if not dry:
                    o.instance_collection = new_coll
            count(after, target.name)
        for m in o.modifiers:
            if m.type != "NODES" or m.node_group is None:
                continue
            for item in m.node_group.interface.items_tree:
                if getattr(item, "item_type", "") != "SOCKET" or item.in_out != "INPUT":
                    continue
                kind = SOCKETS.get(item.socket_type)
                if kind is None:
                    continue
                if socket is not None and socket not in (item.name, item.identifier):
                    continue
                socket_seen = True
                cur = get_input(m, item.identifier)
                cur_name = cur.name if cur is not None else None
                label = "%s.%s" % (m.name, item.name)
                if cur_name is not None:
                    count(before, cur_name)
                target = cur_name
                want = new_coll if kind == "collection" else new_obj
                if (cur_name is not None and not matches(cur_name, frm)) or (cur_name is None and frm is not None):
                    pass
                elif want is None:
                    skipped.append({"object": o.name, "input": label,
                                    "reason": "takes a %s, and there is no %s named '%s'" % (kind, kind, proto)})
                elif cur != want:
                    if kind == "object" and want == o:
                        raise ValueError("'%s' cannot instance itself through %s" % (o.name, label))
                    changes.append({"object": o.name, "kind": "geometry_nodes", "input": label,
                                    "from": cur_name, "to": want.name})
                    target = want.name
                    if not dry:
                        set_input(m, item.identifier, want)
                        o.update_tag()
                if target is not None:
                    count(after, target)
    if socket is not None and not socket_seen:
        raise ValueError("no Geometry Nodes Object or Collection input named '%s' on these objects" % socket)
    return {"dry_run": dry, "changes": changes, "skipped": skipped,
            "before": before, "after": after, "prototype": proto}
