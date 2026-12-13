# render action=post: runs in a background Blender started with
# --factory-startup. The server prepends CFG (see post.rs) and reads one
# "BMCP_POST <json>" line per input from stdout. The compositor does the
# denoise and the effects; numpy does the vignette and the exposure variants;
# Blender's colour management writes the display images.
import bpy, math, os, json, traceback

if bpy.app.version < (5, 0, 0):
    raise RuntimeError(
        "render action=post needs Blender 5.0 or newer (this is %s)" % bpy.app.version_string
    )
import numpy as np
import OpenImageIO as oiio

scene = bpy.context.scene
scene.render.resolution_percentage = 100
scene.render.use_compositing = True
scene.render.use_sequencer = False
GLARE = {"fog_glow": "Fog Glow", "streaks": "Streaks", "bloom": "Bloom",
         "ghosts": "Ghosts", "simple_star": "Simple Star"}
PREFILTER = {"none": "None", "fast": "Fast", "accurate": "Accurate"}
PREVIEW = 1024


def emit(record):
    print("BMCP_POST " + json.dumps(record), flush=True)


def image_size(path):
    inp = oiio.ImageInput.open(path)
    if inp is None:
        raise RuntimeError(f"cannot read {path}: {oiio.geterror()}")
    spec = inp.spec()
    inp.close()
    return spec.width, spec.height


def read_pixels(path):
    """RGBA float32, rows top to bottom."""
    buf = oiio.ImageBuf(path)
    px = buf.get_pixels(oiio.FLOAT)
    if px is None or px.ndim != 3:
        raise RuntimeError(f"cannot read {path}: {buf.geterror()}")
    if px.shape[2] == 3:
        px = np.concatenate([px, np.ones(px.shape[:2] + (1,), np.float32)], axis=2)
    elif px.shape[2] < 3:
        px = np.repeat(px[..., :1], 4, axis=2)
        px[..., 3] = 1.0
    return np.nan_to_num(np.ascontiguousarray(px[..., :4], dtype=np.float32), posinf=65504.0, neginf=0.0)


def stats(px):
    """Mean linear luminance and a scale-free noise figure: the mean distance
    of each pixel from its four neighbours, divided by the mean."""
    lum = px[..., 0] * 0.2126 + px[..., 1] * 0.7152 + px[..., 2] * 0.0722
    mean = float(lum.mean())
    hf = 0.0
    if lum.shape[0] > 2 and lum.shape[1] > 2:
        near = (lum[:-2, 1:-1] + lum[2:, 1:-1] + lum[1:-1, :-2] + lum[1:-1, 2:]) * 0.25
        hf = float(np.abs(lum[1:-1, 1:-1] - near).mean())
    return {"mean": round(mean, 6), "noise": round(hf / max(abs(mean), 1e-6), 6)}


def load(path):
    return bpy.data.images.load(path, check_existing=True)


def beauty_socket(node):
    for name in ("Combined", "Image"):
        if name in node.outputs:
            return node.outputs[name]
    for out in node.outputs:
        if out.type == "RGBA":
            return out
    raise RuntimeError("the image has no colour pass")


def compose(build, out_path):
    """Runs the compositor once and writes its result as a float EXR."""
    tree = bpy.data.node_groups.new("BMCP_Post", "CompositorNodeTree")
    tree.interface.new_socket("Image", in_out="OUTPUT", socket_type="NodeSocketColor")
    out = tree.nodes.new("NodeGroupOutput")
    tree.links.new(build(tree), out.inputs[0])
    scene.compositing_node_group = tree
    # CPU only: AUTO makes OIDN probe every GPU backend, and a busy GPU or a
    # broken GPU driver loader then fails or crashes the whole call.
    scene.render.compositor_device = "CPU"
    scene.render.compositor_denoise_device = "CPU"
    settings = scene.render.image_settings
    settings.media_type = "IMAGE"
    settings.file_format = "OPEN_EXR"
    settings.color_mode = "RGBA"
    settings.color_depth = "32"
    scene.render.filepath = out_path
    scene.render.use_file_extension = False
    try:
        bpy.ops.render.render(write_still=True)
    finally:
        scene.compositing_node_group = None
        bpy.data.node_groups.remove(tree)
    if not os.path.isfile(out_path):
        raise RuntimeError("the compositor wrote no image")
    try:
        return read_pixels(out_path)
    finally:
        os.remove(out_path)


