"""Blender MCP (Rust): loader for the native bridge.

Blender can only load add-ons written in Python, so this file exists to hand
control to the Rust module next to it. Everything else lives in bmcp_bridge.
"""

import importlib
import os
import sys
import time

import bpy

_bridge = None
# The copy whose state the panel shows: `_bridge`, or the one a server injected.
# Only `_bridge` was started here, so only it is ever stopped.
_view = None

_MAX_VISIBLE_HISTORY = 15
_STATUS_ICONS = {
    "ok": "CHECKMARK",
    "cancelled": "CANCEL",
    "denied": "LOCKED",
    "error": "ERROR",
}


def _format_time(ts):
    return time.strftime("%H:%M:%S", time.localtime(ts))


class BMCP_OT_copy_pid(bpy.types.Operator):
    bl_idname = "bmcp.copy_pid"
    bl_label = "Copy PID"
    bl_description = "Copy this Blender process ID for session selection or --pid"

    def execute(self, context):
        context.window_manager.clipboard = str(os.getpid())
        self.report({"INFO"}, "Copied Blender PID")
        return {"FINISHED"}


# Libraries that need a key: id, name, page that gives it.
_LIBRARIES = (
    ("sketchfab", "Sketchfab", "https://sketchfab.com/settings/password"),
    ("polypizza", "Poly Pizza", "https://poly.pizza/settings/api"),
)


def _redraw(context):
    for area in context.screen.areas if context.screen else ():
        area.tag_redraw()


class BMCP_OT_set_key(bpy.types.Operator):
    bl_idname = "bmcp.set_key"
    bl_label = "Save API Key"
    bl_description = "Save the API key of this model library"
    bl_options = {"INTERNAL"}

    library: bpy.props.StringProperty(options={"HIDDEN", "SKIP_SAVE"})
    key: bpy.props.StringProperty(name="Key", subtype="PASSWORD", options={"SKIP_SAVE"})

    def invoke(self, context, event):
        return context.window_manager.invoke_props_dialog(self, width=340)

    def draw(self, context):
        layout = self.layout
        for library, name, url in _LIBRARIES:
            if library == self.library:
                layout.label(text=f"Paste your {name} key")
                layout.prop(self, "key", text="")
                layout.operator("wm.url_open", text="Where do I find it?", icon="URL").url = url

    def execute(self, context):
        if not self.key.strip():
            self.report({"WARNING"}, "No key entered")
            return {"CANCELLED"}
        _bridge.save_key(self.library, self.key)
        self.key = ""
        _redraw(context)
        self.report({"INFO"}, "Key saved")
        return {"FINISHED"}


class BMCP_OT_remove_key(bpy.types.Operator):
    bl_idname = "bmcp.remove_key"
    bl_label = "Remove API Key"
    bl_description = "Forget the saved key of this model library"
    bl_options = {"INTERNAL"}

    library: bpy.props.StringProperty(options={"HIDDEN", "SKIP_SAVE"})

    def invoke(self, context, event):
        return context.window_manager.invoke_confirm(self, event)

    def execute(self, context):
        _bridge.save_key(self.library, "")
        _redraw(context)
        return {"FINISHED"}


class _Panel:
    bl_space_type = "VIEW_3D"
    bl_region_type = "UI"
    bl_category = "MCP"


class BMCP_PT_status(_Panel, bpy.types.Panel):
    bl_label = "Rust Blender MCP"

    def draw(self, context):
        people = _view.connection_count() if _view else None
        box = self.layout.box()
        title = box.row()
        title.alert = people is None
        if people is None:
            title.label(text="Stopped", icon="ERROR")
            box.label(text="Turn the extension off and on.")
        elif people == 0:
            title.label(text="Waiting for your AI app", icon="UNLINKED")
            box.label(text="Open it and ask for something.")
        else:
            title.label(text="Connected", icon="CHECKMARK")
            if people > 1:
                box.label(text=f"{people} apps connected")


