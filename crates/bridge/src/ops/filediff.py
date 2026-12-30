# What file action=diff compares. The same code reads the open scene and, in a
# background Blender, the checkpoint. It only reads: no operators, no
# evaluation, no pixels, and nothing whose getter loads a file or creates data.
#
# The result is plain JSON. Objects whose keys start with "$" are read by
# filediff.rs:
#   {"$hash": digest, "note": text}  long data, compared by digest
#   {"$path": [stored, absolute]}    a file path, equal when either is
#   {"$set": [...], "noun": text}    an unordered list of names (noun optional)
#   {"$kind": type, ...}             nothing else is compared when it differs
#   {"$order": [...]}                names whose order matters
#   {"$animated": 1}                 follows the current frame, not compared
#   {"$unknown": 1}                  cannot be read here, not compared
#   {"$default": key}                never set, see "defaults"
# Other keys starting with "$" only group. Names the user picks go through
# _key, so that none of them passes for a mark. Every $unknown comes from
# _Reader.gap, which lists it in the result as "incomplete".
import array, bpy, hashlib, json, math, os

_T = bpy.types
_UNKNOWN = {"$unknown": 1}
_ANIMATED = {"$animated": 1}
# Longer arrays, strings and collections are hashed or counted.
_MAX_ARRAY = 64
_MAX_TEXT = 400
_MAX_ITEMS = 2000


def _digest(*parts):
    h = hashlib.sha1()
    for p in parts:
        h.update(p if isinstance(p, (bytes, bytearray, memoryview)) else str(p).encode())
        h.update(b'|')
    return h.hexdigest()[:16]


def _key(name):
    """A name the user picked, as a key: filediff.rs takes the "~" off."""
    return '~' + name if name[:1] in ('$', '~') or name == 'type' else name


def _raw(coll, attr, width, code):
    n = len(coll) * width
    if code == '?':
        # array has no code for booleans, which only copy fast as such.
        data = bytearray(n)
        if n:
            coll.foreach_get(attr, memoryview(data).cast('?'))
        return data
    data = array.array(code, bytes(n * array.array(code).itemsize))
    if n:
        coll.foreach_get(attr, data)
    return data.tobytes()


# ---------------------------------------------------------------- RNA walker

# State that belongs to the interface or to this run, or that repeats
# something compared elsewhere. By name for every type, then per type.
_SKIP = {
    'rna_type', 'name', 'select', 'is_valid', 'is_active', 'execution_time', 'tag',
    'use_fake_user', 'use_extra_user', 'is_runtime_data', 'preview', 'original', 'library',
    'library_weak_reference', 'asset_data', 'override_library', 'animation_data', 'node_tree',
    'point_cache', 'motion_path', 'animation_visualization', 'annotation', 'materials',
    'color_tag', 'lock', 'frame_current', 'inspection_index', 'depsgraph', 'attributes',
    'color_attributes', 'shape_keys', 'edit_format', 'solver_result', 'node_warnings',
    'texspace_location', 'texspace_size', 'interop_id', 'white_balance_whitepoint', 'use_pass_bloom',
}
_SKIP_PREFIX = ('active_', 'open_', 'bl_', 'show_', 'cache_frame_')
# "show_" settings that change the picture.
_KEEP = {
    'show_instancer_for_render', 'show_instancer_for_viewport', 'show_unborn', 'show_only_shape_key',
}
_SKIP_TYPE = {
    'Object': {
        'data', 'parent', 'location', 'rotation_quaternion', 'rotation_axis_angle',
        'rotation_euler', 'scale', 'dimensions', 'delta_location', 'delta_rotation_euler',
        'delta_rotation_quaternion', 'delta_scale', 'matrix_world', 'matrix_local',
        'matrix_basis', 'material_slots', 'modifiers', 'constraints', 'vertex_groups',
        'particle_systems', 'rigid_body', 'rigid_body_constraint', 'collision', 'soft_body',
        'field', 'hide_viewport', 'hide_render', 'pose', 'use_shape_key_edit_mode',
        'use_mesh_mirror_x', 'use_mesh_mirror_y', 'use_mesh_mirror_z',
        'use_camera_lock_parent', 'hide_surface_pick',
    },
    'Material': {
        'preview_render_type', 'use_preview_world', 'texture_paint_images',
        'texture_paint_slots', 'paint_active_slot', 'paint_clone_slot',
    },
    'Camera': {
        'angle', 'angle_x', 'angle_y', 'lens_unit', 'display_size', 'passepartout_alpha',
        'composition_guide_color', 'custom_bytecode', 'custom_bytecode_hash',
    },
    'Scene': {
        'camera', 'world', 'objects', 'frame_subframe', 'frame_float', 'frame_start',
        'frame_end', 'frame_step', 'time_jump_unit', 'time_jump_delta',
        'lock_frame_selection_to_range', 'allow_preroll', 'use_preview_range',
        'frame_preview_start', 'frame_preview_end', 'wrap_timeline_navigation', 'sync_mode',
        'playback_loop_mode', 'use_audio_scrub', 'sequence_editor', 'keying_sets',
        'keying_sets_all', 'rigidbody_world', 'tool_settings', 'safe_areas',
        'timeline_markers', 'transform_orientation_slots', 'cursor', 'view_settings',
        'display_settings', 'sequencer_colorspace_settings', 'view_layers', 'collection',
        'eevee', 'render', 'grease_pencil_settings', 'hydra', 'use_nodes', 'use_stamp_note',
    },
    'RenderSettings': {
        'threads', 'preview_pixel_size', 'use_lock_interface', 'sequencer_gl_preview',
        'use_single_layer', 'stereo_views',
    },
    'ViewLayer': {'layer_collection', 'objects'},
    'Modifier': {'show_viewport', 'show_render', 'particle_system'},
    'NodesModifier': {'bakes', 'properties'},
    'SceneCompositorEffect': {'properties'},
    'ColorRampElement': {'alpha'},
    'View3DShading': {'selected_studio_light', 'wireframe_color_type'},
    'PoseBone': {'bone', 'parent', 'child', 'matrix', 'matrix_basis', 'constraints', 'hide'},
    'Bone': {'parent', 'children', 'collections', 'hide', 'hide_select', 'display_type'},
    'Armature': {
        'bones', 'edit_bones', 'collections', 'collections_all', 'display_type',
        'axes_position', 'relation_line_position', 'use_mirror_x',
    },
    'Curve': {
        'splines', 'body', 'body_format', 'bevel_mode', 'bevel_depth', 'bevel_object',
        'extrude', 'use_fast_edit',
    },
    'Lattice': {'points'},
    'Curves': {
        'curves', 'points', 'position_data', 'curve_offset_data', 'normals',
        'selection_domain', 'use_sculpt_collision', 'use_mirror_x', 'use_mirror_y',
        'use_mirror_z',
    },
    'PointCloud': {'points'},
    'GreasePencil': {'root_nodes', 'layer_groups'},
    'GreasePencilLayer': {'frames', 'next_node', 'prev_node', 'parent_group'},
    'ParticleSystem': {'particles', 'child_particles'},
    'FCurve': {
        'driver', 'group', 'color', 'color_mode', 'hide', 'data_path', 'array_index',
        'keyframe_points', 'sampled_points',
    },
    'NlaStrip': {
        'action_suitable_slots', 'frame_start_ui', 'frame_end_ui', 'frame_start_raw',
        'frame_end_raw', 'action_slot', 'strip_time',
    },
}
# Another name of a setting that is also there under the second one.
_ALIAS = {
    'linear_drag': 'strength', 'guide_minimum': 'strength', 'quadratic_drag': 'harmonic_damping',
    'inflow': 'flow', 'rest_length': 'size', 'use_global_coords': 'use_object_coords',
    'use_multiple_springs': 'use_2d_force',
    'enabled': 'mute', 'width_pct': 'width', 'material_slot': 'material', 'timestep': 'time_tweak',
    'blend_method': 'surface_render_method', 'use_screen_refraction': 'use_raytrace_refraction',
    'show_transparent_back': 'use_transparency_overlap',
}
# What the Cycles add-on registers, and on what: other add-ons' groups are not
# read, their getters are code.
_CYCLES = {
    'Scene': ('cycles', 'cycles_curves'), 'ViewLayer': ('cycles',), 'Light': ('cycles',),
    'World': ('cycles', 'cycles_visibility'), 'Material': ('cycles',), 'Object': ('cycles',),
    'Camera': ('cycles_custom',),
}
# Listing the choices of these makes Cycles look for GPUs, which takes a second
# and loads drivers: their stored numbers are read instead, with the default.
_CYCLES_RAW = {'denoiser': 4, 'preview_denoiser': 0}
_CYCLES_NAMES = {0: 'AUTO', 2: 'OPTIX', 4: 'OPENIMAGEDENOISE'}
_NODE_BASE = set(_T.Node.bl_rna.properties.keys()) - {'mute'}
_BY_NAME = tuple(getattr(_T, n) for n in (
    'Node', 'NodeSocket', 'NodeLink', 'Bone', 'PoseBone', 'ShapeKey', 'ActionSlot',
    'NodeTreeInterfaceItem', 'ParticleSystem') if hasattr(_T, n))
