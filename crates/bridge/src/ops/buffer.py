# render action=buffer: the layers and passes of the last foreground render,
# with statistics, optionally written out one file per pass.
import bpy
import fnmatch
import os
import re
import tempfile

import numpy as np
import OpenImageIO as oiio

# Depth beyond this is the empty background, not a surface.
FAR = 1e9


def snapshot_settings(s):
    return {k: getattr(s, k) for k in ("media_type", "file_format", "color_depth", "exr_codec", "color_mode")}


def restore_settings(s, saved):
    s.media_type = saved["media_type"]
    for k in ("file_format", "color_depth", "exr_codec", "color_mode"):
        try:
            setattr(s, k, saved[k])
        except (TypeError, ValueError):
            pass


def dump(scene, img, path):
    """Writes the whole render result as a multilayer EXR."""
    s = scene.render.image_settings
    saved = snapshot_settings(s)
    try:
        s.media_type = "MULTI_LAYER_IMAGE"
        s.file_format = "OPEN_EXR_MULTILAYER"
        s.color_depth = "32"
        s.exr_codec = "ZIP"
        try:
            img.save_render(path, scene=scene)
        except RuntimeError as e:
            raise ValueError("the render result holds no image (%s); render with action=run first" % e)
    finally:
        restore_settings(s, saved)


def save_png_view(scene, img, path):
    """The Combined pass as the render looks: with the scene's view transform."""
    s = scene.render.image_settings
    saved = snapshot_settings(s)
    try:
        s.media_type = "IMAGE"
        s.file_format = "PNG"
        s.color_depth = "16"
        s.color_mode = "RGBA"
        img.save_render(path, scene=scene)
    finally:
        restore_settings(s, saved)


def read(path):
    passes = []
    inp = oiio.ImageInput.open(path)
    if inp is None:
        raise ValueError("cannot read the render dump: %s" % oiio.geterror())
    try:
        i = 0
        while inp.seek_subimage(i, 0):
            spec = inp.spec()
            names = list(spec.channelnames)
            full = spec.getattribute("name") or ".".join(names[0].split(".")[:-1]) or "Combined"
            layer, _, pname = full.rpartition(".")
            px = inp.read_image(i, 0, 0, spec.nchannels, oiio.FLOAT)
            passes.append({
                "layer": layer, "pass": pname, "name": full,
                "channels": [n.rpartition(".")[2] for n in names],
                "width": spec.width, "height": spec.height,
                "pixels": np.asarray(px, dtype=np.float32).reshape(spec.height, spec.width, spec.nchannels),
            })
            i += 1
    finally:
        inp.close()
    return passes


def is_depth(p):
    return p["pass"].lower() in ("depth", "z")


def stats(p):
    px = p["pixels"]
    out = {}
    extra = {}
    for c, ch in enumerate(p["channels"]):
        v = px[:, :, c]
        ok = np.isfinite(v)
        if is_depth(p):
            bg = ok & (v >= FAR)
            extra["background_pixels"] = int(bg.sum())
            ok &= v < FAR
        vals = v[ok]
        if vals.size == 0:
            out[ch] = {"min": None, "max": None, "mean": None}
        else:
            out[ch] = {"min": round(float(vals.min()), 6), "max": round(float(vals.max()), 6),
                       "mean": round(float(vals.mean()), 6)}
    return out, extra


def wanted(passes, patterns):
    if not patterns:
        return passes
    out = []
    for pat in patterns:
        hit = [p for p in passes
               if fnmatch.fnmatchcase(p["name"].lower(), pat.lower())
               or fnmatch.fnmatchcase(p["pass"].lower(), pat.lower())]
        if not hit:
            raise ValueError("no pass matches '%s'. Passes: %s" % (pat, ", ".join(p["name"] for p in passes)))
        out += [p for p in hit if not any(p is q for q in out)]
    return out


def file_name(p, ext):
    stem = re.sub(r"[^A-Za-z0-9_.-]+", "_", "%s_%s" % (p["layer"], p["pass"]) if p["layer"] else p["pass"])
    return stem + "." + ext


