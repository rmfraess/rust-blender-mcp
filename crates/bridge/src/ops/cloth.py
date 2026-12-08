# object action=cloth: Cloth modifier with Blender's presets, pinning,
# colliders, a bounded bake and applying one frame's shape.
import bpy
import time

# The values of Blender's own cloth presets (scripts/presets/cloth).
PRESETS = {
    "cotton": dict(quality=5, mass=0.3, tension_stiffness=15, compression_stiffness=15,
                   shear_stiffness=15, bending_stiffness=0.5, tension_damping=5,
                   compression_damping=5, shear_damping=5, air_damping=1.0),
    "silk": dict(quality=5, mass=0.15, tension_stiffness=5, compression_stiffness=5,
                 shear_stiffness=5, bending_stiffness=0.05, tension_damping=0,
                 compression_damping=0, shear_damping=0, air_damping=1.0),
    "denim": dict(quality=12, mass=1.0, tension_stiffness=40, compression_stiffness=40,
                  shear_stiffness=40, bending_stiffness=10, tension_damping=25,
                  compression_damping=25, shear_damping=25, air_damping=1.0),
    "leather": dict(quality=15, mass=0.4, tension_stiffness=80, compression_stiffness=80,
                    shear_stiffness=80, bending_stiffness=150, tension_damping=25,
                    compression_damping=25, shear_damping=25, air_damping=1.0),
    "rubber": dict(quality=7, mass=3.0, tension_stiffness=15, compression_stiffness=15,
                   shear_stiffness=15, bending_stiffness=25, tension_damping=25,
                   compression_damping=25, shear_damping=25, air_damping=1.0),
}
SHOWN = ["quality", "mass", "tension_stiffness", "compression_stiffness", "shear_stiffness",
         "bending_stiffness", "air_damping"]
PIN_GROUP = "Pin"


def rna_names(struct):
    return [p.identifier for p in struct.bl_rna.properties
            if not p.is_readonly and p.identifier != "rna_type"]


def set_value(m, key, value):
    for holder in (m.settings, m.collision_settings):
        if key in rna_names(holder):
            try:
                setattr(holder, key, value)
            except (TypeError, ValueError) as e:
                raise ValueError("options.%s: %s" % (key, e))
            return
    raise ValueError("options.%s is not a cloth or cloth collision setting. Settings: %s" % (
        key, ", ".join(sorted(rna_names(m.settings) + rna_names(m.collision_settings)))))


def pin(o, spec):
    """Fills the pin group and returns (group name, pinned vertex count)."""
    me = o.data
    if isinstance(spec, str) and spec.strip().lower() != "selection":
        g = o.vertex_groups.get(spec)
        if g is None:
            raise ValueError("'%s' has no vertex group '%s'. Groups: %s" % (
                o.name, spec, ", ".join(v.name for v in o.vertex_groups) or "none"))
        n = 0
        for v in me.vertices:
            for ge in v.groups:
                if ge.group == g.index and ge.weight > 0:
                    n += 1
        return g.name, n
    if isinstance(spec, str):
        idx = [v.index for v in me.vertices if v.select]
    elif isinstance(spec, dict) and "above_z" in spec:
        z = float(spec["above_z"])
        mw = o.matrix_world
        idx = [v.index for v in me.vertices if (mw @ v.co).z >= z]
    else:
        raise ValueError("pin must be a vertex group name, \"selection\" or {\"above_z\": metres}")
    g = o.vertex_groups.get(PIN_GROUP)
    if g is not None:
        o.vertex_groups.remove(g)
    g = o.vertex_groups.new(name=PIN_GROUP)
    if idx:
        g.add(idx, 1.0, "REPLACE")
    return g.name, len(idx)


def bounds_z(o):
    dg = bpy.context.evaluated_depsgraph_get()
    ev = o.evaluated_get(dg)
    me = ev.to_mesh()
    mw = ev.matrix_world
    zs = [(mw @ v.co).z for v in me.vertices]
    ev.to_mesh_clear()
    return [round(min(zs), 4), round(max(zs), 4)] if zs else None