# The datablocks compared in lists of their own, by the RNA type of the ID.
_KINDS = (
    ('Material', 'materials'), ('Light', 'lights'), ('Camera', 'cameras'), ('World', 'worlds'),
    ('NodeTree', 'node_groups'), ('Image', 'images'), ('Action', 'actions'),
    ('Armature', 'armatures'), ('Curve', 'other_data'), ('MetaBall', 'other_data'),
    ('Lattice', 'other_data'), ('LightProbe', 'other_data'), ('Speaker', 'other_data'),
    ('Volume', 'other_data'), ('Curves', 'other_data'), ('PointCloud', 'other_data'),
    ('GreasePencil', 'other_data'), ('Texture', 'other_data'),
    ('ParticleSettings', 'other_data'),
)
_KINDS = tuple((getattr(_T, t), k, t) for t, k in _KINDS if hasattr(_T, t))
# Data with geometry. An object of the scene reports that of its own; the rest
# is read by itself. Meshes have no list but for that.
_GEOMETRY = ('meshes', 'curves', 'lattices', 'hair_curves', 'pointclouds', 'grease_pencils')
# Where bpy.data keeps them.
_LISTS = (
    'materials', 'lights', 'cameras', 'worlds', 'node_groups', 'images', 'actions', 'armatures',
    'curves', 'metaballs', 'lattices', 'lightprobes', 'speakers', 'volumes', 'hair_curves',
    'pointclouds', 'grease_pencils', 'textures', 'particles',
)


def _scalar(v):
    if isinstance(v, float) and not math.isfinite(v):
        return repr(v)
    if isinstance(v, str) and len(v) > _MAX_TEXT:
        return {"$hash": _digest(v), "note": f"{len(v)} characters"}
    return v


def _flat(v):
    out = []
    for x in v:
        if hasattr(x, '__len__') and not isinstance(x, str):
            out.extend(_flat(x))
        else:
            out.append(_scalar(x))
    return out


def _array(v, anim=None, at=''):
    """`at` is the path of the array: its animated channels are masked first, or
    the digest of a long one would follow the frame."""
    v = _flat(v)
    if anim and at in anim:
        v = [_ANIMATED if f'{at}[{n}]' in anim else e for n, e in enumerate(v)]
    if len(v) > _MAX_ARRAY:
        return {"$hash": _digest(repr(v)), "note": f"{len(v)} values"}
    return v


def _path(raw):
    full = os.path.normpath(bpy.path.abspath(raw)) if raw else ''
    return {"$path": [raw, os.path.normcase(full).replace('\\', '/')]}


def _quote(name):
    return '["%s"]' % bpy.utils.escape_identifier(name)


def _stored(x):
    """The values set on the properties add-ons registered on `x`."""
    get = getattr(x, 'bl_system_properties_get', None)
    held = get(do_create=False) if get is not None else x
    return {} if held is None else {k: held[k] for k in held.keys()}