def guide(tree, src, spec, name):
    """The socket of a denoise guide: a pass of the input or another file."""
    if spec is None:
        return src.outputs.get(name)
    if "file" in spec:
        node = tree.nodes.new("CompositorNodeImage")
        node.image = load(spec["file"])
        return beauty_socket(node)
    sock = src.outputs.get(spec["pass"])
    if sock is None:
        passes = ", ".join(o.name for o in src.outputs)
        raise RuntimeError(f"no pass '{spec['pass']}' in the input (passes: {passes})")
    return sock


def process(tree, src, item, info):
    sock = beauty_socket(src)
    if CFG["denoise"]:
        node = tree.nodes.new("CompositorNodeDenoise")
        tree.links.new(sock, node.inputs["Image"])
        albedo = guide(tree, src, item["albedo"], "Denoising Albedo")
        normal = guide(tree, src, item["normal"], "Denoising Normal")
        if normal is not None and albedo is None:
            raise RuntimeError("a normal guide needs an albedo guide too")
        if albedo is not None:
            tree.links.new(albedo, node.inputs["Albedo"])
            info["albedo"] = albedo.node.image.name if albedo.node != src else albedo.name
        if normal is not None:
            tree.links.new(normal, node.inputs["Normal"])
            info["normal"] = normal.node.image.name if normal.node != src else normal.name
        node.inputs["HDR"].default_value = item["linear"]
        node.inputs["Prefilter"].default_value = PREFILTER[CFG["prefilter"]]
        sock = node.outputs["Image"]
    fx = CFG["effects"]
    if fx.get("glare"):
        node = tree.nodes.new("CompositorNodeGlare")
        tree.links.new(sock, node.inputs["Image"])
        node.inputs["Type"].default_value = GLARE[fx["glare"]]
        node.inputs["Quality"].default_value = "High"
        node.inputs["Threshold"].default_value = fx.get("threshold", 1.0)
        node.inputs["Strength"].default_value = fx.get("strength", 1.0)
        sock = node.outputs["Image"]
    if fx.get("dispersion"):
        node = tree.nodes.new("CompositorNodeLensdist")
        tree.links.new(sock, node.inputs["Image"])
        node.inputs["Dispersion"].default_value = fx["dispersion"]
        sock = node.outputs["Image"]
    if fx.get("sharpen"):
        node = tree.nodes.new("CompositorNodeFilter")
        tree.links.new(sock, node.inputs["Image"])
        node.inputs["Type"].default_value = "Diamond Sharpen"
        node.inputs["Factor"].default_value = fx["sharpen"]
        sock = node.outputs["Image"]
    return sock


def vignette(px, amount, roundness):
    """Darkens towards the corners by up to `amount`; roundness 0 follows the
    frame, 1 is a circle. Both reach the corners."""
    h, w = px.shape[:2]
    diag = math.hypot(w, h) / 2
    ax = (1 - roundness) * w / math.sqrt(2) + roundness * diag
    ay = (1 - roundness) * h / math.sqrt(2) + roundness * diag
    xs = ((np.arange(w, dtype=np.float32) + 0.5 - w / 2) / ax)[None, :]
    ys = ((np.arange(h, dtype=np.float32) + 0.5 - h / 2) / ay)[:, None]
    t = np.clip((np.sqrt(xs * xs + ys * ys) - 0.3) / 0.7, 0.0, 1.0)
    px[..., :3] *= (1.0 - amount * t * t * (3.0 - 2.0 * t))[..., None]


def write_exr(px, path):
    h, w, c = px.shape
    # Half floats top out at 65504: beyond it they become inf.
    px = np.clip(px, -65504.0, 65504.0)
    spec = oiio.ImageSpec(w, h, c, oiio.HALF)
    spec.channelnames = ("R", "G", "B", "A")
    spec.attribute("compression", "zip")
    out = oiio.ImageOutput.create(path)
    if out is None:
        raise RuntimeError(f"cannot write {path}: {oiio.geterror()}")
    if not out.open(path, spec) or not out.write_image(px):
        err = out.geterror()
        out.close()
        raise RuntimeError(f"cannot write {path}: {err}")
    out.close()