class BMCP_PT_libraries(_Panel, bpy.types.Panel):
    bl_label = "Model Libraries"
    bl_parent_id = "BMCP_PT_status"

    @classmethod
    def poll(cls, context):
        return _bridge is not None

    def draw(self, context):
        column = self.layout.column()
        row = column.row()
        row.label(text="Poly Haven", icon="CHECKMARK")
        ready = row.row()
        ready.alignment = "RIGHT"
        ready.label(text="Free")
        for (library, name, _), saved in zip(_LIBRARIES, _bridge.saved_keys()):
            row = column.row(align=True)
            row.label(text=name, icon="CHECKMARK" if saved else "LOCKED")
            buttons = row.row(align=True)
            buttons.alignment = "RIGHT"
            buttons.operator("bmcp.set_key", text="Change" if saved else "Add Key").library = library
            if saved:
                buttons.operator("bmcp.remove_key", text="", icon="X").library = library


class BMCP_OT_clear_history(bpy.types.Operator):
    bl_idname = "bmcp.clear_history"
    bl_label = "Clear History"
    bl_description = "Clear the recent MCP call history"
    bl_options = {"INTERNAL"}

    @classmethod
    def poll(cls, context):
        return _bridge is not None

    def execute(self, context):
        _view.clear_history()
        return {"FINISHED"}


class BMCP_PT_history(_Panel, bpy.types.Panel):
    bl_label = "History"
    bl_parent_id = "BMCP_PT_status"
    bl_options = {"DEFAULT_CLOSED"}

    @classmethod
    def poll(cls, context):
        return _bridge is not None

    def draw(self, context):
        layout = self.layout
        entries = _view.history()
        if not entries:
            layout.label(text="No calls yet.")
            return
        col = layout.column(align=True)
        for ts, op, status, ms, err in entries[:_MAX_VISIBLE_HISTORY]:
            row = col.row(align=True)
            row.alert = status != "ok"
            row.label(text=f"{_format_time(ts)}  {op}", icon=_STATUS_ICONS.get(status, "INFO"))
            timing = row.row()
            timing.alignment = "RIGHT"
            timing.label(text=f"{ms} ms")
            if err:
                sub = col.row()
                sub.alert = True
                sub.label(text=err)
        layout.operator("bmcp.clear_history", text="Clear", icon="TRASH")


class BMCP_PT_details(_Panel, bpy.types.Panel):
    bl_label = "Details"
    bl_parent_id = "BMCP_PT_status"
    bl_options = {"DEFAULT_CLOSED"}

    def draw(self, context):
        layout = self.layout
        row = layout.row()
        row.label(text=f"Process ID  {os.getpid()}")
        row.operator("bmcp.copy_pid", text="", icon="COPYDOWN")
        if _bridge:
            layout.label(text=f"Version  {_bridge.__version__}")
        guide = layout.operator("wm.url_open", text="Setup Guide", icon="HELP")
        guide.url = "https://github.com/EL4CTEO/rust-blender-mcp#install"


_classes = (
    BMCP_OT_copy_pid,
    BMCP_OT_set_key,
    BMCP_OT_remove_key,
    BMCP_OT_clear_history,
    BMCP_PT_status,
    BMCP_PT_libraries,
    BMCP_PT_history,
    BMCP_PT_details,
)


def register():
    global _bridge, _view
    for cls in _classes:
        bpy.utils.register_class(cls)
    # A background Blender (renders, the extension installer) has no event
    # loop to serve from, and must not hold the native module open: the
    # server injects and drives its own bridge there.
    if not bpy.app.background:
        _bridge = importlib.import_module(".bmcp_bridge", __package__)
        _bridge.start()
        _view = _bridge
        if _bridge.connection_count() is None:
            for name, mod in list(sys.modules.items()):
                if (
                    name.endswith("bmcp_bridge")
                    and mod is not _bridge
                    and hasattr(mod, "history")
                    and mod.connection_count() is not None
                ):
                    _view = mod
                    break


def unregister():
    global _bridge, _view
    _view = None
    if _bridge is not None:
        _bridge.stop()
        _bridge = None
    for cls in reversed(_classes):
        bpy.utils.unregister_class(cls)