class _Reader:
    """One pass over a scene: the walker with its caches and references."""

    def __init__(self, check=None):
        self.types = {}
        self.blocks = {}
        self.queue = []
        self.owner = None
        self.dirty = set()
        # Called often: raises when the read has to stop.
        self.check = check or (lambda: None)
        self.gaps = []
        # The datablocks met since it was set and where, for data several
        # objects share.
        self.met = None
        self.users = None
        self.kept = {}

    def gap(self, path, reason, settled=False):
        """The mark for something that cannot be read, which it records.
        `settled`: it is the same if the other side cannot read it either."""
        self.gaps.append([self.owner, path, reason, settled])
        return _UNKNOWN

    def unoffered(self, path):
        """For a choice that reads as empty: none of the choices offered now is
        set. That is so for a menu without entries, and nothing but one of the
        entries can be set, so two such are equal. If only one side reads empty,
        an add-on that adds the choice may be missing there."""
        return self.gap(path, "its choice is not offered on this side", True)

    # -- references between datablocks

    def key(self, x):
        """What a datablock is listed under, or None if it is not."""
        if x.library is None and not x.is_embedded_data:
            if isinstance(x, _T.Mesh):
                return f"meshes/Mesh/{x.name_full}"
            for cls, kind, name in _KINDS:
                if isinstance(x, cls):
                    return f"{kind}/{name}/{x.name_full}"
        return None

    def ref(self, x, at=''):
        """The name of a datablock; queues the ones compared by themselves.
        `at` is the place in the owner that refers to it."""
        key = self.key(x)
        if key is not None and not isinstance(x, _T.Mesh):
            if key not in self.blocks:
                self.blocks[key] = {"by": {}}
                self.queue.append((key, key.split('/')[0], x))
            if self.owner is not None:
                self.used(key, at)
            if self.met is not None:
                self.met.add((key, at))
        return x.name_full

    def used(self, key, at):
        self.blocks[key]["by"].setdefault(self.owner, {})[at] = 1

    def read_blocks(self):
        while self.queue:
            key, kind, x = self.queue.pop()
            self.owner = key
            self.blocks[key]["data"] = self.block(kind, x)
        self.owner = None

    def unused(self):
        """Queues the datablocks the scene does not reach but a save keeps."""
        left = []
        for name in _LISTS:
            for x in getattr(bpy.data, name, ()):
                # The render result and the viewer hold no work of the user.
                if x.library is not None or (
                        name == 'images' and x.type in ('RENDER_RESULT', 'COMPOSITING')):
                    continue
                key = self.key(x)
                if key is not None and key not in self.blocks:
                    left.append(x)
        for x in left:
            if self.keeps(x):
                self.ref(x)

    def keeps(self, x):
        """Whether a save keeps the datablock."""
        if self.users is None:
            self.users = bpy.data.user_map()
        if x not in self.kept:
            self.kept[x] = False
            self.kept[x] = x.use_fake_user or isinstance(
                x, (_T.Scene, _T.Screen, _T.WorkSpace, _T.WindowManager)) \
                or any(self.keeps(u) for u in self.users.get(x, ()) if u != x)
        return self.kept[x]

    def spare(self, read):
        """The content of the geometry data that no object of the scene uses
        but a save keeps. `read` holds the pointers of the used ones."""
        out = {}
        for name in _GEOMETRY:
            for x in getattr(bpy.data, name, ()):
                key = self.key(x)
                if key is None or x.as_pointer() in read or not self.keeps(x):
                    continue
                self.owner = key
                out[key] = self.content(x, None)
                for i, m in enumerate(x.materials if hasattr(x, 'materials') else ()):
                    if m is not None:
                        self.ref(m, f'materials[{i}]')
        self.owner = None
        return out

    # -- properties

    def describe(self, x, runtime):
        cls = type(x)
        found = self.types.get(cls)
        if found is not None and not runtime:
            return found
        names = [c.__name__ for c in cls.__mro__]
        props = x.bl_rna.properties
        skip = set(_SKIP)
        for n in names:
            skip |= _SKIP_TYPE.get(n, set())
        if 'Node' in names:
            skip = (skip | _NODE_BASE) - {'node_tree'}
        found = []
        for p in props:
            i = p.identifier
            if i in skip or (i.startswith(_SKIP_PREFIX) and i not in _KEEP) \
                    or (p.is_runtime and not runtime) or getattr(p, 'is_deprecated', False) \
                    or i in _CYCLES_RAW or _ALIAS.get(i, '') in props:
                continue
            t = p.type
            if t == 'POINTER':
                kind = 'pointer'
            elif t == 'COLLECTION':
                kind = 'collection'
            elif p.is_readonly:
                continue
            elif t == 'ENUM':
                kind = 'flags' if p.is_enum_flag else 'enum'
            elif t == 'STRING':
                kind = 'path' if p.subtype in {'FILE_PATH', 'DIR_PATH'} else 'scalar'
            else:
                kind = 'array' if p.is_array else 'scalar'
            found.append((i, kind))
        if not runtime:
            self.types[cls] = found
        return found

    def value(self, x, i, kind, anim, at, depth, runtime=False):
        moving = anim and at + i in anim
        if moving and kind != 'array':
            return _ANIMATED
        try:
            v = getattr(x, i)
        except Exception as e:
            return self.gap(at + i, f"reading it failed: {e}")
        if kind == 'scalar':
            return _scalar(v)
        if kind == 'enum':
            return v if v != '' else self.unoffered(at + i)
        if kind == 'array':
            return _array(v, anim, at + i)
        if kind == 'flags':
            return sorted(v)
        if kind == 'path':
            return _path(v)
        if kind == 'pointer':
            return self.pointer(v, anim, at + i + '.', depth, runtime)
        return self.items(v, anim, at + i, depth, runtime)

    def pointer(self, v, anim, at, depth, runtime=False):
        if v is None:
            return None
        if isinstance(v, _T.ID):
            return self.ref(v, at.rstrip('.'))
        if isinstance(v, _BY_NAME):
            return getattr(v, 'name', None)
        return self.walk(v, anim, at, depth + 1, runtime)

    def items(self, coll, anim, at, depth, runtime=False):
        n = len(coll)
        if not n:
            return {}
        if depth > 12:
            return self.gap(at, "nested too deep")
        items = {}
        order = []
        for i, x in enumerate(coll):
            if x is None:
                continue
            name = getattr(x, 'name', '')
            key = _key(name) if name and _key(name) not in items else _key(f"{name}[{i}]")
            spot = _quote(name) if name else f"[{i}]"
            items[key] = self.pointer(x, anim, f"{at}{spot}.", depth, runtime)
            if name:
                order.append(name)
        if n > _MAX_ITEMS:
            return {"$hash": _digest(json.dumps([order, items])), "note": f"{n} items"}
        return {"$items": items, "$order": order} if len(order) > 1 else {"$items": items}

    def walk(self, x, anim=None, at='', depth=0, runtime=False):
        self.check()
        if depth > 12:
            return self.gap(at.rstrip('.'), "nested too deep")
        out = {i: self.value(x, i, kind, anim, at, depth, runtime)
               for i, kind in self.describe(x, runtime)}
        if isinstance(x, _T.FCurve):
            out['keys'] = self.keys(x)
        elif isinstance(x, _T.NlaStrip) and x.use_animated_influence:
            # Its own curve sets it, frame by frame.
            out['influence'] = _ANIMATED
        return out

    def cycles(self, x, host, anim=None):
        """The settings the Cycles add-on keeps on `x`, per property."""
        if host not in self.types:
            found = {p.identifier: p.fixed_type.identifier for p in x.bl_rna.properties
                     if p.is_runtime and p.type == 'POINTER' and p.identifier.startswith('cycles')}
            self.types[host] = (
                {i for i in _CYCLES[host] if found.get(i, '').startswith('Cycles')},
                [i for i in found if i not in _CYCLES[host]])
        ours, foreign = self.types[host]
        held = _stored(x)
        out = {}
        for i in _CYCLES[host]:
            # Reading a group nobody has set would create it.
            if i not in held:
                out[i] = {"$default": f"{host}.{i}"}
                continue
            group = getattr(x, i) if i in ours else None
            if type(group).__module__ == 'cycles.properties':
                out[i] = self.cycles_group(group, anim, i + '.')
            else:
                out[i] = self.gap(i, "the Cycles add-on is not enabled here")
        for i in foreign:
            if i in held:
                self.gap(i, "settings of another add-on")
        return out

    def cycles_group(self, group, anim=None, at=''):
        out = self.walk(group, anim, at, 1, True)
        for i, default in _CYCLES_RAW.items():
            if i in group.bl_rna.properties:
                v = _stored(group).get(i, default)
                out[i] = _CYCLES_NAMES.get(v, v)
        return out

    def custom(self, x, anim=None, at=''):
        """Custom properties; those an add-on registered belong to the add-on.
        `at` is the path of `x` from the datablock that `anim` belongs to."""
        out = {}
        try:
            known = x.bl_rna.properties
            for k in x.keys():
                # One the user made may be called like a built-in setting.
                if k == '_RNA_UI' or (k in known and known[k].is_runtime):
                    continue
                out[_key(k)] = self.plain(x[k], at + _quote(k), anim)
        except TypeError:
            # This type holds none.
            pass
        return out

    def plain(self, v, path, anim=None):
        if isinstance(v, _T.ID):
            return self.ref(v, path)
        if hasattr(v, 'to_dict'):
            return {_key(str(k)): self.plain(v[k], path + _quote(str(k)), anim)
                    for k in v.keys()}
        if isinstance(v, (list, tuple)):
            return {f"[{i}]": self.plain(x, f"{path}[{i}]", anim) for i, x in enumerate(v)}
        if hasattr(v, 'to_list'):
            return _array(v.to_list(), anim, path)
        if anim and path in anim:
            return _ANIMATED
        if v is None or isinstance(v, (bool, int, float, str)):
            return _scalar(v)
        if isinstance(v, bytes):
            return {"$hash": _digest(v), "note": f"{len(v)} bytes"}
        return self.gap(path, f"a value of type {type(v).__name__}")

    # -- animation

    def curves(self, action, handle):
        if hasattr(action, 'layers'):
            for layer in action.layers:
                for strip in layer.strips:
                    for bag in getattr(strip, 'channelbags', ()):
                        if handle is None or bag.slot_handle == handle:
                            yield from ((bag, c) for c in bag.fcurves)
        else:
            yield from ((None, c) for c in action.fcurves)

    def animation(self, x):
        """What animates `x`, and the paths of the values that follow it, each
        also with its array index. Switched off, it leaves a value to the user;
        a muted channel group or NLA strip still sets it."""
        ad = getattr(x, 'animation_data', None)
        if ad is None:
            return {}, frozenset()
        paths = set()

        def follow(c):
            if c.mute:
                return
            paths.add(c.data_path)
            paths.add(f"{c.data_path}[{c.array_index}]")

        def strips(track):
            for s in track:
                if s.action is not None:
                    for _, c in self.curves(s.action, getattr(s, 'action_slot_handle', None)):
                        follow(c)
                strips(s.strips)

        if ad.action is not None:
            for _, c in self.curves(ad.action, getattr(ad, 'action_slot_handle', None)):
                follow(c)
        solo = any(t.is_solo for t in ad.nla_tracks)
        for t in ad.nla_tracks if ad.use_nla else ():
            if t.is_solo or not (solo or t.mute):
                strips(t.strips)
        drivers = {}
        for c in ad.drivers:
            follow(c)
            drivers[f"{c.data_path}[{c.array_index}]"] = {
                **self.walk(c), 'driver': self.walk(c.driver)}
        slot = getattr(ad, 'action_slot', None)
        out = {
            'action': self.ref(ad.action, 'action') if ad.action else None,
            'slot': slot.identifier if slot else None,
            'drivers': drivers,
            'nla': self.items(ad.nla_tracks, None, '', 1),
        }
        if ad.action or drivers or len(ad.nla_tracks):
            for i in ('action_blend_type', 'action_extrapolation', 'action_influence', 'use_nla'):
                out[i] = _scalar(getattr(ad, i))
        else:
            # Empty animation data is as good as none.
            out = {}
        return out, frozenset(paths)

    def keys(self, c):
        self.check()
        if len(c.sampled_points):
            k = c.sampled_points
            return {"$hash": _digest(_raw(k, 'co', 2, 'f')), "note": f"{len(k)} samples"}
        k = c.keyframe_points
        parts = [_raw(k, a, 2, 'f') for a in ('co', 'handle_left', 'handle_right')]
        parts += [_raw(k, a, 1, 'i') for a in (
            'interpolation', 'easing', 'handle_left_type', 'handle_right_type')]
        parts += [_raw(k, a, 1, 'f') for a in ('amplitude', 'period', 'back')]
        return {"$hash": _digest(*parts), "note": f"{len(k)} keys"}

    # -- nodes

    def tree(self, nt):
        anim_tree, anim = self.animation(nt)
        nodes = {}
        if nt.bl_idname == 'NodeTreeUndefined':
            nodes['$all'] = self.gap('nodes', "a node tree of an add-on that is not loaded here")
        for n in nt.nodes:
            if n.bl_idname == 'NodeFrame':
                continue
            at = f'nodes{_quote(n.name)}.'
            if type(n).__module__ != 'bpy.types' or 'NodeUndefined' in (type(n).__name__, n.bl_idname):
                nodes[_key(n.name)] = self.gap(at[:-1], "a node of an add-on")
                continue
            entry = {"$kind": n.bl_idname, "$settings": self.walk(n, anim, at)}
            entry["$inputs"] = self.sockets(n.inputs, anim, at + 'inputs')
            # Constants keep their value on the output.
            if n.bl_idname.endswith(('Value', 'RGB', 'Normal')):
                entry["$outputs"] = self.sockets(n.outputs, anim, at + 'outputs')
            nodes[_key(n.name)] = entry
        links = []
        for k in nt.links:
            a, b = k.from_socket, k.to_socket
            text = f"{k.from_node.name}.{self.label(k.from_node.outputs, a)} -> " \
                   f"{k.to_node.name}.{self.label(k.to_node.inputs, b)}"
            if b.is_multi_input:
                text += f" #{getattr(k, 'multi_input_sort_id', 0)}"
            links.append(text + (" (muted)" if k.is_muted else ""))
        out = {"$nodes": nodes, "links": {"$set": sorted(links)}}
        if not nt.is_embedded_data:
            out["interface"] = {
                getattr(i, 'identifier', '') or f"[{n}]":
                    {"name": i.name, **self.walk(i, None, '', 1)}
                for n, i in enumerate(nt.interface.items_tree)}
        if anim_tree:
            out["animation"] = anim_tree
        return out

    def label(self, sockets, s):
        same = 0
        for x in sockets:
            same += x.name == s.name
        return s.name if same < 2 else f"{s.name} ({s.identifier})"

    def sockets(self, sockets, anim, at):
        out = {}
        names = [s.name for s in sockets]
        for i, s in enumerate(sockets):
            if type(s).__module__ != 'bpy.types' or 'Undefined' in s.bl_idname:
                # Its value may be a getter: code of the add-on.
                out[_key(names[i])] = self.gap(f'{at}[{i}]', "a socket of an add-on")
                continue
            if not hasattr(s, 'default_value'):
                continue
            key = names[i] if names.count(names[i]) < 2 else f"{names[i]} ({s.identifier})"
            v = s.default_value
            key = _key(key)
            if anim and f'{at}[{i}].default_value' in anim:
                many = hasattr(v, '__len__') and not isinstance(v, str)
                out[key] = self.value(s, 'default_value', 'array' if many else 'scalar', anim,
                                      f'{at}[{i}].', 1)
                continue
            if v is None or isinstance(v, (bool, int, float, str)):
                out[key] = _scalar(v)
            elif isinstance(v, _T.ID):
                out[key] = self.ref(v, f'{at}[{i}]')
            elif hasattr(v, '__len__'):
                out[key] = _array(v)
        return out

    # -- meshes and other geometry

    LAYERS = {
        'FLOAT': ('value', 1, 'f'), 'INT': ('value', 1, 'i'), 'INT8': ('value', 1, 'b'),
        'BOOLEAN': ('value', 1, '?'), 'FLOAT_VECTOR': ('vector', 3, 'f'),
        'FLOAT2': ('vector', 2, 'f'), 'FLOAT_COLOR': ('color', 4, 'f'),
        'BYTE_COLOR': ('color', 4, 'f'), 'QUATERNION': ('value', 4, 'f'),
        'INT32_2D': ('value', 2, 'i'), 'INT16_2D': ('value', 2, 'i'),
        'FLOAT4X4': ('value', 16, 'f'), 'FLOAT4': ('vector', 4, 'f'),
    }
    # Blender drops and restores these at will while every value is zero.
    ZERO_IS_NONE = {
        'sharp_edge', 'sharp_face', 'uv_seam', 'material_index', 'crease_edge', 'crease_vert',
        'bevel_weight_edge', 'bevel_weight_vert', 'freestyle_edge', 'freestyle_face',
        'skin_modifier_loose',
    }

    def layer(self, a):
        """(digest, raw data) of an attribute; no raw data if its type is unknown."""
        self.check()
        spec = self.LAYERS.get(a.data_type)
        head = f"{a.data_type}|{a.domain}|{len(a.data)}"
        if a.data_type == 'STRING':
            data = repr([x.value for x in a.data]).encode()
            return _digest(head, data), data
        if spec is None:
            self.gap(f'attributes{_quote(a.name)}', f"an attribute of type {a.data_type}")
            return _digest(head), None
        data = _raw(a.data, *spec)
        return _digest(head, data), data

    def layers_hash(self, owner):
        """One digest for the attributes of hair curves, point clouds, strokes."""
        return _digest(*(f"{a.name}={self.layer(a)[0]}" for a in owner.attributes
                         if not a.name.startswith('.')))

    def content(self, d, groups):
        """What object data holds. `groups` are the vertex groups of an object
        that uses it; without one their names are out of reach."""
        out = {"geometry": self.geometry(d)}
        if isinstance(d, _T.Mesh):
            out.update(self.mesh(d))
        if isinstance(d, (_T.Mesh, _T.Lattice)):
            out["vertex_groups"] = self.weights(
                d.vertices if isinstance(d, _T.Mesh) else d.points, groups)
            out["group_names"] = None if groups is None else [g.name for g in groups]
        out["shape_keys"] = self.shape_keys(d)
        out["data_materials"] = [m.name_full if m else None for m in getattr(d, 'materials', ())]
        return out

    def mesh(self, me):
        out = {}
        uvs, colors, others, shading = {}, {}, {}, {}
        total = len(me.polygons)
        smooth = {"$hash": "smooth", "note": f"{total} of {total} faces smooth"}
        faces = {"$hash": "0", "note": f"slot 0: {total} faces"}
        for a in me.attributes:
            name = a.name
            if name.startswith('.') or name == 'position':
                continue
            digest, data = self.layer(a)
            if name in self.ZERO_IS_NONE and data is not None and data.count(0) == len(data):
                continue
            entry = {"$hash": digest, "note": f"{a.data_type} per {a.domain}"} \
                if data is not None else _UNKNOWN
            if name == 'material_index' and a.domain == 'FACE':
                slots = {}
                for s in memoryview(data).cast('i'):
                    slots[s] = slots.get(s, 0) + 1
                faces = {"$hash": digest, "note": ', '.join(
                    f"slot {s}: {n} faces" for s, n in sorted(slots.items())[:8])}
            elif name == 'sharp_face':
                smooth = {"$hash": digest, "note": f"{data.count(0)} of {total} faces smooth"}
            elif name == 'sharp_edge':
                shading["sharp edges"] = {
                    "$hash": digest, "note": f"{len(data) - data.count(0)} sharp"}
            elif name == 'custom_normal':
                shading["custom normals"] = entry
            elif a.data_type == 'FLOAT2' and a.domain == 'CORNER':
                uvs[_key(name)] = entry
            elif a.data_type in {'FLOAT_COLOR', 'BYTE_COLOR'}:
                colors[_key(name)] = entry
            else:
                others[_key(name)] = entry
        if uvs:
            uvs = {"$layers": uvs}
            uvs["layer used for rendering"] = next(
                (u.name for u in me.uv_layers if u.active_render), None)
        if colors:
            colors = {"$layers": colors}
            i = me.color_attributes.render_color_index
            colors["layer used for rendering"] = \
                me.color_attributes[i].name if 0 <= i < len(me.color_attributes) else None
        shading["smooth faces"] = smooth
        out["shading"] = shading
        out["face_materials"] = {"faces per slot": faces}
        out["uvs"] = uvs
        out["color_attributes"] = colors
        out["attributes"] = others
        moves, anim = self.animation(me)
        out["mesh_animation"] = moves
        out["mesh_custom_properties"] = self.custom(me, anim)
        # Automatic texture space is worked out when read.
        out["mesh_settings"] = {"use_auto_texspace": me.use_auto_texspace} | (
            {} if me.use_auto_texspace else {
                i: self.value(me, i, 'array', anim, '', 1)
                for i in ('texspace_location', 'texspace_size')})
        return out

    def weights(self, vertices, groups):
        if groups is not None and not len(groups):
            return {}
        at, which, weight = [], [], []
        for i, v in enumerate(vertices):
            if not i & 4095:
                self.check()
            for g in v.groups:
                at.append(i)
                which.append(g.group)
                weight.append(g.weight)
        if groups is None and not at:
            return {}
        import numpy as np
        at = np.array(at, np.int32)
        which = np.array(which, np.int32)
        weight = np.array(weight, np.float32)
        order = np.argsort(which, kind='stable')
        at, which, weight = at[order], which[order], weight[order]
        out = {}
        names = [(g.index, _key(g.name)) for g in groups] if groups is not None \
            else [(int(i), f"#{i}") for i in np.unique(which)]
        for i, name in names:
            lo, hi = np.searchsorted(which, [i, i + 1])
            out[name] = {"$hash": _digest(at[lo:hi].tobytes(), weight[lo:hi].tobytes()),
                           "note": f"{hi - lo} vertices"}
        return out

    def shape_keys(self, d):
        sk = getattr(d, 'shape_keys', None)
        if sk is None:
            return {}
        moves, anim = self.animation(sk)
        keys = {}
        for k in sk.key_blocks:
            self.check()
            entry = {i: self.value(k, i, 'scalar', anim, f'key_blocks{_quote(k.name)}.', 1)
                     for i in ('value', 'mute', 'slider_min', 'slider_max', 'interpolation',
                               'vertex_group')}
            entry['relative_key'] = k.relative_key.name if k.relative_key else None
            try:
                shape = _raw(k.data, 'co', 3, 'f')
            except Exception:
                # Curve keys mix point types.
                shape = b''.join(repr(tuple(p.co)).encode() for p in k.data)
            entry['shape'] = {"$hash": _digest(shape), "note": f"{len(k.data)} points"}
            keys[_key(k.name)] = entry
        out = {'$keys': keys, '$order': [k.name for k in sk.key_blocks]}
        out['$settings'] = {'use_relative': sk.use_relative,
                            'eval_time': self.value(sk, 'eval_time', 'scalar', anim, '', 1)}
        if moves:
            out['animation'] = moves
        return out

    def geometry(self, d):
        _, anim = self.animation(d)
        if any(p.startswith(('splines', 'vertices', 'points')) for p in anim):
            self.gap('geometry', "its points are animated")
            return None
        if isinstance(d, _T.Mesh):
            return _digest(*(p for coll, attr, w, code in (
                (d.vertices, 'co', 3, 'f'), (d.edges, 'vertices', 2, 'i'),
                (d.polygons, 'loop_total', 1, 'i'), (d.loops, 'vertex_index', 1, 'i'))
                for p in (len(coll), _raw(coll, attr, w, code))))
        if isinstance(d, _T.Curve):
            return self.curve(d, anim)
        if isinstance(d, _T.Lattice):
            return _digest(_raw(d.points, 'co_deform', 3, 'f'))
        if isinstance(d, _T.Curves):
            return _digest(_raw(d.curve_offset_data, 'value', 1, 'i'), self.layers_hash(d))
        if isinstance(d, _T.PointCloud):
            return self.layers_hash(d)
        if isinstance(d, _T.GreasePencil):
            parts = []
            for layer in d.layers:
                for f in layer.frames:
                    parts.append(f"{layer.name}|{f.frame_number}|{f.keyframe_type}")
                    if f.drawing is not None and hasattr(f.drawing, 'curve_offsets'):
                        parts.append(_raw(f.drawing.curve_offsets, 'value', 1, 'i'))
                        parts.append(self.layers_hash(f.drawing))
            return _digest(*parts)
        return None

    def curve(self, cu, anim):
        parts = []
        for s in cu.splines:
            parts.append('|'.join(str(getattr(s, i)) for i in (
                'type', 'use_cyclic_u', 'use_cyclic_v', 'order_u', 'order_v', 'resolution_u',
                'resolution_v', 'use_endpoint_u', 'use_endpoint_v', 'use_bezier_u',
                'use_bezier_v', 'use_smooth', 'material_index', 'point_count_u',
                'point_count_v')))
            if s.type == 'BEZIER':
                pts = s.bezier_points
                for attr in ('co', 'handle_left', 'handle_right'):
                    parts.append(_raw(pts, attr, 3, 'f'))
            else:
                pts = s.points
                parts.append(_raw(pts, 'co', 4, 'f'))
            for attr in ('radius', 'tilt'):
                parts.append(_raw(pts, attr, 1, 'f'))
        bevel = cu.bevel_object.name_full if cu.bevel_object else ''
        parts += [getattr(cu, i) for i in ('bevel_mode', 'bevel_depth', 'extrude') if i not in anim]
        parts.append(bevel)
        if isinstance(cu, _T.TextCurve):
            parts.append(cu.body)
            parts.append(repr([(f.use_bold, f.use_italic, f.use_underline, f.use_small_caps,
                                f.material_index, f.kerning) for f in cu.body_format]))
        return _digest(*parts)

    # -- datablocks compared by themselves

    def block(self, kind, x):
        if kind == 'actions':
            out = {"curves": {}}
            for bag, c in self.curves(x, None):
                slot = getattr(bag, 'slot', None)
                key = f"{c.data_path}[{c.array_index}]"
                if slot is not None and len(x.slots) > 1:
                    key = f"{slot.identifier} {key}"
                out["curves"][_key(key)] = self.walk(c)
            out["$settings"] = {i: _scalar(getattr(x, i)) for i in
                                ('use_frame_range', 'use_cyclic', 'frame_start', 'frame_end')
                                if i not in ('frame_start', 'frame_end') or x.use_frame_range}
        elif kind == 'images':
            # Named one by one: the getters of size and resolution load the file.
            if x.is_dirty:
                self.dirty.add(x.name_full)
                self.gap('pixels', "painted or generated, not saved yet")
            out = {"$settings": {
                "source": x.source, "file": _path(x.filepath_raw), "alpha_mode": x.alpha_mode,
                "colorspace": x.colorspace_settings.name
                or self.unoffered('colorspace_settings.name'),
                "use_view_as_render": x.use_view_as_render,
                "use_half_precision": x.use_half_precision,
                "use_deinterlace": x.use_deinterlace,
                "packed bytes": [f.packed_file.size for f in x.packed_files if f.packed_file],
                "tiles": [t.number for t in x.tiles] if x.source == 'TILED' else [],
            }}
            if x.source == 'GENERATED':
                for i in ('generated_type', 'generated_width', 'generated_height',
                          'use_generated_float'):
                    out["$settings"][i] = getattr(x, i)
                out["$settings"]["generated_color"] = _array(x.generated_color)
        elif kind == 'node_groups':
            return {**self.tree(x), "custom_properties": self.custom(x, self.animation(x)[1])}
        else:
            moves, anim = self.animation(x)
            out = {"$settings": self.walk(x, anim), "animation": moves,
                   "custom_properties": self.custom(x, anim)}
            host = {'materials': 'Material', 'lights': 'Light', 'cameras': 'Camera',
                    'worlds': 'World'}.get(kind)
            if host:
                out["$cycles"] = self.cycles(x, host, anim)
            if not getattr(x, 'use_auto_texspace', True):
                # Automatic ones are worked out when read.
                for i in ('texspace_location', 'texspace_size'):
                    out["$settings"][i] = _array(getattr(x, i))
            if isinstance(x, _T.ParticleSettings):
                # Loading a file turns 0 into 1.
                out["$settings"]["trail_count"] = max(1, x.trail_count)
            nt = getattr(x, 'node_tree', None)
            if nt is not None:
                nodes = self.tree(nt)
                out["node_animation"] = nodes.pop("animation", {})
                out.update(nodes)
            if kind == 'armatures':
                out["bones"] = {_key(b.name): {
                    **self.walk(b, anim, f'bones{_quote(b.name)}.', 1),
                    'parent': b.parent.name if b.parent else None,
                    'use_connect': b.use_connect,
                    'rest matrix': _array(b.matrix_local), 'length': b.length,
                    'collections': sorted(c.name for c in getattr(b, 'collections', ())),
                    'custom_properties': self.custom(b, anim, f'bones{_quote(b.name)}'),
                } for b in x.bones}
        return out

    # -- objects

    def modifier(self, m, anim):
        at = f'modifiers{_quote(m.name)}.'
        out = {"$kind": m.type, "$settings": self.walk(m, anim, at)}
        if m.type == 'NODES' and m.node_group is not None:
            out["$inputs"] = self.group_inputs(m, anim, at)
        return out

    def group_inputs(self, owner, anim, at):
        """What a modifier or compositor effect feeds its node group, by the
        names of the sockets."""
        names = {getattr(i, 'identifier', ''): i.name
                 for i in owner.node_group.interface.items_tree}
        count = list(names.values()).count

        def label(k):
            return _key(names[k] if count(names[k]) < 2 else f"{names[k]} ({k})")

        out = {}
        held = getattr(owner, 'properties', None)
        if held is None:
            # Before Blender 5.2: custom properties of the modifier.
            for k in owner.keys():
                base = k.removesuffix('_use_attribute').removesuffix('_attribute_name')
                if base in names:
                    path = at[:-1] + _quote(k)
                    v = self.plain(owner[k], path, anim)
                    out[label(base) + k[len(base):].replace('_', ' ')] = v
            return out
        for side in ('inputs', 'outputs'):
            group = getattr(held, side, None)
            if group is None:
                continue
            for p in group.bl_rna.properties:
                k = p.identifier
                if p.type != 'POINTER' or k not in names:
                    continue
                socket = getattr(group, k)
                if side == 'outputs':
                    name = getattr(socket, 'attribute_name', None)
                    if name is not None:
                        out[label(k)] = name
                    continue
                v = self.walk(socket, anim, f'{at}properties.{side}.{k}.', 2, True)
                # An input with a plain value reads best without its parts.
                if v.get('type') in (None, 'VALUE', 'FALLBACK'):
                    v = v.get('value')
                out[label(k)] = v
        return out

    def constraints(self, owner, anim, at):
        out = {_key(c.name): {"$kind": c.type,
                              "$settings": self.walk(c, anim, f'{at}constraints{_quote(c.name)}.')}
               for c in owner.constraints}
        return {"$stack": out, "$order": [c.name for c in owner.constraints]} if out else {}

    def object(self, o, defaults):
        moves, anim = self.animation(o)
        out = {}
        # Thousands of objects share the same settings: only what is not at
        # its default is kept, and filediff.rs puts the rest back.
        settings = {}
        for i, kind in self.describe(o, False):
            v = self.value(o, i, kind, anim, '', 0)
            if i not in defaults:
                p = o.bl_rna.properties[i]
                defaults[i] = v if p.type in ('POINTER', 'COLLECTION') \
                    else _array(p.default_array) if getattr(p, 'is_array', False) \
                    else sorted(p.default_flag) if kind == 'flags' else p.default
            if v != defaults[i]:
                settings[i] = v
        if o.show_only_shape_key and o.active_shape_key is not None:
            settings['active_shape_key'] = o.active_shape_key.name
        out["settings"] = settings
        try:
            hidden = o.hide_get()
        except Exception:
            # Not in the view layer.
            hidden = None
        out["visibility"] = {i: self.value(o, i, 'scalar', anim, '', 0)
                             for i in ('hide_viewport', 'hide_render')} | {"hidden": hidden}

        def off(m, i, note):
            follows = anim and f'modifiers{_quote(m.name)}.{i}' in anim
            return '' if follows or getattr(m, i) else note

        out["modifiers"] = [
            f"{m.name} ({m.type}{off(m, 'show_viewport', ', off in viewport')}"
            f"{off(m, 'show_render', ', off in render')})" for m in o.modifiers]
        out["cycles"] = self.cycles(o, 'Object', anim)
        out["modifier_settings"] = {_key(m.name): self.modifier(m, anim) for m in o.modifiers}
        out["constraints"] = self.constraints(o, anim, '')
        physics = {}
        for i in ('rigid_body', 'rigid_body_constraint', 'collision', 'soft_body', 'field'):
            v = getattr(o, i, None)
            if v is not None and not (i == 'field' and v.type == 'NONE'):
                physics[i] = self.walk(v, anim, i + '.', 1)
        out["physics"] = physics
        out["particles"] = {
            _key(p.name): self.walk(p, anim, f'particle_systems{_quote(p.name)}.', 1)
            for p in o.particle_systems}
        out["custom_properties"] = self.custom(o, anim)
        out["animation"] = moves
        if o.pose is not None:
            out["pose"] = {_key(b.name): {
                **self.walk(b, anim, f'pose.bones{_quote(b.name)}.', 1),
                "constraints": self.constraints(b, anim, f'pose.bones{_quote(b.name)}.'),
                "custom_properties": self.custom(b, anim, f'pose.bones{_quote(b.name)}'),
            } for b in o.pose.bones}
        # The channels of an animated transform one by one: only those that no
        # key or driver sets are the user's.
        if any(p.startswith(('location', 'rotation_', 'scale', 'delta_')) for p in anim):
            turn = {'QUATERNION': 'quaternion', 'AXIS_ANGLE': 'axis_angle'}.get(
                o.rotation_mode, 'euler')
            out["channels"] = {i: self.value(o, i, 'array', anim, '', 0) for i in (
                'location', f'rotation_{turn}', 'scale', 'delta_location', 'delta_scale',
                'delta_rotation_quaternion' if turn == 'quaternion' else 'delta_rotation_euler')}
        return out

    # -- the scene itself

    def scene(self, s):
        self.owner = 'scene'
        moves, anim = self.animation(s)
        cycles = self.cycles(s, 'Scene', anim)
        out = {
            "$active": {
                "camera": _ANIMATED if any(m.camera for m in s.timeline_markers)
                else s.camera.name_full if s.camera else None,
                "world": self.ref(s.world, 'world') if s.world else None,
            },
            "frames": {i: getattr(s, i) for i in ('frame_start', 'frame_end', 'frame_step')},
            "render": self.walk(s.render, anim, 'render.'),
            "eevee": self.walk(s.eevee, anim, 'eevee.'),
            "$cycles": cycles,
            "color_management": {
                "$view": self.walk(s.view_settings, anim, 'view_settings.'),
                "$display": self.walk(s.display_settings, anim, 'display_settings.'),
                "sequencer": self.walk(s.sequencer_colorspace_settings),
            },
            "$settings": self.walk(s, anim),
            "compositor_inputs": {
                _key(e.name): self.group_inputs(e, anim, f'compositor_effects{_quote(e.name)}.')
                for e in getattr(s, 'compositor_effects', ()) if e.node_group},
            "markers": {_key(f"{m.name} [{i}]"): {"frame": m.frame,
                                            "camera": m.camera.name_full if m.camera else None}
                        for i, m in enumerate(s.timeline_markers)},
            "custom_properties": self.custom(s, anim),
            "animation": moves,
        }
        if s.rigidbody_world is not None:
            out["rigidbody_world"] = self.walk(s.rigidbody_world, anim, 'rigidbody_world.', 1)
        out["collections"] = {_key(c.name_full): {
            "hide_viewport": c.hide_viewport, "hide_render": c.hide_render,
            "instance_offset": _array(c.instance_offset),
            "inside it": sorted(x.name_full for x in c.children),
            "custom_properties": self.custom(c),
        } for c in s.collection.children_recursive}
        layers = {}
        for v in s.view_layers:
            flags = {}

            def visit(lc):
                on = [i for i in ('exclude', 'holdout', 'indirect_only', 'hide_viewport')
                      if getattr(lc, i)]
                if on:
                    flags[_key(lc.collection.name_full)] = {"$set": on, "noun": "flag"}
                for c in lc.children:
                    visit(c)

            visit(v.layer_collection)
            layers[_key(v.name)] = {
                "$settings": self.walk(v, anim, f'view_layers{_quote(v.name)}.'),
                "$cycles": self.cycles(v, 'ViewLayer'),
                "collections": flags,
            }
        out["view_layers"] = layers
        return out