def write_exr(p, path):
    h, w, n = p["pixels"].shape
    spec = oiio.ImageSpec(w, h, n, oiio.FLOAT)
    spec.channelnames = tuple(p["channels"])
    spec.attribute("compression", "zip")
    out = oiio.ImageOutput.create(path)
    if out is None or not out.open(path, spec):
        raise ValueError("cannot write %s: %s" % (path, oiio.geterror()))
    ok = out.write_image(p["pixels"])
    out.close()
    if not ok:
        raise ValueError("cannot write %s" % path)


def to_display(p):
    """A pass mapped to 0..1 for PNG, and how."""
    px = p["pixels"].astype(np.float32)
    name = p["pass"].lower()
    if is_depth(p):
        v = px[:, :, :1]
        fg = np.isfinite(v) & (v < FAR)
        if fg.any():
            lo, hi = float(v[fg].min()), float(v[fg].max())
            span = hi - lo if hi > lo else 1.0
            norm = np.where(fg, (v - lo) / span, 1.0)
        else:
            lo = hi = None
            norm = np.ones_like(v)
        return norm, "depth normalised from %s to %s, near black, background white" % (lo, hi)
    if name == "normal":
        return np.clip(px * 0.5 + 0.5, 0, 1), "normals mapped from -1..1 to 0..1"
    if name in ("mist", "alpha", "ao") or name.endswith("col"):
        return np.clip(px, 0, 1), "values clamped to 0..1"
    finite = px[np.isfinite(px)]
    if finite.size and (finite.min() < 0 or finite.max() > 1):
        lo, hi = float(finite.min()), float(finite.max())
        span = hi - lo if hi > lo else 1.0
        return np.clip((px - lo) / span, 0, 1), "normalised from %s to %s" % (round(lo, 6), round(hi, 6))
    return np.clip(px, 0, 1), "values as they are"


def write_png(p, path):
    disp, how = to_display(p)
    h, w, n = disp.shape
    if n == 2 or n > 4:
        disp = disp[:, :, :1]
        n = 1
    spec = oiio.ImageSpec(w, h, n, oiio.UINT16)
    out = oiio.ImageOutput.create(path)
    if out is None or not out.open(path, spec):
        raise ValueError("cannot write %s: %s" % (path, oiio.geterror()))
    ok = out.write_image(np.ascontiguousarray(disp, dtype=np.float32))
    out.close()
    if not ok:
        raise ValueError("cannot write %s" % path)
    return how


def run(a):
    scene = bpy.context.scene
    img = bpy.data.images.get("Render Result")
    if img is None:
        raise ValueError("there is no render result yet; render with action=run first")
    fmt = (a.get("file_format") or "exr").strip().lower()
    if fmt not in ("exr", "png"):
        raise ValueError("file_format for buffer must be exr or png")
    fd, tmp = tempfile.mkstemp(prefix="bmcp_buffer_", suffix=".exr")
    os.close(fd)
    try:
        dump(scene, img, tmp)
        passes = read(tmp)
    finally:
        try:
            os.remove(tmp)
        except OSError:
            pass
    if not passes:
        raise ValueError("the render result holds no passes; render with action=run first")
    chosen = wanted(passes, a.get("passes") or [])
    out_dir = a.get("output")
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)
    listed = []
    for p in passes:
        st, extra = stats(p)
        entry = {"layer": p["layer"], "pass": p["pass"], "name": p["name"],
                 "channels": "".join(p["channels"]) if all(len(c) == 1 for c in p["channels"]) else p["channels"],
                 "size": [p["width"], p["height"]], "stats": st}
        entry.update(extra)
        if out_dir and any(p is q for q in chosen):
            path = os.path.join(out_dir, file_name(p, fmt))
            if fmt == "exr":
                write_exr(p, path)
            elif p["pass"] == "Combined" and p["layer"] == scene.view_layers[0].name and len(scene.view_layers) == 1:
                save_png_view(scene, img, path)
                entry["png"] = "the render as it looks, with the scene's view transform"
            else:
                entry["png"] = write_png(p, path)
            entry["file"] = path
            entry["bytes"] = os.path.getsize(path)
        listed.append(entry)
    return {"passes": listed, "written": sum(1 for e in listed if "file" in e),
            "format": fmt if out_dir else None, "output": out_dir}