def set_view(view, exposure):
    vs = scene.view_settings
    vs.view_transform = view["view_transform"]
    try:
        vs.look = view["look"]
    except TypeError:
        # Looks are named after their view transform: "Punchy" is "AgX - Punchy".
        try:
            vs.look = f"{view['view_transform']} - {view['look']}"
        except TypeError:
            vs.look = view["look"]
    view["look"] = vs.look
    vs.exposure = exposure
    vs.gamma = view["gamma"]


def display_image(px, max_side=None):
    h, w = px.shape[:2]
    img = bpy.data.images.new("BMCP_Post", w, h, alpha=True, float_buffer=True)
    img.pixels.foreach_set(np.ascontiguousarray(px[::-1]).ravel())
    if max_side and max(w, h) > max_side:
        k = max_side / max(w, h)
        img.scale(max(1, round(w * k)), max(1, round(h * k)))
    return img


def save_display(img, path, fmt):
    settings = scene.render.image_settings
    settings.media_type = "IMAGE"
    if fmt == "png":
        settings.file_format = "PNG"
        settings.color_mode = "RGBA"
        settings.color_depth = "16"
        settings.compression = 15
    else:
        settings.file_format = "JPEG"
        settings.color_mode = "RGB"
        settings.quality = 95
    img.save_render(path, scene=scene)


def write(path, writer):
    """Writes through a temporary name, so a failure never leaves half a file."""
    stem, ext = os.path.splitext(path)
    tmp = f"{stem}.bmcp-tmp{ext}"
    try:
        writer(tmp)
        os.replace(tmp, path)
    finally:
        if os.path.exists(tmp):
            os.remove(tmp)


def preview(px, path, view):
    img = display_image(px, PREVIEW)
    try:
        set_view(view, view["exposure"])
        save_display(img, path, "png")
    finally:
        bpy.data.images.remove(img)


def run(index, item):
    w, h = image_size(item["input"])
    scene.render.resolution_x, scene.render.resolution_y = w, h
    src_image = load(item["input"])
    info = {"index": index, "input": item["input"], "size": [w, h]}

    def source(tree):
        node = tree.nodes.new("CompositorNodeImage")
        node.image = src_image
        return node

    def before(tree):
        node = source(tree)
        info["passes"] = [o.name for o in node.outputs]
        return beauty_socket(node)

    def after(tree):
        return process(tree, source(tree), item, info)

    tmp = os.path.join(CFG["tmp"], str(index))
    raw = compose(before, tmp + "_before.exr")
    info["stats"] = stats(raw)
    if item.get("before_preview"):
        preview(raw, item["before_preview"], item["default_view"])
        info["before_preview"] = item["before_preview"]
    del raw
    px = compose(after, tmp + "_after.exr")
    fx = CFG["effects"]
    if fx.get("vignette"):
        vignette(px, fx["vignette"], fx.get("roundness", 0.5))
    view = item["view"]
    outputs = []
    img = None
    try:
        for out in item["outputs"]:
            ev = view["exposure"] + out["ev"]
            fmt = out["format"]
            if fmt == "exr":
                scaled = px.copy()
                scaled[..., :3] *= 2.0 ** ev
                write(out["path"], lambda p: write_exr(scaled, p))
                if out.get("preview"):
                    preview(scaled, out["preview"], item["default_view"])
                st = stats(scaled)
                del scaled
            else:
                if img is None:
                    img = display_image(px)
                set_view(view, ev)
                write(out["path"], lambda p: save_display(img, p, fmt))
                st = stats(px * np.float32(2.0 ** ev))
            outputs.append({"path": out["path"], "ev": out["ev"], "format": fmt, "stats": st,
                            "preview": out.get("preview")})
    finally:
        if img is not None:
            bpy.data.images.remove(img)
    info["outputs"] = outputs
    info["view"] = view
    return info


for i, it in enumerate(CFG["items"]):
    try:
        emit(run(i, it))
    except Exception as e:
        traceback.print_exc()
        emit({"index": i, "input": it["input"], "error": str(e)})
    # Free this input and its guides before the next one.
    for img in list(bpy.data.images):
        if img.type == "IMAGE" or img.type == "MULTILAYER":
            bpy.data.images.remove(img)