def _bmcp_fingerprint(scene, check=None):
    r = _Reader(check)
    shared = {}
    defaults = {}
    objects = {}
    # Collections per object in one pass: users_collection rescans every
    # collection on each call, which is quadratic on a big scene.
    held = {}
    for c in list(bpy.data.collections) + [s.collection for s in bpy.data.scenes]:
        for ob in c.objects:
            held.setdefault(ob.as_pointer(), []).append(c.name_full)
    for o in scene.objects:
        r.check()
        r.owner = f"object/{o.name_full}"
        d = o.data
        data = {}
        counts = None
        if o.mode == 'EDIT':
            r.gap('data', "in Edit Mode: read as last stored, without the edits still open")
        if d is not None:
            r.ref(d, 'data')
            key = d.as_pointer()
            if key not in shared:
                r.met = set()
                shared[key] = r.content(d, o.vertex_groups), r.met
                r.met = None
            data, met = shared[key]
            for k, at in met:
                r.used(k, at)
            if o.type == 'MESH':
                counts = [len(d.vertices), len(d.polygons)]
        objects[o.name_full] = {
            "type": o.type,
            "editing": o.mode == 'EDIT',
            "data": d.name_full if d is not None else None,
            "data_key": r.key(d) if d is not None else None,
            "geometry": None,
            "counts": counts,
            "matrix": [round(v, 6) for row in o.matrix_basis for v in row],
            "parent": o.parent.name_full if o.parent else None,
            "materials": [r.ref(s.material, f'material_slots[{i}]') if s.material else None
                          for i, s in enumerate(o.material_slots)],
            "collections": sorted(held.get(o.as_pointer(), ())),
            **data,
            **r.object(o, defaults),
        }
    settings = r.scene(scene)
    r.read_blocks()
    spare = r.spare(shared)
    r.unused()
    r.read_blocks()
    for b in r.blocks.values():
        b["at"] = [[owner, at] for owner, places in b["by"].items() for at in places]
        b["by"] = list(b["by"])
    return {
        "objects": objects,
        "object_defaults": defaults,
        "blocks": r.blocks,
        "spare": spare,
        "scene_settings": settings,
        "frame": scene.frame_current_final,
        "unsaved_images": sorted(r.dirty),
        "incomplete": r.gaps,
    }


def _bmcp_json(x):
    """JSON knows no infinity or not-a-number: those become their names."""
    def clean(v):
        if isinstance(v, float) and not math.isfinite(v):
            return repr(v)
        if isinstance(v, dict):
            return {k: clean(e) for k, e in v.items()}
        if isinstance(v, (list, tuple)):
            return [clean(e) for e in v]
        return v

    try:
        return json.dumps(x, allow_nan=False)
    except ValueError:
        return json.dumps(clean(x))