def run(a):
    scene = bpy.context.scene
    preset = a.get("preset")
    if preset is not None:
        preset = preset.strip().lower()
        if preset not in PRESETS:
            raise ValueError("unknown preset '%s' (%s)" % (preset, ", ".join(PRESETS)))
    frames = a.get("frames")
    max_frames = a["max_frames"]
    if frames is not None:
        start, end = int(frames[0]), int(frames[1])
        if end < start:
            raise ValueError("frames must be [start, end] with end >= start")
        if end - start + 1 > max_frames:
            raise ValueError("frames spans %d frames; at most %d can be simulated in one call" % (
                end - start + 1, max_frames))
    apply_at = a.get("apply_at_frame")
    objs = [bpy.data.objects[n] for n in a["objects"]]
    for o in objs:
        if o.type != "MESH":
            raise ValueError("'%s' is a %s; cloth needs a mesh" % (o.name, o.type))
    colliders = []
    for n in a.get("colliders") or []:
        c = bpy.data.objects[n]
        if c.type != "MESH":
            raise ValueError("collider '%s' is a %s; colliders must be meshes" % (n, c.type))
        if c in objs:
            raise ValueError("'%s' cannot be both cloth and collider" % n)
        added = False
        if not any(m.type == "COLLISION" for m in c.modifiers):
            c.modifiers.new("Collision", "COLLISION")
            added = True
        colliders.append({"object": c.name, "added": added})
    frame_before = scene.frame_current
    out = []
    for o in objs:
        m = next((m for m in o.modifiers if m.type == "CLOTH"), None)
        created = m is None
        if created:
            m = o.modifiers.new("Cloth", "CLOTH")
        if preset:
            for k, v in PRESETS[preset].items():
                setattr(m.settings, k, v)
        for k, v in (a.get("options") or {}).items():
            set_value(m, k, v)
        entry = {"object": o.name, "modifier": m.name, "created": created, "preset": preset}
        if a.get("pin") is not None:
            group, count = pin(o, a["pin"])
            m.settings.vertex_group_mass = group
            entry["pin"] = {"vertex_group": group, "vertices": count}
            if count == 0:
                entry["warnings"] = ["the pin group is empty: nothing is held in place"]
        pc = m.point_cache
        if frames is not None:
            # Keep start <= end while moving the range.
            pc.frame_start = min(start, pc.frame_end)
            pc.frame_end = end
            pc.frame_start = start
        elif created:
            pc.frame_start, pc.frame_end = 1, 60
        span = pc.frame_end - pc.frame_start + 1
        entry["frames"] = [pc.frame_start, pc.frame_end]
        entry["settings"] = {k: round(getattr(m.settings, k), 4) for k in SHOWN}
        want_bake = bool(a.get("bake")) or (apply_at is not None and not pc.is_baked)
        if want_bake and span > max_frames:
            raise ValueError("the cache of '%s' spans %d frames; at most %d can be simulated in one call; set frames" % (
                o.name, span, max_frames))
        if apply_at is not None and not (pc.frame_start <= apply_at <= pc.frame_end):
            raise ValueError("apply_at_frame %d is outside the simulated frames %d-%d" % (
                apply_at, pc.frame_start, pc.frame_end))
        entry["rest_z"] = bounds_z(o)
        if want_bake:
            with bpy.context.temp_override(point_cache=pc, scene=scene, active_object=o, object=o):
                if pc.is_baked:
                    bpy.ops.ptcache.free_bake()
                t = time.perf_counter()
                bpy.ops.ptcache.bake(bake=True)
                entry["sim_seconds"] = round(time.perf_counter() - t, 3)
            entry["baked"] = bool(pc.is_baked)
            entry["cache"] = pc.info
        if apply_at is not None:
            scene.frame_set(apply_at)
            entry["applied_z"] = bounds_z(o)
            name = m.name
            with bpy.context.temp_override(object=o, active_object=o, selected_objects=[o]):
                bpy.ops.object.modifier_apply(modifier=name)
            if any(x.name == name for x in o.modifiers):
                raise ValueError("Blender did not apply the cloth of '%s'" % o.name)
            entry["applied_at_frame"] = apply_at
            entry["uv_layers"] = [u.name for u in o.data.uv_layers]
            entry["materials"] = [mt.name if mt else None for mt in o.data.materials]
        elif want_bake:
            scene.frame_set(pc.frame_end)
            entry["end_z"] = bounds_z(o)
        out.append(entry)
    if scene.frame_current != frame_before:
        scene.frame_set(frame_before)
    return {"objects": out, "colliders": colliders}
