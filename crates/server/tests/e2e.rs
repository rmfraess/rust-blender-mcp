//! End-to-end test: the real server over MCP stdio driving a real headless
//! Blender. Needs Blender installed, so it is ignored by default:
//!
//!     cargo build && cargo test -p rust-blender-mcp --test e2e -- --ignored

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<Value>,
    next: u64,
    /// Progress notifications seen while waiting for replies.
    progress: usize,
}

struct Outcome {
    error: bool,
    text: String,
    images: usize,
    data: Value,
}

impl Mcp {
    fn start() -> Self {
        Self::start_with(&[])
    }

    fn start_with(args: &[&str]) -> Self {
        Self::start_env(args, &[])
    }

    fn start_env(args: &[&str], env: &[(&str, &str)]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rust-blender-mcp"))
            .args(args)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("server starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, replies) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        let mut mcp = Self {
            child,
            stdin,
            replies,
            next: 1,
            progress: 0,
        };
        let init = mcp.request("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "e2e", "version": "0"}}));
        assert_eq!(init["result"]["serverInfo"]["name"], "rust-blender-mcp");
        mcp.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        mcp
    }

    fn send(&mut self, msg: &Value) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let reply = self
                .replies
                .recv_timeout(Duration::from_secs(180))
                .expect("server replies in time");
            if reply["id"] == json!(id) {
                return reply;
            }
            if reply["method"] == "notifications/progress" {
                self.progress += 1;
            }
        }
    }

    fn call(&mut self, tool: &str, args: Value) -> Outcome {
        self.call_meta(tool, args, json!({}))
    }

    fn call_meta(&mut self, tool: &str, args: Value, meta: Value) -> Outcome {
        let reply = self.request(
            "tools/call",
            json!({"name": tool, "arguments": args, "_meta": meta}),
        );
        assert!(
            reply.get("error").is_none(),
            "{tool}: protocol error {reply}"
        );
        let result = &reply["result"];
        let content = result["content"].as_array().cloned().unwrap_or_default();
        Outcome {
            error: result["isError"].as_bool().unwrap_or(false),
            text: content
                .iter()
                .filter_map(|c| c["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            images: content.iter().filter(|c| c["type"] == "image").count(),
            data: result["structuredContent"].clone(),
        }
    }

    fn ok(&mut self, tool: &str, args: Value) -> Outcome {
        let out = self.call(tool, args);
        assert!(!out.error, "{tool} failed: {}", out.text);
        out
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

#[test]
#[ignore = "needs Blender installed"]
fn render_reports_the_written_file_and_cropped_preview() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok(
        "set",
        json!({"target": "scene", "values": {
            "render.image_settings.file_format": "BMP",
            "render.image_settings.color_mode": "BW",
            "render.use_border": true,
            "render.use_crop_to_border": true,
            "render.border_max_x": 0.5,
            "render.border_max_y": 0.5
        }}),
    );

    let requested =
        std::env::temp_dir().join(format!("bmcp_e2e_render_{}.png", std::process::id()));
    let written = requested.with_extension("bmp");
    std::fs::write(&requested, b"pre-existing file").unwrap();
    let out = mcp.ok(
        "render",
        json!({"engine": "CYCLES", "resolution": [96, 64], "samples": 1,
               "preview_size": 96, "output": requested}),
    );
    assert_eq!(out.images, 1, "{}", out.text);
    assert_eq!(out.data["canvas_size"], json!([96, 64]));
    assert_eq!(out.data["preview_size"], json!([48, 32]));
    assert_eq!(out.data["region"]["crop_to_region"], true);
    assert_eq!(out.data["file_format"], "BMP");
    let reported = std::path::Path::new(out.data["output"]["path"].as_str().unwrap());
    assert_eq!(
        reported.canonicalize().unwrap(),
        written.canonicalize().unwrap()
    );
    let bytes = std::fs::read(&written).unwrap();
    assert!(bytes.starts_with(b"BM"));
    assert_eq!(out.data["output"]["size_bytes"], bytes.len());
    assert_eq!(std::fs::read(&requested).unwrap(), b"pre-existing file");
    std::fs::remove_file(&requested).unwrap();
    std::fs::remove_file(&written).unwrap();

    let settings = mcp.ok(
        "exec",
        json!({"code": "(C.scene.render.image_settings.file_format, C.scene.render.image_settings.color_mode)",
               "read_only": true}),
    );
    assert!(settings.text.contains("('BMP', 'BW')"), "{}", settings.text);
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn animation_actions_and_key_values() {
    let mut m = Mcp::start_with(&["--factory-startup"]);
    m.ok("session", json!({"action":"launch","headless":true}));
    m.ok("exec",json!({"code":"o=D.objects['Cube']\no.shape_key_add(name='Basis')\nk=o.shape_key_add(name='Smile')\nk.keyframe_insert('value',frame=7)"}));
    let get = json!({"action":"get","target":"object:Cube"});
    assert!(m.ok("animate", get.clone()).text.contains("Smile"));
    let bad=m.call("animate",json!({"action":"key","target":"object:Cube","keys":[{"path":"location","index":0,"frame":7,"value":[3,4,5]}]}));
    assert!(bad.error);
    m.ok(
        "exec",
        json!({"code":"assert tuple(D.objects['Cube'].location)==(0,0,0)"}),
    );
    let key = |name: &str, frame: f64, value: i32, mode: &str| json!({"action":"key","target":format!("object:{name}"),"keys":[{"path":"location","index":0,"frame":frame,"value":value}],"interpolation":mode});
    let far = m.ok("animate", key("Cube", 100000.1, 3, "CONSTANT"));
    assert!(far.text.contains("(CONSTANT)"), "{}", far.text);
    let mixed = m.ok("animate", key("Cube", 1.0, 2, "LINEAR"));
    assert!(mixed.text.contains("(MIXED)"), "{}", mixed.text);
    m.ok(
        "object",
        json!({"action":"duplicate","objects":["Cube"],"linked":false,"name":"Copy"}),
    );
    m.ok("animate", key("Copy", 1.0, 9, "LINEAR"));
    m.ok("exec",json!({"code":"C.scene.frame_set(1)\nassert D.objects['Cube'].location.x==2 and D.objects['Copy'].location.x==9"}));
    m.ok(
        "animate",
        json!({"action":"clear","target":"object:Copy","path":"location"}),
    );
    let original = m.ok("animate", get);
    m.ok("session", json!({"action":"close"}));
    assert!(original.text.contains("1:2,"), "{}", original.text);
}

#[test]
#[ignore = "needs Blender installed"]
fn full_workflow() {
    let mut mcp = Mcp::start();

    let tools = mcp.request("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in [
        "exec",
        "scene",
        "inspect",
        "look",
        "render",
        "nodes",
        "file",
        "undo",
        "assets",
        "session",
        "object",
        "set",
        "modifier",
        "material",
        "mesh_edit",
        "uv",
        "bake",
        "animate",
        "stage",
        "measure",
    ] {
        assert!(names.contains(&expected), "tool {expected} is missing");
    }
    assert_eq!(names.len(), 21, "tools: {names:?}");
    for merged in ["docs", "mesh_get", "mesh_set", "check", "export", "import"] {
        assert!(!names.contains(&merged), "{merged} should have been merged");
    }

    let launched = mcp.ok("session", json!({"action": "launch", "headless": true}));
    assert!(launched.text.contains("headless"), "{}", launched.text);
    let pid: u32 = launched
        .text
        .split_once("pid ")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();

    let invalid_timeout = mcp.call("exec", json!({"code": "42", "timeout_s": 1e100}));
    assert!(
        invalid_timeout.error && invalid_timeout.text.contains("timeout_s"),
        "{}",
        invalid_timeout.text
    );
    let timeout = mcp.call(
        "exec",
        json!({"code": "while True: pass", "timeout_s": 0.1}),
    );
    assert!(
        timeout.error && timeout.text.contains("interrupted"),
        "{}",
        timeout.text
    );
    let clean = mcp.ok("file", json!({}));
    assert!(clean.text.contains("unsaved changes: no"), "{}", clean.text);

    // Cancelling the MCP request also interrupts the work in Blender.
    let id = mcp.next;
    mcp.next += 1;
    mcp.send(&json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": "exec", "arguments": {
            "code": "while True: pass", "timeout_s": 30, "read_only": true
        }}
    }));
    std::thread::sleep(Duration::from_millis(300));
    let cancelled = Instant::now();
    mcp.send(&json!({
        "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}
    }));
    mcp.ok("scene", json!({}));
    assert!(
        cancelled.elapsed() < Duration::from_secs(10),
        "the request kept Blender busy after cancellation"
    );

    // Geometry in, as one transaction with a diff.
    let made = mcp.ok(
        "mesh_edit",
        json!({"op": "set_geometry", "objects": ["E2E_Pyramid"], "verts": [[0,0,0],[1,0,0],[1,1,0],[0,1,0],[0.5,0.5,1]], "faces": [[0,3,2,1],[0,1,4],[1,2,4],[2,3,4],[3,0,4]]}),
    );
    assert!(
        made.text.contains("Created mesh E2E_Pyramid") && made.text.contains("+ E2E_Pyramid"),
        "{}",
        made.text
    );

    // The analysis sees a closed, correctly wound solid.
    let checked = mcp.ok(
        "measure",
        json!({"action": "check", "objects": ["E2E_Pyramid"], "profile": "print"}),
    );
    assert!(
        checked.text.contains("watertight") && checked.text.contains("0 error(s)"),
        "{}",
        checked.text
    );

    // A failing script changes nothing.
    let failed = mcp.call(
        "exec",
        json!({"code": "D.objects['E2E_Pyramid'].location.z = 42\nraise RuntimeError('boom')"}),
    );
    assert!(
        failed.error && failed.text.contains("boom") && failed.text.contains("rolled back"),
        "{}",
        failed.text
    );
    let z = mcp.ok(
        "exec",
        json!({"code": "D.objects['E2E_Pyramid'].location.z", "read_only": true}),
    );
    assert!(z.text.contains("=> 0.0"), "{}", z.text);

    // The guarded policy refuses process access.
    let denied = mcp.call("exec", json!({"code": "import subprocess"}));
    assert!(
        denied.error && denied.text.contains("not allowed"),
        "{}",
        denied.text
    );

    // The guarded policy refuses operators that discard or overwrite the scene.
    for op in [
        "bpy.ops.wm.read_factory_settings()",
        "bpy.ops.wm.read_homefile()",
        "bpy.ops.wm.revert_mainfile()",
        "bpy.ops.wm.open_mainfile(filepath='/tmp/other.blend')",
        "bpy.ops.wm.save_as_mainfile(filepath='/tmp/other.blend')",
        "bpy.ops.wm.save_homefile()",
        "bpy.ops.wm.save_mainfile()",
        "bpy.ops.wm.save_userpref()",
        "bpy.ops.wm.recover_last_session()",
        "getattr(bpy.ops.wm, 'read_factory_settings')()",
    ] {
        let denied = mcp.call("exec", json!({"code": op}));
        assert!(
            denied.error && denied.text.contains("Blocked by the guarded exec policy"),
            "{op}: {}",
            denied.text
        );
    }

    // Node trees as data, round-tripped.
    mcp.ok(
        "nodes",
        json!({"action": "apply", "target": "material:E2E_Mat", "clear": true, "spec": {
            "nodes": [
                {"id": "Noise", "type": "ShaderNodeTexNoise", "inputs": {"Scale": 12}},
                {"id": "BSDF", "type": "ShaderNodeBsdfPrincipled"},
                {"id": "Out", "type": "ShaderNodeOutputMaterial"}],
            "links": [["Noise", "Color", "BSDF", "Base Color"], ["BSDF", "BSDF", "Out", "Surface"]]}}),
    );
    let dumped = mcp.ok(
        "nodes",
        json!({"action": "get", "target": "material:E2E_Mat"}),
    );
    assert!(
        dumped.text.contains("\"Scale\":12")
            && dumped
                .text
                .contains("[\"Noise\",\"Color\",\"BSDF\",\"Base Color\"]"),
        "{}",
        dumped.text
    );

    // Seeing, reading, documenting.
    let seen = mcp.ok("look", json!({"targets": ["E2E_Pyramid"], "size": 256}));
    assert_eq!(seen.images, 1, "{}", seen.text);
    let listed = mcp.ok("scene", json!({"name": "E2E_*"}));
    assert!(listed.text.contains("E2E_Pyramid  MESH"), "{}", listed.text);
    let doc = mcp.ok("inspect", json!({"action": "docs", "query": "mesh.bevel"}));
    assert!(doc.text.contains("offset"), "{}", doc.text);

    // Out to disk and back.
    let path = std::env::temp_dir().join(format!("bmcp_e2e_{}.glb", std::process::id()));
    let path_s = path.to_string_lossy().replace('\\', "/");
    mcp.ok("exec", json!({"code": "D.objects.new('E2E_Unlinked', None)\nC.view_layer.objects.active = D.objects['Cube']\nD.objects['Cube'].select_set(True)"}));
    let selection = json!({"code": "(C.view_layer.objects.active.name, sorted(o.name for o in C.selected_objects))", "read_only": true});
    let before = mcp.ok("exec", selection.clone());
    let failed_export = mcp.call(
        "file",
        json!({"action": "export", "path": path_s, "objects": ["E2E_Pyramid", "E2E_Unlinked"]}),
    );
    assert!(
        failed_export.error && failed_export.text.contains("view layer"),
        "{}",
        failed_export.text
    );
    assert_eq!(mcp.ok("exec", selection).text, before.text);

    let exported = mcp.ok(
        "file",
        json!({"action": "export", "path": path_s, "objects": ["E2E_Pyr*", "E2E_Pyramid"], "preset": "godot"}),
    );
    assert!(
        exported.text.contains("Exported 1 object(s)"),
        "{}",
        exported.text
    );
    assert!(
        path.metadata().map(|m| m.len() > 100).unwrap_or(false),
        "export wrote no file"
    );
    let imported = mcp.ok("file", json!({"action": "import", "path": path_s}));
    assert!(
        imported.text.contains("+ E2E_Pyramid.001"),
        "{}",
        imported.text
    );
    let undone = mcp.ok("undo", json!({}));
    assert!(
        undone.text.contains("Undid 1") && undone.text.contains("- E2E_Pyramid.001"),
        "{}",
        undone.text
    );
    let _ = std::fs::remove_file(&path);

    structured_tools(&mut mcp);
    prompts_and_resources(&mut mcp);
    policies(pid);

    let closed = mcp.ok("session", json!({"action": "close"}));
    assert!(closed.text.contains("Closed"), "{}", closed.text);
}

/// The tools that replace scripts for everyday work.
fn structured_tools(mcp: &mut Mcp) {
    let has = |out: &Outcome, needle: &str| {
        assert!(
            out.text.contains(needle),
            "expected '{needle}' in: {}",
            out.text
        );
    };
    let made = mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Box", "location": [4, 0, 3], "options": {"size": 2}}),
    );
    has(&made, "Created mesh 'E2E_Box'");
    let bad = mcp.call("object", json!({"action": "create", "kind": "teapot"}));
    assert!(bad.error && bad.text.contains("Kinds:"), "{}", bad.text);

    let dropped = mcp.ok("object", json!({"action": "drop", "objects": ["E2E_B*"]}));
    has(&dropped, "lowered 2");
    let set = mcp.ok(
        "set",
        json!({"target": "object:E2E_Box", "values": {"location[0]": 5, "display_type": "WIRE"}}),
    );
    has(&set, "location[0]: 4 -> 5");
    let wrong = mcp.call(
        "set",
        json!({"target": "object:E2E_Box", "values": {"display_type": "NOPE"}}),
    );
    assert!(
        wrong.error && wrong.text.contains("BOUNDS"),
        "{}",
        wrong.text
    );

    has(
        &mcp.ok(
            "modifier",
            json!({"objects": ["E2E_Box"], "type": "BEVEL", "props": {"width": 0.1, "segments": 2}}),
        ),
        "added Bevel",
    );
    has(
        &mcp.ok(
            "modifier",
            json!({"action": "apply", "objects": ["E2E_Box"]}),
        ),
        "applied Bevel",
    );
    has(
        &mcp.ok(
            "material",
            json!({"name": "E2E_Paint", "base_color": [0.1, 0.4, 0.9], "roughness": 0.4, "objects": ["E2E_Box"]}),
        ),
        "Assigned to 1 object(s)",
    );
    has(&mcp.ok("material", json!({"action": "list"})), "E2E_Paint");

    has(
        &mcp.ok(
            "mesh_edit",
            json!({"objects": ["E2E_Box"], "op": "triangulate"}),
        ),
        "Triangulate",
    );
    let vague = mcp.call(
        "mesh_edit",
        json!({"objects": ["E2E_Box"], "op": "decimate"}),
    );
    assert!(
        vague.error && vague.text.contains("ratio"),
        "{}",
        vague.text
    );
    has(
        &mcp.ok(
            "mesh_edit",
            json!({"objects": ["E2E_Box"], "op": "convex_hull"}),
        ),
        "ConvexHull",
    );
    has(
        &mcp.ok(
            "measure",
            json!({"action": "check", "objects": ["E2E_Box"], "profile": "print"}),
        ),
        "watertight",
    );
    has(
        &mcp.ok("uv", json!({"objects": ["E2E_Box"], "method": "smart"})),
        "all inside 0-1",
    );

    has(
        &mcp.ok(
            "measure",
            json!({"action": "distance", "objects": ["E2E_Box", "E2E_Pyramid"]}),
        ),
        "apart at the closest point",
    );
    has(
        &mcp.ok("measure", json!({"action": "overlaps"})),
        "No intersecting surfaces",
    );
    has(
        &mcp.ok(
            "measure",
            json!({"action": "raycast", "origin": [5, 0, 50]}),
        ),
        "Hit E2E_Box",
    );

    has(
        &mcp.ok(
            "animate",
            json!({"action": "key", "target": "object:E2E_Box", "interpolation": "LINEAR", "keys": [
                {"path": "location", "frame": 1, "value": [5, 0, 1]},
                {"path": "location", "frame": 3, "value": [5, 0, 4]}]}),
        ),
        "location[2]: 2 key(s) 1:1, 3:4 (LINEAR)",
    );
    has(
        &mcp.ok(
            "animate",
            json!({"action": "range", "frame_start": 1, "frame_end": 3, "fps": 30}),
        ),
        "Frames 1-3 at 30 fps",
    );

    has(
        &mcp.ok(
            "stage",
            json!({"targets": ["E2E_Box"], "camera": "iso", "lighting": "studio", "ground": "plane", "resolution": [96, 64]}),
        ),
        "Stage_Camera",
    );
    let baked = mcp.ok(
        "bake",
        json!({"object": "E2E_Box", "kind": "ao", "size": 64, "samples": 1}),
    );
    assert_eq!(baked.images, 1, "{}", baked.text);
    let shown = mcp.ok("look", json!({"view": "image", "targets": ["E2E_Box_ao"]}));
    assert_eq!(shown.images, 1, "{}", shown.text);

    // An animation render reports progress to a client that asks for it.
    let before = mcp.progress;
    let rendered = mcp.call_meta(
        "render",
        json!({"frames": [1, 3, 1], "engine": "BLENDER_WORKBENCH", "preview_size": 128}),
        json!({"progressToken": "e2e-render"}),
    );
    assert!(
        !rendered.error && rendered.text.contains("Rendered 3 of 3 frames"),
        "{}",
        rendered.text
    );
    assert!(
        mcp.progress - before >= 3,
        "expected 3 progress notifications, saw {}",
        mcp.progress - before
    );

    has(
        &mcp.ok(
            "object",
            json!({"action": "delete", "objects": ["E2E_Box", "Stage_*"]}),
        ),
        "Deleted",
    );
}

fn prompts_and_resources(mcp: &mut Mcp) {
    let prompts = mcp.request("prompts/list", json!({}));
    let names: Vec<&str> = prompts["result"]["prompts"]
        .as_array()
        .expect("prompts are listed")
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert!(
        names.contains(&"game_asset") && names.contains(&"print_ready"),
        "{names:?}"
    );
    let prompt = mcp.request(
        "prompts/get",
        json!({"name": "game_asset", "arguments": {"asset": "a barrel for Godot"}}),
    );
    let text = prompt["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("a barrel for Godot"), "{prompt}");

    let resources = mcp.request("resources/list", json!({}));
    assert_eq!(
        resources["result"]["resources"].as_array().map(|r| r.len()),
        Some(3),
        "{resources}"
    );
    let scene = mcp.request("resources/read", json!({"uri": "blender://scene"}));
    let text = scene["result"]["contents"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("E2E_Pyramid"), "{scene}");
    let missing = mcp.request("resources/read", json!({"uri": "blender://nope"}));
    assert!(missing.get("error").is_some(), "{missing}");
}

/// Servers started with restrictions, talking to the same Blender.
fn policies(pid: u32) {
    let pid_arg = pid.to_string();
    let mut read_only = Mcp::start_with(&["--read-only", "--pid", &pid_arg]);
    let seen = read_only.ok("scene", json!({}));
    assert!(seen.text.contains("E2E_Pyramid"), "{}", seen.text);
    let denied = read_only.call("object", json!({"action": "create", "kind": "cube"}));
    assert!(
        denied.error && denied.text.contains("read-only"),
        "{}",
        denied.text
    );
    let measured = read_only.ok("measure", json!({"action": "bounds"}));
    assert!(measured.text.contains("E2E_Pyramid"), "{}", measured.text);
    let switched = read_only.call("session", json!({"action": "use", "pid": 0}));
    assert!(
        switched.error && switched.text.contains("pinned"),
        "{}",
        switched.text
    );
    let closed = read_only.call("session", json!({"action": "close", "pid": pid}));
    assert!(
        closed.error && closed.text.contains("it launched"),
        "{}",
        closed.text
    );
    drop(read_only);

    let mut no_exec = Mcp::start_with(&["--exec", "off", "--pid", &pid_arg]);
    let denied = no_exec.call("exec", json!({"code": "1 + 1"}));
    assert!(denied.error, "{}", denied.text);
    // The structured tools still work without Python.
    let made = no_exec.ok(
        "object",
        json!({"action": "create", "kind": "empty", "name": "E2E_NoExec"}),
    );
    assert!(made.text.contains("E2E_NoExec"), "{}", made.text);
    no_exec.ok(
        "object",
        json!({"action": "delete", "objects": ["E2E_NoExec"]}),
    );
}

#[test]
#[ignore = "needs Blender installed"]
fn animation_range_reports_stored_bounds() {
    let mut mcp = Mcp::start_with(&["--factory-startup"]);
    mcp.ok("session", json!({"action":"launch","headless":true}));
    let updated = mcp.ok(
        "animate",
        json!({"action":"range","frame_start":-10,"frame_end":20,"fps":24}),
    );
    let actual = mcp.ok("animate", json!({"action":"range"}));
    mcp.ok("session", json!({"action":"close"}));
    assert!(updated.text.contains("Frames 0-20 at 24 fps (0.875 s)"));
    assert_eq!(updated.text.lines().next(), actual.text.lines().next());
}

#[test]
#[ignore = "needs Blender installed"]
fn headless_launch_supports_factory_startup() {
    let mut mcp = Mcp::start();
    let launched = mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    assert!(launched.text.contains("headless"), "{}", launched.text);
    mcp.ok("scene", json!({}));
    mcp.ok("session", json!({"action": "close"}));
    drop(mcp);

    let mut flagged = Mcp::start_with(&["--factory-startup"]);
    let launched = flagged.ok("session", json!({"action": "launch", "headless": true}));
    assert!(launched.text.contains("headless"), "{}", launched.text);
    flagged.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn mesh_selection_change_counts_and_uv_units() {
    let mut m = Mcp::start_with(&["--factory-startup"]);
    m.ok("session", json!({"action":"launch","headless":true}));
    let empty = m.call(
        "mesh_edit",
        json!({"objects":["Cube"],"op":"bevel","distance":0.1,"select":{"indices":[]}}),
    );
    assert!(
        empty.error && empty.text.contains("indices"),
        "{}",
        empty.text
    );
    m.ok("exec",json!({"code":"import bpy\nassert len(D.objects['Cube'].data.polygons)==6\nD.materials.new('Paint')\nbpy.ops.mesh.primitive_plane_add()\nC.scene.unit_settings.system='METRIC'\nC.scene.unit_settings.scale_length=0.01"}));
    for args in [
        json!({"objects":["Cube"],"op":"set_sharp","select":{"indices":[0]}}),
        json!({"objects":["Cube"],"op":"set_face_material","material":"Paint","select":{"indices":[0]}}),
    ] {
        for count in [1, 0] {
            let r = m.ok("mesh_edit", args.clone());
            assert_eq!(r.data["objects"][0]["changed"], count, "{}", r.text);
        }
    }
    m.ok(
        "uv",
        json!({"method":"planar","axis":"Z","objects":["Plane"],"physical_scale":[1,1]}),
    );
    m.ok("exec",json!({"code":"u=[v.vector.x for v in D.objects['Plane'].data.uv_layers.active.uv]\nassert abs(max(u)-min(u)-0.02)<1e-6"}));
    let clash = m.call(
        "uv",
        json!({"method":"planar","objects":["Plane"],"layer":"position"}),
    );
    assert!(clash.error, "{}", clash.text);
    m.ok(
        "exec",
        json!({"code":"assert len(D.objects['Plane'].data.uv_layers)==1"}),
    );
    m.ok("session", json!({"action":"close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn file_new_can_start_without_any_objects() {
    /// Sorted names of every object in the file, linked to a scene or not.
    fn objects(mcp: &mut Mcp) -> Vec<String> {
        let out = mcp.ok(
            "exec",
            json!({"code": "import json\nprint('OBJECTS ' + json.dumps(sorted(o.name for o in D.objects)))",
                   "read_only": true}),
        );
        let line = out
            .text
            .lines()
            .find_map(|l| l.split_once("OBJECTS "))
            .unwrap_or_else(|| panic!("no object list: {}", out.text));
        serde_json::from_str(line.1.trim()).unwrap()
    }
    let startup = ["Camera", "Cube", "Light"];

    let mut mcp = Mcp::start();

    // The option is in the published schema: a boolean nobody has to pass
    // (the schema leaves out defaults that are off).
    let listing = mcp.request("tools/list", json!({}));
    let file = listing["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "file")
        .unwrap();
    let empty = &file["inputSchema"]["properties"]["empty"];
    assert_eq!(empty["type"], "boolean", "{empty}");
    assert!(empty.get("default").is_none(), "{empty}");
    let required = file["inputSchema"]["required"].as_array();
    assert!(!required.is_some_and(|r| r.contains(&json!("empty"))));

    // Launching, and new without the option or with it off, keep the startup scene.
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    assert_eq!(objects(&mut mcp), startup);
    for args in [
        json!({"action": "new"}),
        json!({"action": "new", "empty": false}),
    ] {
        let out = mcp.ok("file", args.clone());
        assert!(out.text.contains("startup scene"), "{args}: {}", out.text);
        assert_eq!(objects(&mut mcp), startup, "{args}");
    }

    // Unsaved changes are refused in the same words with or without the option.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "Unsaved"}),
    );
    let before = objects(&mut mcp);
    assert_eq!(before, ["Camera", "Cube", "Light", "Unsaved"]);
    let plain = mcp.call("file", json!({"action": "new"}));
    let refused = mcp.call("file", json!({"action": "new", "empty": true}));
    assert!(plain.error && refused.error, "{}", refused.text);
    assert!(
        refused.text.contains("unsaved changes") && refused.text.contains("discard_changes=true"),
        "{}",
        refused.text
    );
    assert_eq!(refused.text, plain.text);
    assert_eq!(objects(&mut mcp), before);
    let info = mcp.ok("file", json!({"action": "info"}));
    assert_eq!(info.data["unsaved_changes"], true, "{}", info.text);

    // Discarding them explicitly leaves no object and none of their data.
    let out = mcp.ok(
        "file",
        json!({"action": "new", "empty": true, "discard_changes": true}),
    );
    assert!(out.text.contains("no objects"), "{}", out.text);
    assert_eq!(objects(&mut mcp), [] as [&str; 0]);
    let left = mcp.ok(
        "exec",
        json!({"code": "print('LEFT', len(D.meshes), len(D.cameras), len(D.lights), len(D.materials), 'SCENES', len(D.scenes))",
               "read_only": true}),
    );
    assert!(left.text.contains("LEFT 0 0 0 0 SCENES 1"), "{}", left.text);
    let info = mcp.ok("file", json!({"action": "info"}));
    assert_eq!(info.data["unsaved_changes"], false, "{}", info.text);
    assert_eq!(info.data.get("path"), Some(&Value::Null), "{}", info.text);

    // Nothing unsaved now, so no discard is needed; the option does not stick.
    mcp.ok("file", json!({"action": "new"}));
    assert_eq!(objects(&mut mcp), startup);
    mcp.ok("file", json!({"action": "new", "empty": true}));
    assert_eq!(objects(&mut mcp), [] as [&str; 0]);

    // The empty file is a working one: report, build, undo, redo, save, reopen.
    mcp.ok("scene", json!({}));
    let made = mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "First"}),
    );
    assert!(made.text.contains("First"), "{}", made.text);
    assert_eq!(objects(&mut mcp), ["First"]);
    mcp.ok("undo", json!({}));
    assert_eq!(objects(&mut mcp), [] as [&str; 0]);
    mcp.ok("undo", json!({"redo": true}));
    assert_eq!(objects(&mut mcp), ["First"]);
    mcp.ok("stage", json!({"lighting": "sun"}));
    let staged = objects(&mut mcp);
    assert!(staged.len() > 1, "{staged:?}");

    // Exclusive: an existing directory fails here, before anything is written or removed.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("bmcp_e2e_empty_{}_{stamp}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let blend = dir.join("from_empty.blend");
    mcp.ok("file", json!({"action": "save_as", "path": blend}));
    let info = mcp.ok("file", json!({"action": "info"}));
    let saved = info.data["path"].as_str().map(std::path::Path::new);
    assert_eq!(saved, Some(blend.as_path()), "{}", info.text);
    mcp.ok("file", json!({"action": "new", "empty": true}));
    assert_eq!(objects(&mut mcp), [] as [&str; 0]);
    let info = mcp.ok("file", json!({"action": "info"}));
    assert_eq!(info.data.get("path"), Some(&Value::Null), "{}", info.text);
    mcp.ok("file", json!({"action": "open", "path": blend}));
    assert_eq!(objects(&mut mcp), staged);

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore = "needs Blender installed"]
fn file_checkpoint_deps_relink_and_purge() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    let dir = std::env::temp_dir().join(format!("bmcp_e2e_file_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let blend = dir.join("checkpoint.blend");
    let tex_dir = dir.join("textures");
    std::fs::create_dir_all(&tex_dir).unwrap();
    let tex = tex_dir.join("missing_albedo.png");
    // Tiny valid 1x1 PNG
    let png_bytes: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2,
        0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 8, 215, 99, 248, 207, 192, 0, 0,
        3, 1, 1, 0, 24, 221, 141, 176, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    std::fs::write(&tex, png_bytes).unwrap();

    // Create a broken external image + an orphan material
    mcp.ok(
        "exec",
        json!({"code": "img = D.images.new('BrokenTex', 1, 1); img.source = 'FILE'; img.filepath = '/nonexistent/missing_albedo.png'; D.materials.new('OrphanMat')"}),
    );

    let deps = mcp.ok("file", json!({"action": "deps"}));
    assert!(
        deps.text.contains("1 missing") && deps.text.contains("BrokenTex"),
        "{}",
        deps.text
    );

    let plan = mcp.ok(
        "file",
        json!({"action": "relink", "roots": [tex_dir], "dry_run": true}),
    );
    assert!(plan.text.contains("Would relink 1"), "{}", plan.text);

    let relinked = mcp.ok(
        "file",
        json!({"action": "relink", "roots": [tex_dir], "pack": false}),
    );
    assert!(relinked.text.contains("Relinked 1"), "{}", relinked.text);

    let deps_after = mcp.ok("file", json!({"action": "deps"}));
    assert!(deps_after.text.contains("0 missing"), "{}", deps_after.text);

    let purge_plan = mcp.ok("file", json!({"action": "purge", "dry_run": true}));
    assert!(purge_plan.text.contains("materials"), "{}", purge_plan.text);
    let purged = mcp.ok("file", json!({"action": "purge"}));
    assert!(purged.text.contains("Purged"), "{}", purged.text);

    let saved = mcp.ok(
        "file",
        json!({"action": "save_copy", "path": blend, "compress": true, "no_thumbnail": true, "verify": true}),
    );
    assert!(
        saved.text.contains("Verified") && saved.text.contains("sha256="),
        "{}",
        saved.text
    );
    assert!(saved.data["size_bytes"].as_u64().unwrap_or(0) > 1000);

    let _ = std::fs::remove_dir_all(&dir);
    mcp.ok("session", json!({"action": "close"}));
}

/// A cancel during textures pack, unpack or reload, or file relink, stops
/// before the next image or library and rolls the scene back; an ordinary
/// failure of one item still lets the others through.
#[test]
#[ignore = "needs Blender installed"]
fn a_cancel_stops_texture_and_relink_loops() {
    let dir = TestDir::new("texture_cancel");
    let mut mcp = Mcp::start_with(&["--exec", "full"]);
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    // The bridge fetches the methods of an image by name, so a class attribute
    // can wrap the one of a chosen image. arm() does that once:
    //   raised     the exception arrives in there and is raised
    //   swallowed  it arrives in there and is lost, so only the flag is left
    //   pending    all of it is made in C, so it cannot arrive in there
    //   error      an ordinary failure instead of the native call
    //   interrupt  KeyboardInterrupt without a cancel, as from Ctrl-C
    let setup = r#"
import bpy, functools, itertools, operator, os, time
held, go, tex = d + '/held', d + '/go', d + '/tex'
def wait():
    # A folder: the cancel could leave a file open, and then it stays.
    os.mkdir(held)
    end = time.monotonic() + 60
    while time.monotonic() < end:
        time.sleep(0.005)
    raise RuntimeError('no cancel within 60 s')
def arm(cls, attr, name, how):
    get = bpy.types.bpy_struct.__getattribute__
    def hook(self, a):
        if a != attr or get(self, 'name') != name:
            return get(self, a)
        del cls.__getattribute__
        real = getattr(self, a)
        def run(*args, **kw):
            if how == 'error':
                raise RuntimeError('no luck')
            result = real(*args, **kw)
            if how == 'interrupt':
                raise KeyboardInterrupt
            try:
                wait()
            except KeyboardInterrupt:
                if how == 'raised':
                    raise
            return result
        if how != 'pending':
            return run
        no_go = map(operator.not_, map(os.access, itertools.repeat(go, 6000),
            map(bool, map(time.sleep, itertools.repeat(0.01)))))
        class Slow:
            __str__ = staticmethod(functools.partial(''.join, filter(None, map(operator.call, [
                functools.partial(os.mkdir, held),
                functools.partial(all, no_go),
                functools.partial(time.sleep, 5),
                functools.partial(real, **({'method': 'USE_ORIGINAL'} if a == 'unpack' else {}))]))))
        return functools.partial('{0}'.format, Slow())
    cls.__getattribute__ = hook
def arm_abspath(name):
    real = bpy.path.abspath
    def abspath(path, *args, **kw):
        if name not in path:
            return real(path, *args, **kw)
        bpy.path.abspath = real
        raise KeyboardInterrupt
    bpy.path.abspath = abspath
def make(mode):
    for i in list(D.images):
        D.images.remove(i)
    for n in range(4):
        path = f'{tex}/T{n}.png'
        if mode == 'libraries':
            path = f'{tex}/T{n}.blend'
            mesh = D.meshes.new(f'M{n}')
            D.libraries.write(path, {mesh})
            D.meshes.remove(mesh)
            with D.libraries.load(path, link=True) as (src, dst):
                dst.meshes = list(src.meshes)
            dst.meshes[0].use_fake_user = True
            lib = dst.meshes[0].library
            lib.name, lib.filepath = f'T{n}', f'/nowhere/T{n}.blend'
            continue
        if mode.startswith('relink'):
            # Loaded from here and then moved: a relink drops the pixels.
            path = f'{d}/nowhere/T{n}.png'
            os.makedirs(f'{d}/nowhere', exist_ok=True)
        new = D.images.new('New', 4, 4)
        new.filepath_raw, new.file_format = path, 'PNG'
        new.save()
        D.images.remove(new)
        img = D.images.load(path)
        img.name, img.use_fake_user = f'T{n}', True
        img.pixels[0]
        if mode == 'unpack':
            img.pack()
            os.remove(path)
        elif mode.startswith('relink'):
            os.replace(path, f'{tex}/T{n}.png')
"#;
    let run = |mcp: &mut Mcp, code: String, read_only: bool| {
        let code = format!("d = {}\n{setup}\n{code}", json!(dir.0));
        mcp.ok("exec", json!({"code": code, "read_only": read_only}))
            .text
    };
    // The scene, and what a rollback does not reach: files, and images whose
    // pixels a reload dropped.
    let state = |mcp: &mut Mcp| -> Value {
        let text = run(
            mcp,
            "import json\nprint('STATE', json.dumps({\
             'scene': [(i.name, bool(i.packed_file), i.filepath) for i in D.images if i.name[0] == 'T'] + [(l.name, l.filepath) for l in D.libraries], \
             'packed': [i.name for i in D.images if i.packed_file], \
             'relinked': [os.path.basename(i.filepath)[:2] for i in D.libraries or D.images if 'nowhere' not in i.filepath], \
             'dropped': [i.name for i in D.images if not i.has_data and i.name[0] == 'T'], \
             'files': sorted(os.listdir(tex))}))"
                .into(),
            true,
        );
        let line = text.lines().find_map(|l| l.split_once("STATE "));
        serde_json::from_str(line.expect("a state").1).unwrap()
    };
    let textures = |mode: &str| ("material", json!({"action": "textures", "mode": mode}));
    let relink = |pack: bool| {
        (
            "file",
            json!({"action": "relink", "roots": [dir.0.join("tex")], "pack": pack}),
        )
    };
    let modes = [
        ("pack", "pack", textures("pack")),
        ("unpack", "unpack", textures("unpack")),
        ("reload", "reload", textures("reload")),
        ("relink", "reload", relink(false)),
        ("relink and pack", "pack", relink(true)),
        ("libraries", "reload", relink(false)),
    ];
    let mut checks = Checks::default();
    for (mode, method, (tool, args)) in modes {
        // How, at which item, in which method, and how many items got done.
        let mut cases = vec![
            ("raised", 1, method, 2),
            ("pending", 1, method, 2),
            ("swallowed", 3, method, 4),
            ("interrupt", 1, method, 2),
            ("error", 1, method, 4),
        ];
        if mode == "unpack" {
            // While its file is looked at, before it is written.
            cases.push(("swallowed", 1, "filepath_from_user", 1));
        }
        if tool == "file" {
            // Only the flag is left to stop before the next item.
            cases.push(("swallowed", 1, method, 2));
        }
        if matches!(mode, "relink" | "libraries") {
            cases.push(("interrupt", 1, "abspath", 1));
        }
        for (how, at, attr, done) in cases {
            let case = format!("{mode}, {how} at {at} in {attr}");
            for old in ["held", "go", "tex", "nowhere"] {
                let old = dir.0.join(old);
                let _ = std::fs::remove_dir_all(&old).or_else(|_| std::fs::remove_file(&old));
                assert!(!old.exists(), "{case}: {old:?} is left over");
            }
            std::fs::create_dir(dir.0.join("tex")).unwrap();
            mcp.ok("file", json!({"action": "new", "discard_changes": true}));
            run(&mut mcp, format!("make('{mode}')"), false);
            let class = if mode == "libraries" {
                "Library"
            } else {
                "Image"
            };
            let arm = if attr == "abspath" {
                format!("arm_abspath('T{at}')")
            } else {
                format!("arm(bpy.types.{class}, '{attr}', 'T{at}', '{how}')")
            };
            run(&mut mcp, arm, true);
            let before = state(&mut mcp);
            // Blender's undo keeps the path of a library it has loaded, so there
            // only the libraries after the cancel are sure to be as before.
            let restored = |now: &Value| {
                if mode != "libraries" {
                    return now["scene"] == before["scene"];
                }
                let relinked = now["relinked"].as_array().unwrap();
                (done..4).all(|n| !relinked.contains(&json!(format!("T{n}"))))
            };
            let revision = mcp.ok("file", json!({})).data["revision"].clone();

            if matches!(how, "error" | "interrupt") {
                let out = mcp.call(tool, args.clone());
                let after = state(&mut mcp);
                if how == "interrupt" {
                    checks.add(
                        &case,
                        out.error && out.text.contains("interrupted") && restored(&after),
                        format!("{}\n{after}", out.text),
                    );
                    continue;
                }
                let (told, key, expected) = match mode {
                    "pack" => (
                        "Failed: T1: RuntimeError: no luck",
                        "packed",
                        json!(["T0", "T2", "T3"]),
                    ),
                    "unpack" => ("Failed: T1: RuntimeError: no luck", "packed", json!(["T1"])),
                    "reload" => (
                        "Failed: T1: RuntimeError: no luck",
                        "dropped",
                        json!(["T0", "T2", "T3"]),
                    ),
                    "relink and pack" => ("Relinked 4", "packed", json!(["T0", "T2", "T3"])),
                    _ => ("Relinked 4", "relinked", json!(["T0", "T1", "T2", "T3"])),
                };
                checks.add(
                    &case,
                    !out.error && out.text.contains(told) && after[key] == expected,
                    format!("{}\n{after}", out.text),
                );
                continue;
            }

            let id = mcp.next;
            mcp.next += 1;
            mcp.send(&json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": tool, "arguments": args}
            }));
            let sent = Instant::now();
            while !dir.0.join("held").exists() {
                let reply = mcp.replies.try_recv();
                assert!(
                    reply.is_err() && sent.elapsed() < Duration::from_secs(60),
                    "{case}: not reached: {reply:?}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            mcp.send(&json!({
                "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}
            }));
            std::fs::write(dir.0.join("go"), "").unwrap();

            // Rolled back: the scene is as before and is no new revision.
            let after = state(&mut mcp);
            let now = mcp.ok("file", json!({})).data["revision"].clone();
            let mut ok = restored(&after) && now == revision;
            // Nothing was done to the items after the cancel.
            if mode == "unpack" {
                let files: Vec<String> = (0..done).map(|n| format!("T{n}.png")).collect();
                ok &= after["files"] == json!(files);
            }
            if matches!(mode, "reload" | "relink" | "relink and pack") {
                let dropped: Vec<String> = (0..done).map(|n| format!("T{n}")).collect();
                ok &= after["dropped"] == json!(dropped);
            }
            // The next edit has an undo step of its own.
            let nudge = mcp.call("exec", json!({"code": "D.objects['Cube'].location.x = 7"}));
            let undone = mcp.call("undo", json!({}));
            let end = state(&mut mcp);
            ok &= !nudge.error && !undone.error && restored(&end);
            checks.add(
                &case,
                ok,
                format!("revision {revision} -> {now}\nbefore {before}\nafter {after}\nend {end}"),
            );
        }
    }
    mcp.ok("session", json!({"action": "close"}));
    checks.finish("TEXTURE_CANCEL");
}

/// Names of the objects a mesh check reported, in report order.
fn checked_objects(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| !l.starts_with(' '))
        .filter_map(|l| {
            let (name, rest) = l.rsplit_once(": ")?;
            let verts = rest.split_once('v')?.0;
            (!verts.is_empty() && verts.bytes().all(|b| b.is_ascii_digit()))
                .then(|| name.to_owned())
        })
        .collect()
}

/// measure check takes names and globs in objects, like every other measure
/// action: exact names first, case-insensitive * and ?, no duplicates, and a
/// clear error when a pattern matches nothing, directly and inside a batch.
#[test]
#[ignore = "needs Blender installed"]
fn check_objects_accept_names_and_globs() {
    let mut mcp = Mcp::start();
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    for (name, kind, x) in [
        ("GlobProp_LOD0", "cube", 0),
        ("GlobProp_LOD1", "cube", 3),
        ("GlobOther", "cube", 6),
        ("GlobStar*", "cube", 9),
        ("GlobStar_B", "cube", 12),
        ("GlobRig_Root", "empty", 15),
    ] {
        mcp.ok(
            "object",
            json!({"action": "create", "kind": kind, "name": name, "location": [x, 0, 0]}),
        );
    }
    let names = mcp.ok(
        "exec",
        json!({"code": "sorted(o.name for o in C.scene.objects if o.name.startswith('Glob'))", "read_only": true}),
    );
    assert!(
        names.text.contains("=> ['GlobOther', 'GlobProp_LOD0', 'GlobProp_LOD1', 'GlobRig_Root', 'GlobStar*', 'GlobStar_B']"),
        "fixture: {}",
        names.text
    );

    // (check name, passed, detail); every case runs so a base run reports
    // which ones fail instead of stopping at the first.
    let mut checks: Vec<(&str, bool, String)> = Vec::new();
    let sorted = |text: &str| {
        let mut v = checked_objects(text);
        v.sort();
        v
    };
    let check =
        |objects: Value| json!({"action": "check", "profile": "general", "objects": objects});

    let exact = mcp.call("measure", check(json!(["GlobProp_LOD0"])));
    checks.push((
        "exact_name_checks_one",
        !exact.error
            && sorted(&exact.text) == ["GlobProp_LOD0"]
            && exact.text.contains("1 object(s)"),
        exact.text.clone(),
    ));

    let glob = mcp.call("measure", check(json!(["GlobProp_LOD*"])));
    checks.push((
        "star_glob_checks_matches_only",
        !glob.error
            && sorted(&glob.text) == ["GlobProp_LOD0", "GlobProp_LOD1"]
            && glob.text.contains("2 object(s)"),
        glob.text.clone(),
    ));

    let mixed = mcp.call(
        "measure",
        check(json!(["GlobProp_LOD0", "globprop_lod?", "GlobProp_LOD1"])),
    );
    checks.push((
        "overlapping_patterns_dedupe_case_insensitive",
        !mixed.error
            && checked_objects(&mixed.text) == ["GlobProp_LOD0", "GlobProp_LOD1"]
            && mixed.text.contains("2 object(s)"),
        mixed.text.clone(),
    ));

    let literal = mcp.call("measure", check(json!(["GlobStar*"])));
    checks.push((
        "exact_name_wins_over_glob_characters",
        !literal.error
            && sorted(&literal.text) == ["GlobStar*"]
            && literal.text.contains("1 object(s)"),
        literal.text.clone(),
    ));

    let none = mcp.call("measure", check(json!(["GlobMissing_*"])));
    checks.push((
        "zero_match_glob_is_an_error",
        none.error
            && none
                .text
                .contains("no object in the scene matches 'GlobMissing_*'"),
        none.text.clone(),
    ));

    let missing = mcp.call("measure", check(json!(["GlobMissing"])));
    checks.push((
        "unknown_exact_name_is_an_error",
        missing.error && missing.text.contains("no object named 'GlobMissing'"),
        missing.text.clone(),
    ));

    let empty = mcp.call("measure", check(json!(["GlobRig*"])));
    checks.push((
        "glob_matching_a_non_mesh_names_it",
        empty.error
            && empty
                .text
                .contains("'GlobRig_Root' (EMPTY) has no mesh representation"),
        empty.text.clone(),
    ));

    // The same globs inside a batch.
    let batch = mcp.call(
        "batch",
        json!({"steps": [{"id": "lods", "op": "measure", "args": check(json!(["GlobProp_LOD*"]))}]}),
    );
    let step = batch.data["results"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    checks.push((
        "batch_star_glob_checks_matches_only",
        !batch.error
            && batch.data["results"][0]["ok"] == true
            && sorted(&step) == ["GlobProp_LOD0", "GlobProp_LOD1"]
            && step.contains("2 object(s)"),
        format!("{}\n{step}", batch.text),
    ));

    // Exact names in a batch: a plain name, and a name that contains '*'
    // checks only itself, not every object the glob would match.
    let exact_batch = mcp.call(
        "batch",
        json!({"steps": [
            {"id": "one", "op": "measure", "args": check(json!(["GlobProp_LOD0"]))},
            {"id": "star", "op": "measure", "args": check(json!(["GlobStar*"]))}
        ]}),
    );
    let one = exact_batch.data["results"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let star = exact_batch.data["results"][1]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    checks.push((
        "batch_exact_name_checks_one",
        !exact_batch.error
            && exact_batch.data["results"][0]["ok"] == true
            && sorted(&one) == ["GlobProp_LOD0"]
            && one.contains("1 object(s)"),
        format!("{}\n{one}", exact_batch.text),
    ));
    checks.push((
        "batch_exact_name_wins_over_glob_characters",
        !exact_batch.error
            && exact_batch.data["results"][1]["ok"] == true
            && sorted(&star) == ["GlobStar*"]
            && star.contains("1 object(s)"),
        format!("{}\n{star}", exact_batch.text),
    ));

    let rolled = mcp.call(
        "batch",
        json!({"steps": [
            {"id": "make", "op": "object", "args": {"action": "create", "kind": "cube", "name": "GlobBatchCube"}},
            {"id": "lods", "op": "measure", "args": check(json!(["GlobMissing_*"]))}
        ]}),
    );
    let left = mcp.ok(
        "exec",
        json!({"code": "'GlobBatchCube' in D.objects", "read_only": true}),
    );
    checks.push((
        "batch_zero_match_glob_rolls_back",
        rolled.error
            && rolled
                .text
                .contains("Batch step [1] measure (lods) of 2 failed")
            && rolled
                .text
                .contains("no object in the scene matches 'GlobMissing_*'")
            && rolled.text.contains("The whole batch was rolled back")
            && left.text.contains("=> False"),
        format!("{}\n{}", rolled.text, left.text),
    ));

    let report = json!({
        "passed": checks.iter().filter(|c| c.1).map(|c| c.0).collect::<Vec<_>>(),
        "failed": checks.iter().filter(|c| !c.1).map(|c| c.0).collect::<Vec<_>>(),
    });
    println!("CHECK_GLOB_CHECKS {report}");
    for (name, ok, detail) in &checks {
        if !ok {
            eprintln!("FAILED {name}:\n{detail}\n");
        }
    }
    assert!(checks.iter().all(|c| c.1), "{report}");
    mcp.ok("session", json!({"action": "close"}));
}

/// Helpers for the rig check fixtures: rig() makes an armature (bones ending
/// in ! do not deform), skin() a mesh of loose vertices with the given
/// {group: weight} each, con() a constraint.
const RIG_FIXTURE: &str = r#"
import bmesh, bpy
def add(name, data):
    o = D.objects.new(name, data)
    C.scene.collection.objects.link(o)
    return o
def mode(o, m):
    C.view_layer.objects.active = o
    bpy.ops.object.mode_set(mode=m)
def rig(name, *bones):
    o = add(name, D.armatures.new(name))
    mode(o, 'EDIT')
    for b in bones:
        e = o.data.edit_bones.new(b.rstrip('!'))
        e.tail, e.use_deform = (0, 0, 1), not b.endswith('!')
    mode(o, 'OBJECT')
    return o
def skin(name, verts, *rigs):
    me = D.meshes.new(name)
    me.from_pydata([(i, 0, 0) for i in range(len(verts))], [], [])
    o = add(name, me)
    for i, weights in enumerate(verts):
        for g, w in weights.items():
            (o.vertex_groups.get(g) or o.vertex_groups.new(name=g)).add([i], w, 'REPLACE')
    for r in rigs:
        o.modifiers.new('Armature', 'ARMATURE').object = r
    return o
def con(owner, kind, name, **values):
    c = owner.constraints.new(kind)
    c.name = name
    for k, v in values.items():
        setattr(c, k, v)
    return c
"#;

/// A headless Blender with an empty scene, and the script run in it.
fn rig_scene(code: &str) -> Mcp {
    let mut mcp = Mcp::start_with(&["--exec", "full"]);
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    mcp.ok("file", json!({"action": "new", "empty": true}));
    rig_exec(&mut mcp, code, false);
    mcp
}

fn rig_exec(mcp: &mut Mcp, code: &str, read_only: bool) -> String {
    let code = format!("{RIG_FIXTURE}\n{code}");
    mcp.ok("exec", json!({"code": code, "read_only": read_only}))
        .text
}

/// The data of a rig check, and the lines between its first and its last.
fn rig_check(mcp: &mut Mcp, mut args: Value) -> (Value, Vec<String>) {
    args["action"] = json!("check");
    args["profile"] = json!("rig");
    let out = mcp.ok("measure", args);
    let lines = out.text.lines().filter_map(|l| l.strip_prefix("  "));
    (out.data, lines.map(str::to_owned).collect())
}

/// The rig profile names every constraint that lacks its target, bone or
/// vertex group, and leaves the healthy twins (ok_) alone.
#[test]
#[ignore = "needs Blender installed"]
fn check_rig_finds_broken_constraints() {
    let mut mcp = rig_scene("");
    let nothing = ["Nothing was checked: no constraints and no skinned meshes here."];
    for (code, objects) in [("", 0), ("add('Lone', None)", 1)] {
        rig_exec(&mut mcp, code, false);
        let (data, lines) = rig_check(&mut mcp, json!({}));
        assert_eq!(lines, nothing);
        assert_eq!(data["checked"], false);
        assert_eq!(data["totals"]["objects"], objects);
    }

    rig_exec(
        &mut mcp,
        r#"
r = rig('Rig', 'A', 'B')
m = skin('Cloth', [{'Pin': 1}])
e = add('Empty', None)
cage = add('Cage', D.lattices.new('Cage'))
cage.vertex_groups.new(name='Pin')
b = r.pose.bones['B']
def slots(name, *targets):
    c = con(b, 'ARMATURE', name)
    for target, bone in targets:
        s = c.targets.new()
        s.target, s.subtarget = target, bone
con(b, 'COPY_LOCATION', 'target')
con(b, 'SPLINE_IK', 'curve')
for target, good in ((r, 'A'), (m, 'Pin'), (cage, 'Pin')):
    con(b, 'COPY_LOCATION', 'ok_name', target=target, subtarget=good)
    con(b, 'COPY_LOCATION', 'name', target=target, subtarget='Ghost')
con(b, 'COPY_LOCATION', 'ok_armature_itself', target=r)
# Blender ignores the name on a target without bones or groups.
con(b, 'COPY_LOCATION', 'ok_ignored', target=e, subtarget='Ghost')
con(b, 'IK', 'ok_no_pole', target=e)
con(b, 'IK', 'ok_pole', target=e, pole_target=r, pole_subtarget='A')
con(b, 'IK', 'pole', target=e, pole_target=r, pole_subtarget='Ghost')
space = dict(target=e, space_object=r, space_subtarget='Ghost')
con(b, 'COPY_ROTATION', 'ok_unused_space', **space)
con(b, 'COPY_ROTATION', 'space', target_space='CUSTOM', **space)
con(b, 'COPY_ROTATION', 'ok_space', target_space='CUSTOM', **{**space, 'space_subtarget': 'A'})
con(b, 'LIMIT_LOCATION', 'space_object', owner_space='CUSTOM')
slots('ok_slots', (r, 'A'))
slots('no_slots')
slots('slots', (r, 'A'), (None, 'A'), (r, 'Ghost'), (r, ''))
for kind in ('PIVOT', 'LIMIT_ROTATION', 'MAINTAIN_VOLUME', 'FOLLOW_TRACK', 'CAMERA_SOLVER', 'OBJECT_SOLVER', 'TRANSFORM_CACHE'):
    con(b, kind, 'ok_' + kind)
con(b, 'PIVOT', 'pivot', target=r, subtarget='Ghost')
# With an evaluation time of its own, an action needs and reads no target.
con(b, 'ACTION', 'ok_timed', use_eval_time=True)
con(b, 'ACTION', 'ok_timed_bone', use_eval_time=True, target=r, subtarget='Ghost')
con(b, 'ACTION', 'untimed')
con(e, 'TRACK_TO', 'muted', mute=True)
con(e, 'TRACK_TO', 'idle', influence=0)
con(e, 'TRACK_TO', 'ok_muted', target=r, mute=True)
con(e, 'TRACK_TO', 'object')
"#,
        false,
    );
    let expected = [
        "ERROR Rig, bone 'B', constraint 'target' (COPY_LOCATION): no target",
        "ERROR Rig, bone 'B', constraint 'curve' (SPLINE_IK): no target",
        "ERROR Rig, bone 'B', constraint 'name' (COPY_LOCATION): no bone 'Ghost' in 'Rig'",
        "ERROR Rig, bone 'B', constraint 'name.001' (COPY_LOCATION): no vertex group 'Ghost' in 'Cloth'",
        "ERROR Rig, bone 'B', constraint 'name.002' (COPY_LOCATION): no vertex group 'Ghost' in 'Cage'",
        "ERROR Rig, bone 'B', constraint 'pole' (IK): pole target: no bone 'Ghost' in 'Rig'",
        "ERROR Rig, bone 'B', constraint 'space' (COPY_ROTATION): custom space: no bone 'Ghost' in 'Rig'",
        "ERROR Rig, bone 'B', constraint 'space_object' (LIMIT_LOCATION): custom space: no object",
        "ERROR Rig, bone 'B', constraint 'no_slots' (ARMATURE): no targets",
        "ERROR Rig, bone 'B', constraint 'slots' (ARMATURE): target 2: no armature; target 3: no bone 'Ghost' in 'Rig'; target 4: no bone set",
        "ERROR Rig, bone 'B', constraint 'pivot' (PIVOT): no bone 'Ghost' in 'Rig'",
        "ERROR Rig, bone 'B', constraint 'untimed' (ACTION): no target",
        "ERROR Empty, constraint 'object' (TRACK_TO): no target",
        "WARN  Empty, constraint 'muted' (TRACK_TO, muted): no target",
        "WARN  Empty, constraint 'idle' (TRACK_TO, influence 0): no target",
        "info  Cloth: weights not checked, no Armature modifier",
    ];
    let (data, lines) = rig_check(&mut mcp, json!({}));
    assert_eq!(lines, expected);
    assert_eq!(
        data["constraints"][13],
        json!({"object": "Empty", "bone": null, "constraint": "muted", "type": "TRACK_TO",
               "state": "muted", "severity": "warning", "problems": ["no target"]})
    );
    let totals = &data["totals"];
    assert_eq!(
        (&totals["constraints"], &totals["broken_constraints"]),
        (&json!(35), &json!(15))
    );
    assert_eq!(
        (&totals["errors"], &totals["warnings"]),
        (&json!(13), &json!(2))
    );

    // A short list keeps the errors and the totals, and says that it is short.
    let (short, lines) = rig_check(&mut mcp, json!({"top": 13}));
    assert_eq!(lines[..13], expected[..13]);
    assert_eq!(
        lines[14],
        "list shortened: shows 13 of 15 constraints; the totals count all"
    );
    assert_eq!(&short["totals"], totals);
    assert_eq!(short["shortened"], json!(["constraints"]));
    mcp.ok("session", json!({"action": "close"}));
}

/// The rig profile counts vertices without deform weights and with too many,
/// by the deform bones of the armatures that move the mesh.
#[test]
#[ignore = "needs Blender installed"]
fn check_rig_counts_weights() {
    let mut mcp = rig_scene(
        r#"
r = rig('Rig', 'A', 'B', 'C', 'D', 'E', 'Helper!')
con(r.pose.bones['A'], 'COPY_LOCATION', 'fine', target=r, subtarget='B')
skin('Clean', [{'A': .25, 'B': .25, 'C': .25, 'D': .25}, {'A': 1}], r)
"#,
    );
    let (clean, lines) = rig_check(&mut mcp, json!({}));
    assert_eq!(lines, ["ok"]);
    assert_eq!(clean["checked"], true);
    assert_eq!(
        clean["totals"],
        json!({"objects": 2, "constraints": 1, "broken_constraints": 0, "meshes": 1,
               "vertices": 2, "unweighted": 0, "over_limit": 0, "skipped_meshes": 0,
               "errors": 0, "warnings": 0})
    );

    rig_exec(
        &mut mcp,
        r#"
r, r2 = D.objects['Rig'], rig('Rig2', 'X')
four = {'A': .25, 'B': .25, 'C': .25, 'D': .25}
skin('Limit', [four, {**four, 'E': .1}, {**four, 'E': 0}, {**four, 'Helper': 1, 'Typo': 1}], r)
skin('Bare', [{'A': 1}, {}, {'A': 0}, {'Helper': 1}, {'Typo': 1}], r)
skin('NoGroups', [{}] * 30, r)
skin('Two', [{'A': 1}, {'X': 1}, {'A': .5, 'X': .5}], r, r2)
# One of the two switches is enough to count.
skin('RenderOnly', [{}], r).modifiers[0].show_viewport = False
for name, armature in (('Off', r), ('OffNoRig', None)):
    off = skin(name, [{}], armature).modifiers[0]
    off.show_viewport = off.show_render = False
skin('Envelope', [{}], r).modifiers[0].use_vertex_groups = False
skin('NoRig', [{}], None)
skin('NoVerts', [], r)
sword = skin('Sword', [{}])
sword.parent, sword.parent_type, sword.parent_bone = r, 'BONE', 'A'
skin('Hidden', [{}], r).hide_viewport = True
"#,
        false,
    );
    let (data, lines) = rig_check(&mut mcp, json!({}));
    assert_eq!(
        lines,
        [
            "WARN  NoRig: modifier 'Armature' has no armature",
            "ERROR Bare: 4 of 5 vertices without deform weight (2 only in groups of no deform bone); vertices 1, 2, 3, 4",
            "ERROR NoGroups: 30 of 30 vertices without deform weight; first 20: 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19",
            "ERROR RenderOnly: 1 of 1 vertices without deform weight; vertices 0",
            "ERROR Hidden: 1 of 1 vertices without deform weight; vertices 0",
            "WARN  Limit: 1 of 4 vertices over 4 influences (up to 5); vertices 1",
            "info  Off: weights not checked, its Armature modifier is off",
            "info  OffNoRig: weights not checked, its Armature modifier is off",
            "info  Envelope: weights not checked, its Armature modifier uses no vertex groups",
            "info  NoRig: weights not checked, its Armature modifier has no armature",
            "info  NoVerts: weights not checked, no vertices",
            "info  Sword: weights not checked, parented to bone 'A' of 'Rig'",
        ]
    );
    assert_eq!(
        data["meshes"][0],
        json!({"object": "Bare", "armatures": ["Rig"], "vertices": 5, "unweighted": 4,
               "unweighted_in_other_groups": 2, "unweighted_sample": [1, 2, 3, 4],
               "over_limit": 0, "over_limit_sample": [], "most_influences": 1})
    );
    assert_eq!(
        data["totals"],
        json!({"objects": 15, "constraints": 1, "broken_constraints": 0, "meshes": 7,
               "vertices": 46, "unweighted": 36, "over_limit": 1, "skipped_meshes": 6,
               "errors": 4, "warnings": 2})
    );
    let (short, _) = rig_check(&mut mcp, json!({"top": 2}));
    assert_eq!(short["totals"], data["totals"]);
    assert_eq!(short["shortened"], json!(["meshes", "skipped_meshes"]));
    assert_eq!(short["meshes"][1]["unweighted_sample"], json!([0, 1]));

    for (limit, expected) in [
        (5, "ok"),
        (
            3,
            "WARN  Limit: 4 of 4 vertices over 3 influences (up to 5); first 1: 0",
        ),
    ] {
        let args = json!({"objects": ["lim*"], "max_influences": limit, "top": 1});
        assert_eq!(rig_check(&mut mcp, args).1, [expected]);
    }
    let zero = mcp.call(
        "measure",
        json!({"action": "check", "profile": "rig", "max_influences": 0}),
    );
    assert!(
        zero.error && zero.text.contains("max_influences must be at least 1"),
        "{}",
        zero.text
    );

    // Evaluated, a mesh has the vertices its modifiers add; Blender does not
    // evaluate an object that is off in the viewport.
    rig_exec(
        &mut mcp,
        "D.objects['Bare'].modifiers.new('Mirror', 'MIRROR').use_mirror_merge = False",
        false,
    );
    for (evaluated, vertices, as_base) in [(false, 6, json!([])), (true, 11, json!(["Hidden"]))] {
        let (data, lines) = rig_check(
            &mut mcp,
            json!({"objects": ["Bare", "Hidden"], "evaluated": evaluated}),
        );
        let note = "info  Hidden: not evaluated in this view layer, so its base mesh was read";
        assert_eq!(lines.iter().any(|l| l == note), evaluated, "{lines:?}");
        assert_eq!(data["totals"]["vertices"], vertices);
        assert_eq!(data["read_as_base"], as_base);
    }
    mcp.ok("session", json!({"action": "close"}));
}

/// A linked armature that is gone from its library leaves an empty placeholder:
/// the mesh that needs it is skipped with a warning, the others are checked.
#[test]
#[ignore = "needs Blender installed"]
fn check_rig_survives_a_missing_library() {
    let dir = TestDir::new("rig_library");
    let (lib, main) = (dir.0.join("lib.blend"), dir.0.join("main.blend"));
    let mut mcp = rig_scene(&format!(
        "lib = {}\n{}",
        json!(lib),
        r#"
r = rig('Linked', 'A')
D.libraries.write(lib, {r})
D.batch_remove([r, r.data])
with D.libraries.load(lib, link=True) as (src, dst):
    dst.objects = src.objects
C.scene.collection.objects.link(dst.objects[0])
skin('Lost', [{'A': 1}], dst.objects[0])
skin('Fine', [{'A': 1}, {}], rig('Rig', 'A'))
"#
    ));
    mcp.ok("file", json!({"action": "save_as", "path": main}));
    std::fs::remove_file(&lib).unwrap();
    mcp.ok("file", json!({"action": "open", "path": main}));
    let (data, lines) = rig_check(&mut mcp, json!({}));
    assert_eq!(
        lines,
        [
            "WARN  Lost: modifier 'Armature' has a missing armature, 'Linked'",
            "ERROR Fine: 1 of 2 vertices without deform weight; vertices 1",
            "info  Lost: weights not checked, its Armature modifier has a missing armature, 'Linked'",
        ]
    );
    assert_eq!(data["totals"]["meshes"], 1);
    mcp.ok("session", json!({"action": "close"}));
}

/// In Edit Mode the rig profile reads the live weights and bones, and leaves
/// mesh, mode, selection and revision as they are, on a read-only server and
/// as a batch step too.
#[test]
#[ignore = "needs Blender installed"]
fn check_rig_reads_edit_mode_without_a_trace() {
    let mut mcp = rig_scene(
        r#"
r = rig('Rig', 'A')
o = skin('Body', [{'A': 1}, {}, {}], r)
add('Twin', o.data).modifiers.new('Armature', 'ARMATURE').object = r
con(add('Empty', None), 'COPY_LOCATION', 'new', target=r, subtarget='New')
mode(o, 'EDIT')
bm = bpy.app.driver_namespace['bm'] = bmesh.from_edit_mesh(o.data)
bm.verts.ensure_lookup_table()
bm.verts[1][bm.verts.layers.deform.verify()][0] = 1
"#,
    );
    let state = r#"
import os
o = D.objects['Body']
print('STATE', [len(v.groups) for v in o.data.vertices], o.mode, C.view_layer.objects.active.name,
      [x.name for x in C.selected_objects], len(D.meshes), bpy.app.driver_namespace['bm'].is_valid, 'PID', os.getpid(), '.')"#;
    let trace = |mcp: &mut Mcp| {
        let info = mcp.ok("file", json!({})).data;
        let text = rig_exec(mcp, state, true);
        format!("{text} {} {}", info["revision"], info["unsaved_changes"])
    };
    let before = trace(&mut mcp);
    assert!(before.contains("STATE [1, 0, 0] EDIT Body"), "{before}");
    let pid = before.split_once("PID ").unwrap().1;
    let mut ro = Mcp::start_with(&["--read-only", "--pid", pid.split_once(' ').unwrap().0]);
    for evaluated in [false, true] {
        let (data, lines) = rig_check(&mut ro, json!({"evaluated": evaluated}));
        assert!(lines[0].ends_with("no bone 'New' in 'Rig'"), "{lines:?}");
        for mesh in [0, 1] {
            assert_eq!(data["meshes"][mesh]["unweighted_sample"], json!([2]));
        }
        let step = json!({"op": "measure", "args": {"action": "check", "profile": "rig", "evaluated": evaluated}});
        let batch = ro.ok("batch", json!({"steps": [step]}));
        assert!(batch.text.contains("only read"), "{}", batch.text);
        assert!(batch.text.contains(&lines[0]), "{}", batch.text);
        assert_eq!(trace(&mut mcp), before);
    }

    // Blender renames vertex groups along with a bone, but the armature keeps
    // its old bones until Edit Mode ends.
    rig_exec(
        &mut mcp,
        r#"
mode(D.objects['Body'], 'OBJECT')
r = D.objects['Rig']
mode(r, 'EDIT')
r.data.edit_bones['A'].name = 'Renamed'
r.data.edit_bones.new('New').tail = (0, 0, 1)
"#,
        false,
    );
    let (data, _) = rig_check(&mut mcp, json!({}));
    assert_eq!(data["totals"]["unweighted"], 2);
    assert_eq!(data["totals"]["broken_constraints"], 0);
    mcp.ok("session", json!({"action": "close"}));
}

/// A cancel during the rig check ends the call as cancelled and frees the
/// mesh copy, whether its exception arrives in the scan or only its flag is
/// left.
#[test]
#[ignore = "needs Blender installed"]
fn a_cancel_stops_the_rig_check() {
    let dir = TestDir::new("rig_cancel");
    let held = dir.0.join("held");
    let mut mcp =
        rig_scene("r = rig('Rig', 'A')\nskin('One', [{'A': 1}], r)\nskin('Two', [{'A': 1}], r)");
    // A mesh copy whose vertices never end, or end once the exception is lost.
    let arm = format!(
        "held = {}\n{}",
        json!(held),
        r#"
import os, time
real, log = bmesh.new, []
bpy.app.driver_namespace['rig'] = real, log
class Verts:
    def __init__(self, bm):
        self.verts, self.layers = bm.verts, bm.verts.layers
    def __len__(self):
        return len(self.verts)
    def __iter__(self):
        if how == 'unasked':
            raise KeyboardInterrupt
        os.mkdir(held)
        v = next(iter(self.verts))
        try:
            while True:
                time.sleep(0.001)
                yield v
        except KeyboardInterrupt:
            if how == 'raised':
                raise
class Copy:
    def __init__(self):
        self.bm = real()
        self.from_mesh, self.verts = self.bm.from_mesh, Verts(self.bm)
    def free(self):
        self.bm.free()
        log.append('freed')
def new():
    log.append('new')
    if log.count('new') == at:
        return Copy()
    return real()
bmesh.new = new
"#
    );
    for (how, at) in [("raised", 1), ("lost", 1), ("lost", 2)] {
        let _ = std::fs::remove_dir(&held);
        rig_exec(&mut mcp, &format!("how, at = '{how}', {at}\n{arm}"), true);
        let id = mcp.next;
        mcp.next += 1;
        mcp.send(&json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "measure", "arguments": {"action": "check", "profile": "rig"}}
        }));
        let sent = Instant::now();
        while !held.exists() {
            let reply = mcp.replies.try_recv();
            assert!(
                reply.is_err() && sent.elapsed() < Duration::from_secs(60),
                "{how} at {at}: not reached: {reply:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        mcp.send(&json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}
        }));
        // The client gets no reply to a call it cancelled: the history has it.
        let seen = rig_exec(
            &mut mcp,
            "import sys\nbmesh.new, log = bpy.app.driver_namespace['rig']\n\
             bridge = next(m for n, m in sys.modules.items() if 'bmcp' in n and hasattr(m, 'clear_history'))\n\
             print('SEEN', bridge.history()[0][1:3], log)",
            true,
        );
        let news = vec!["'new'"; at].join(", ");
        assert!(
            seen.contains(&format!("SEEN ('measure', 'cancelled') [{news}, 'freed']")),
            "{how} at {at}: {seen}"
        );
    }
    // The same exception without a client cancel, to read the reply.
    rig_exec(&mut mcp, &format!("how, at = 'unasked', 2\n{arm}"), true);
    let out = mcp.call("measure", json!({"action": "check", "profile": "rig"}));
    assert!(out.error, "{}", out.text);
    assert!(
        out.text.starts_with("Cancelled: interrupted"),
        "{}",
        out.text
    );
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn check_scene_profile_detects_missing_textures_and_visibility_mismatch() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    mcp.ok(
        "exec",
        json!({"code": r#"
img = D.images.new('MissingNorm', 2, 2)
img.source = 'FILE'
img.filepath = '/nonexistent/missing_norm.png'
img.colorspace_settings.name = 'sRGB'
mat = D.materials.new('AuditMat')
mat.use_nodes = True
nt = mat.node_tree
tex = nt.nodes.new('ShaderNodeTexImage')
tex.image = img
bsdf = next(n for n in nt.nodes if n.type == 'BSDF_PRINCIPLED')
nt.links.new(tex.outputs['Color'], bsdf.inputs['Roughness'])
cube = D.objects['Cube']
cube.data.materials.clear()
cube.data.materials.append(mat)
cube.data.materials.append(None)
cube.hide_render = True
"#}),
    );

    let report = mcp.ok("measure", json!({"action": "check", "profile": "scene"}));
    assert!(
        report.text.contains("missing image 'MissingNorm'"),
        "{}",
        report.text
    );
    assert!(report.text.contains("uses sRGB"), "{}", report.text);
    assert!(
        report.text.contains("empty material slots"),
        "{}",
        report.text
    );
    assert!(
        report.text.contains("viewport/render visibility mismatch"),
        "{}",
        report.text
    );

    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn measure_islands_nearest_material_raycast_and_camera_pick() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    // Assign a named material to Cube and check raycast reports it
    mcp.ok(
        "material",
        json!({"name": "QA_Red", "base_color": [0.8, 0.1, 0.1], "objects": ["Cube"]}),
    );
    let ray = mcp.ok(
        "measure",
        json!({"action": "raycast", "origin": [0, 0, 10], "direction": [0, 0, -1]}),
    );
    assert!(
        ray.text.contains("Hit Cube") && ray.text.contains("material QA_Red"),
        "{}",
        ray.text
    );

    // Camera pick at center [0.5, 0.5] hits the default Cube
    let pick = mcp.ok(
        "measure",
        json!({"action": "camera_pick", "pixels": [[0.5, 0.5]]}),
    );
    assert!(
        pick.text.contains("Hit Cube") && pick.text.contains("material QA_Red"),
        "{}",
        pick.text
    );

    // Nearest point to [3, 0, 0] on default 2m Cube is [1, 0, 0] (distance 2)
    let near = mcp.ok(
        "measure",
        json!({"action": "nearest", "objects": ["Cube"], "points": [[3.0, 0.0, 0.0]]}),
    );
    assert!(
        near.text.contains("Cube at (1, 0, 0)") && near.text.contains("dist 2"),
        "{}",
        near.text
    );

    // Create a two-island mesh and verify islands reports 2 islands
    mcp.ok(
        "mesh_edit",
        json!({
            "op": "set_geometry", "objects": ["TwoIslands"],
            "verts": [[0,0,0],[1,0,0],[0,1,0], [5,0,0],[6,0,0],[5,1,0]],
            "faces": [[0,1,2], [3,4,5]]
        }),
    );
    let isl = mcp.ok(
        "measure",
        json!({"action": "islands", "objects": ["TwoIslands"]}),
    );
    assert!(isl.text.contains("2 island(s)"), "{}", isl.text);
    // Connected faces are one island, not one each (issue 45).
    let isl = mcp.ok("measure", json!({"action": "islands", "objects": ["Cube"]}));
    assert!(
        isl.text.contains("Cube: 1 island(s)") && isl.text.contains("6 face(s)"),
        "{}",
        isl.text
    );

    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn scene_material_filter_object_visibility_collection_modes_and_separate() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    mcp.ok(
        "material",
        json!({"name": "FilterMat", "base_color": [0.2, 0.7, 0.3], "objects": ["Cube"]}),
    );
    let filtered = mcp.ok("scene", json!({"material": "Filter*"}));
    assert!(
        filtered.text.contains("objects 1-1 of 1:") && filtered.text.contains("Cube  MESH"),
        "{}",
        filtered.text
    );

    // Independent viewport/render/ray visibility
    let vis = mcp.ok(
        "object",
        json!({"action": "visibility", "objects": ["Cube"], "options": {"viewport": true, "render": false, "camera": false}}),
    );
    assert!(
        vis.text.contains("viewport=on")
            && vis.text.contains("render=off")
            && vis.text.contains("camera=off"),
        "{}",
        vis.text
    );

    // Collection link, unlink, exclude
    let linked = mcp.ok(
        "object",
        json!({"action": "collection", "objects": ["Cube"], "collection": "ExtraColl", "options": {"mode": "link"}}),
    );
    assert!(linked.text.contains("Linked 1"), "{}", linked.text);
    let excl = mcp.ok(
        "object",
        json!({"action": "collection", "collection": "ExtraColl", "options": {"mode": "exclude", "exclude": true}}),
    );
    assert!(
        excl.text.contains("Excluded collection ExtraColl"),
        "{}",
        excl.text
    );

    // Separate loose islands into separate objects
    mcp.ok(
        "mesh_edit",
        json!({
            "op": "set_geometry", "objects": ["SplitMe"],
            "verts": [[0,0,0],[1,0,0],[0,1,0], [4,0,0],[5,0,0],[4,1,0]],
            "faces": [[0,1,2], [3,4,5]]
        }),
    );
    let sep = mcp.ok(
        "mesh_edit",
        json!({"objects": ["SplitMe"], "op": "separate_loose"}),
    );
    assert!(sep.text.contains("SeparateLoose"), "{}", sep.text);
    let after = mcp.ok("scene", json!({"name": "SplitMe*"}));
    assert!(after.text.contains("objects 1-2 of 2"), "{}", after.text);

    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn async_render_job_start_poll_and_cropped_image() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    // A bad frame range is refused as the blocking render refuses it, before
    // any checkpoint or worker exists.
    let invalid = mcp.call("render", json!({"action": "start", "frames": [5, 3, 1]}));
    assert!(
        invalid.error && invalid.text.contains("frames: end is before start"),
        "{}",
        invalid.text
    );
    let jobs = mcp.ok("render", json!({"action": "status"}));
    assert_eq!(jobs.data["jobs"], json!([]));

    // The output is exactly the file asked for: dots in the stem and an
    // upper-case extension stay, and a neighbouring shot.png is not touched.
    let adjacent = std::env::temp_dir().join(format!("bmcp_e2e_async_{}.png", std::process::id()));
    std::fs::write(&adjacent, b"preexisting output").unwrap();
    let out_path = adjacent.with_extension("jpg.PNG");
    let slashes = |p: &str| p.replace('\\', "/");
    let started = mcp.ok(
        "render",
        json!({
            "action": "start",
            "engine": "CYCLES",
            "samples": 1,
            "resolution": [96, 64],
            "output": out_path
        }),
    );
    let job_id = started.data["job_id"]
        .as_str()
        .expect("job_id returned")
        .to_string();

    // Active session stays responsive immediately while background worker runs.
    mcp.ok("scene", json!({}));

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut final_state = String::new();
    let mut last_data = json!({});
    while Instant::now() < deadline {
        let st = mcp.ok("render", json!({"action": "status", "job_id": job_id}));
        last_data = st.data.clone();
        final_state = st.data["state"].as_str().unwrap_or("").to_string();
        if final_state != "running" {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(final_state, "succeeded", "job data: {last_data}");
    assert_eq!(
        slashes(last_data["output"].as_str().unwrap_or("")),
        slashes(&out_path.to_string_lossy()),
        "{last_data}"
    );
    let written = std::fs::metadata(&out_path)
        .expect("the requested file exists")
        .len();
    assert_eq!(
        last_data["size_bytes"].as_u64(),
        Some(written),
        "{last_data}"
    );
    assert!(written > 0 && last_data["error"].is_null(), "{last_data}");
    assert_eq!(std::fs::read(&adjacent).unwrap(), b"preexisting output");
    // No temporary file is left next to the output.
    let leftovers = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with(&format!("bmcp_e2e_async_{}", std::process::id()))
                && n.contains(".bmcp_part")
        })
        .count();
    assert_eq!(leftovers, 0);

    let img = mcp.ok(
        "render",
        json!({"action": "image", "job_id": job_id, "crop": [0.0, 0.0, 0.5, 0.5], "preview_size": 96}),
    );
    assert_eq!(img.images, 1, "{}", img.text);
    assert_eq!(img.data["full_size"], json!([96, 64]));
    assert_eq!(img.data["preview_size"], json!([48, 32]));

    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&adjacent);
    mcp.ok("session", json!({"action": "close"}));
}

/// A new private folder under the temp folder, removed with its contents when
/// dropped. Creating it fails if the name is taken, so nothing that was there
/// before is used or removed.
struct TestDir(std::path::PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        use std::hash::{BuildHasher, Hasher};
        let nonce = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let dir = std::env::temp_dir().join(format!(
            "bmcp_e2e_{tag}_{}_{nonce:016x}",
            std::process::id()
        ));
        #[allow(unused_mut)]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).expect("a new test folder");
        TestDir(dir)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Named checks that are all recorded, so one run lists every failure.
#[derive(Default)]
struct Checks {
    passed: Vec<String>,
    failed: Vec<Value>,
}

impl Checks {
    fn add(&mut self, name: &str, ok: bool, detail: String) {
        if ok {
            self.passed.push(name.into());
        } else {
            self.failed.push(json!({"check": name, "detail": detail}));
        }
    }

    fn finish(self, tag: &str) {
        let total = self.passed.len() + self.failed.len();
        let report = json!({"total": total, "passed": self.passed, "failed": self.failed});
        println!("{tag} {report}");
        assert!(self.failed.is_empty(), "{report}");
    }
}

/// Memberships by identity: whether an object or collection is in the scene is
/// reachability from the active scene's collection, not a name. `active_path`
/// tells apart the places of a collection that is linked more than once.
fn import_state(mcp: &mut Mcp) -> Value {
    let out = mcp.ok(
        "exec",
        json!({"code": r##"import json
sc = C.scene
vl = C.view_layer
objs_in = {o.as_pointer() for o in sc.collection.all_objects}
colls_in = {c.as_pointer() for c in sc.collection.children_recursive}
def names(xs): return sorted(x.name for x in xs)
def active_path():
    stack = [(vl.layer_collection, [])]
    while stack:
        lc, path = stack.pop()
        if lc.as_pointer() == vl.active_layer_collection.as_pointer(): return path
        stack.extend((k, path + [k.name]) for k in lc.children)
print('STATE', json.dumps({
    'scene': sc.name,
    'objects': {o.name: [names(o.users_collection), o.parent.name if o.parent else None,
                         o.as_pointer() in objs_in] for o in D.objects},
    'collections': {c.name: [names(c.children), names(c.objects), c.as_pointer() in colls_in]
                    for c in D.collections},
    'root': [names(sc.collection.children), names(sc.collection.objects)],
    'scenes': {s.name: [names(s.collection.all_objects), names(s.collection.children_recursive)]
               for s in D.scenes},
    'selected': sorted(o.name for o in vl.objects if o.select_get()),
    'active': vl.objects.active.name if vl.objects.active else None,
    'active_coll': vl.active_layer_collection.name,
    'active_path': active_path(),
}))"##}),
    );
    let line = out.text.lines().find_map(|l| l.split_once("STATE "));
    serde_json::from_str(line.map_or("null", |(_, j)| j)).unwrap_or(Value::Null)
}

fn import_reset(mcp: &mut Mcp) {
    mcp.ok("file", json!({"action": "new", "discard_changes": true}));
    mcp.ok(
        "exec",
        json!({"code": "for o in list(D.objects): D.objects.remove(o)\n\
                        for c in list(D.collections): D.collections.remove(c)"}),
    );
}

#[test]
#[ignore = "needs Blender installed"]
fn import_puts_other_formats_into_the_requested_collection() {
    let dir = TestDir::new("import");
    let path = |name: &str| dir.0.join(name).to_string_lossy().replace('\\', "/");
    let mut mcp = Mcp::start();
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    let mut checks = Checks::default();
    let exec = |mcp: &mut Mcp, code: &str| mcp.ok("exec", json!({"code": code})).text;
    // Objects (collections, parent), collections (children | objects) and the
    // scene's top-level collections, as one JSON line.
    let state = |mcp: &mut Mcp| -> Value {
        let out = exec(
            mcp,
            "import json\n\
             def names(xs): return sorted(x.name for x in xs)\n\
             print('STATE', json.dumps({\
             'objects': {o.name: [names(o.users_collection), o.parent.name if o.parent else None] for o in D.objects},\
             'collections': {c.name: [names(c.children), names(c.objects)] for c in D.collections},\
             'scene': [names(C.scene.collection.children), names(C.scene.collection.objects)]}))",
        );
        let line = out
            .lines()
            .find_map(|l| l.split_once("STATE "))
            .map(|(_, j)| j);
        serde_json::from_str(line.unwrap_or("null")).unwrap_or(Value::Null)
    };
    let users = |st: &Value, obj: &str| st["objects"][obj][0].clone();
    let parent = |st: &Value, obj: &str| st["objects"][obj][1].clone();

    // Fixture: a parent empty with a child mesh, and a library .blend with a
    // collection that is later linked (not editable).
    exec(
        &mut mcp,
        "for o in list(D.objects): D.objects.remove(o)\n\
         root = D.objects.new('Imp_Root', None)\n\
         C.scene.collection.objects.link(root)\n\
         m = D.meshes.new('Imp_Mesh')\n\
         m.from_pydata([(0, 0, 0), (1, 0, 0), (0, 1, 0)], [], [(0, 1, 2)])\n\
         child = D.objects.new('Imp_Child', m)\n\
         C.scene.collection.objects.link(child)\n\
         child.parent = root\n\
         shelf = D.collections.new('Shelf')\n\
         C.scene.collection.children.link(shelf)",
    );
    mcp.ok(
        "file",
        json!({"action": "save_as", "path": path("lib.blend")}),
    );
    for ext in ["glb", "fbx", "obj", "usda"] {
        mcp.ok(
            "file",
            json!({"action": "export", "path": path(&format!("fx.{ext}")), "objects": ["Imp_*"]}),
        );
    }
    std::fs::write(
        dir.0.join("fx.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\">\
         <rect x=\"1\" y=\"1\" width=\"3\" height=\"3\"/><circle cx=\"7\" cy=\"7\" r=\"2\"/></svg>",
    )
    .unwrap();
    std::fs::write(dir.0.join("bad.glb"), b"not a gltf file").unwrap();
    std::fs::write(dir.0.join("fx.xyz"), b"unknown").unwrap();

    // A fresh scene with an object in an existing collection and an existing
    // destination that already holds an object.
    mcp.ok("file", json!({"action": "new", "discard_changes": true}));
    exec(
        &mut mcp,
        "for o in list(D.objects): D.objects.remove(o)\n\
         for c in list(D.collections): D.collections.remove(c)\n\
         ex = D.collections.new('Existing')\n\
         C.scene.collection.children.link(ex)\n\
         ex.objects.link(D.objects.new('Keep', None))\n\
         props = D.collections.new('Props')\n\
         C.scene.collection.children.link(props)\n\
         props.objects.link(D.objects.new('Old_Prop', None))",
    );

    // Engine behaviour this change builds on: the SVG importer always makes a
    // collection of its own, and an import without `collection` keeps the
    // importer's placement and reply.
    let svg_default = mcp.call("file", json!({"action": "import", "path": path("fx.svg")}));
    let st = state(&mut mcp);
    let svg_coll = st["collections"]["fx.svg"].clone();
    checks.add(
        "engine_svg_import_makes_its_own_collection",
        !svg_default.error
            && st["scene"][0]
                .as_array()
                .is_some_and(|s| s.contains(&json!("fx.svg")))
            && svg_coll[1].as_array().is_some_and(|o| o.len() == 2),
        format!("{} {st}", svg_default.text),
    );
    checks.add(
        "default_import_reply_unchanged",
        // The server appends a list of scene changes after the bridge's line.
        svg_default.text.lines().next() == Some(format!("Imported {}.", path("fx.svg")).as_str()),
        svg_default.text.clone(),
    );
    exec(
        &mut mcp,
        "c = D.collections['fx.svg']\n\
         for o in list(c.objects): D.objects.remove(o)\n\
         D.collections.remove(c)",
    );

    // glTF into a new collection: both objects there only, hierarchy kept,
    // existing objects untouched.
    let glb = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.glb"), "collection": "Imported"}),
    );
    let st = state(&mut mcp);
    checks.add(
        "glb_into_new_collection",
        !glb.error
            && users(&st, "Imp_Root") == json!(["Imported"])
            && users(&st, "Imp_Child") == json!(["Imported"]),
        format!("{} {st}", glb.text),
    );
    checks.add(
        "glb_new_collection_linked_in_scene",
        st["scene"][0]
            .as_array()
            .is_some_and(|s| s.contains(&json!("Imported"))),
        st["scene"].to_string(),
    );
    checks.add(
        "glb_hierarchy_kept",
        parent(&st, "Imp_Child") == json!("Imp_Root") && parent(&st, "Imp_Root").is_null(),
        st["objects"].to_string(),
    );
    checks.add(
        "glb_existing_objects_untouched",
        users(&st, "Keep") == json!(["Existing"]) && users(&st, "Old_Prop") == json!(["Props"]),
        st["objects"].to_string(),
    );
    checks.add(
        "glb_reply_names_objects_and_collection",
        glb.data["collection"] == json!("Imported")
            && glb.data["created"] == json!(true)
            && glb.data["objects"] == json!(["Imp_Child", "Imp_Root"])
            && glb.text.contains("Imported 2 object(s)"),
        format!("{} {}", glb.text, glb.data),
    );

    // FBX into an existing collection: added next to what it holds, no
    // second collection of that name.
    let fbx = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.fbx"), "collection": "Props"}),
    );
    let st = state(&mut mcp);
    let fbx_new: Vec<String> = st["objects"]
        .as_object()
        .map(|m| {
            m.keys()
                .filter(|k| k.starts_with("Imp_") && k.contains('.'))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    checks.add(
        "fbx_into_existing_collection",
        !fbx.error
            && fbx_new.len() == 2
            && fbx_new.iter().all(|o| users(&st, o) == json!(["Props"]))
            && st["collections"]["Props"][1]
                .as_array()
                .is_some_and(|o| o.contains(&json!("Old_Prop")) && o.len() == 3),
        format!("{} {fbx_new:?} {st}", fbx.text),
    );
    checks.add(
        "fbx_reply_lists_the_new_objects",
        fbx.data["objects"].as_array().is_some_and(|o| {
            let mut got: Vec<String> = o
                .iter()
                .filter_map(|n| n.as_str().map(String::from))
                .collect();
            got.sort();
            let mut want = fbx_new.clone();
            want.sort();
            got == want
        }),
        format!("{} {fbx_new:?}", fbx.data),
    );
    checks.add(
        "fbx_hierarchy_kept",
        fbx_new.len() == 2
            && fbx_new.iter().any(|o| {
                let p = parent(&st, o);
                p.as_str().is_some_and(|p| fbx_new.contains(&p.to_string()))
            }),
        st["objects"].to_string(),
    );
    checks.add(
        "fbx_no_duplicate_collection",
        st["collections"]
            .as_object()
            .is_some_and(|m| m.keys().filter(|k| k.starts_with("Props")).count() == 1)
            && fbx.data["created"] == json!(false),
        format!("{} {}", fbx.data, st["collections"]),
    );
    checks.add(
        "earlier_import_untouched",
        users(&st, "Imp_Root") == json!(["Imported"])
            && users(&st, "Imp_Child") == json!(["Imported"]),
        st["objects"].to_string(),
    );

    // SVG: the importer's own collection moves under the requested one, with
    // its curves inside it.
    let svg = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.svg"), "collection": "Vectors"}),
    );
    let st = state(&mut mcp);
    let vectors = st["collections"]["Vectors"].clone();
    let inner = vectors[0][0].as_str().unwrap_or("").to_string();
    checks.add(
        "svg_collection_nested_in_requested",
        !svg.error
            && vectors[0].as_array().is_some_and(|c| c.len() == 1)
            && vectors[1].as_array().is_some_and(|o| o.is_empty())
            && inner.starts_with("fx.svg")
            && st["collections"][&inner][1]
                .as_array()
                .is_some_and(|o| o.len() == 2)
            && !st["scene"][0]
                .as_array()
                .is_some_and(|s| s.contains(&json!(inner))),
        format!("{} {st}", svg.text),
    );
    checks.add(
        "svg_reply_counts_nested_objects",
        svg.data["objects"].as_array().is_some_and(|o| o.len() == 2)
            && svg.data["collections"] == json!([inner]),
        svg.data.to_string(),
    );

    // USD with the importer's own collection option: that collection moves
    // under the requested one, object parents kept.
    let usd = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.usda"), "collection": "Stage",
               "options": {"create_collection": true}}),
    );
    let st = state(&mut mcp);
    let stage = st["collections"]["Stage"].clone();
    let inner = stage[0][0].as_str().unwrap_or("").to_string();
    let usd_objs: Vec<String> = usd.data["objects"]
        .as_array()
        .map(|o| {
            o.iter()
                .filter_map(|n| n.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    checks.add(
        "usd_option_collection_nested_in_requested",
        !usd.error
            && stage[0].as_array().is_some_and(|c| c.len() == 1)
            && stage[1].as_array().is_some_and(|o| o.is_empty())
            && !inner.is_empty()
            && !st["scene"][0]
                .as_array()
                .is_some_and(|s| s.contains(&json!(inner)))
            && usd_objs.len() == 2
            && usd_objs.iter().all(|o| users(&st, o) == json!([inner])),
        format!("{} {} {st}", usd.text, usd.data),
    );
    checks.add(
        "usd_hierarchy_kept",
        usd_objs.iter().any(|o| {
            parent(&st, o)
                .as_str()
                .is_some_and(|p| usd_objs.contains(&p.to_string()))
        }),
        st["objects"].to_string(),
    );

    // OBJ into the scene's own collection.
    let obj = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.obj"), "collection": "Scene Collection"}),
    );
    let st = state(&mut mcp);
    checks.add(
        "obj_into_scene_collection",
        !obj.error
            && obj.data["created"] == json!(false)
            && obj.data["objects"].as_array().is_some_and(|o| {
                o.len() == 1
                    && o.iter().all(|n| {
                        users(&st, n.as_str().unwrap_or("")) == json!(["Scene Collection"])
                    })
            }),
        format!("{} {} {st}", obj.text, obj.data),
    );

    // Link the library collection, then refusals: each leaves the scene as it was.
    mcp.ok(
        "file",
        json!({"action": "import", "path": path("lib.blend"), "link": true, "collections": ["Shelf"]}),
    );
    let long = "c".repeat(256);
    for (name, args, why) in [
        ("refuse_link_for_fbx", json!({"link": true}), ".blend"),
        (
            "refuse_objects_for_fbx",
            json!({"objects": ["Imp_Root"]}),
            ".blend",
        ),
        (
            "refuse_collections_for_fbx",
            json!({"collections": ["Shelf"]}),
            ".blend",
        ),
        (
            "refuse_blank_collection",
            json!({"collection": "  "}),
            "must name",
        ),
        ("refuse_long_collection", json!({"collection": long}), "255"),
        (
            "refuse_linked_collection",
            json!({"collection": "Shelf"}),
            "linked from a library",
        ),
        (
            "refuse_unknown_option",
            json!({"collection": "NoOpt", "options": {"bogus": 1}}),
            "bogus",
        ),
    ] {
        let mut a = json!({"action": "import", "path": path("fx.fbx")});
        a.as_object_mut()
            .unwrap()
            .extend(args.as_object().unwrap().clone());
        let before = state(&mut mcp);
        let out = mcp.call("file", a);
        let after = state(&mut mcp);
        checks.add(
            name,
            out.error && out.text.contains(why) && after == before && !after.is_null(),
            format!("{} | changed: {}", out.text, after != before),
        );
    }
    let before = state(&mut mcp);
    let bad = mcp.call(
        "file",
        json!({"action": "import", "path": path("bad.glb"), "collection": "ShouldNotExist"}),
    );
    let after = state(&mut mcp);
    checks.add(
        "failed_import_creates_no_collection",
        bad.error && after["collections"].get("ShouldNotExist").is_none() && after == before,
        format!("{} {}", bad.text, after["collections"]),
    );
    let ext = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.xyz"), "collection": "Nope"}),
    );
    checks.add(
        "unknown_file_refused",
        ext.error && state(&mut mcp) == before,
        ext.text.clone(),
    );

    // The defaults of the .blend-only arguments, written out, are not refused.
    for (name, args) in [
        ("default_blend_arguments_accepted", json!({})),
        (
            "default_blend_arguments_accepted_with_collection",
            json!({"collection": "Imported"}),
        ),
    ] {
        let mut a = json!({"action": "import", "path": path("fx.obj"),
                           "link": false, "objects": [], "collections": []});
        a.as_object_mut()
            .unwrap()
            .extend(args.as_object().unwrap().clone());
        let count = |st: &Value| st["objects"].as_object().map_or(0, |o| o.len());
        let before = state(&mut mcp);
        let out = mcp.call("file", a);
        let after = state(&mut mcp);
        checks.add(
            name,
            !out.error && count(&after) == count(&before) + 1,
            out.text.clone(),
        );
    }

    mcp.ok("session", json!({"action": "close"}));
    checks.finish("IMPORT_CHECKS");
}

/// Destinations a non-.blend import with `collection` accepts or refuses, and
/// the memberships, selection and active collection it leaves.
#[test]
#[ignore = "needs Blender installed"]
fn import_collection_refusals_and_memberships() {
    let dir = TestDir::new("import_dest");
    let path = |name: &str| dir.0.join(name).to_string_lossy().replace('\\', "/");
    let mut mcp = Mcp::start();
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    let mut checks = Checks::default();
    let exec = |mcp: &mut Mcp, code: &str| mcp.ok("exec", json!({"code": code})).text;
    let users = |st: &Value, o: &str| st["objects"][o][0].clone();
    let in_scene = |st: &Value, o: &str| st["objects"][o][2] == json!(true);
    let coll = |st: &Value, c: &str| st["collections"][c].clone();
    let added = |before: &Value, after: &Value| -> Vec<String> {
        let mut v: Vec<String> = after["objects"]
            .as_object()
            .map(|m| {
                m.keys()
                    .filter(|k| before["objects"].get(k.as_str()).is_none())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    };
    // The importer's own selection: what it selects, and whether the active
    // object is one it made, as a plain import shows it.
    let selection = |after: &Value, new: &[String]| -> (bool, bool) {
        let sel = after["selected"].as_array().cloned().unwrap_or_default();
        let sel: Vec<String> = sel
            .iter()
            .filter_map(|s| s.as_str().map(String::from))
            .collect();
        let active_new = after["active"]
            .as_str()
            .is_some_and(|a| new.iter().any(|n| n == a));
        (sel == new, active_new)
    };

    // Fixtures: a parent empty with a child mesh as glb and obj, a library
    // with a collection, and the stand-in scripts.
    import_reset(&mut mcp);
    exec(
        &mut mcp,
        "root = D.objects.new('Imp_Root', None)\n\
         C.scene.collection.objects.link(root)\n\
         m = D.meshes.new('Imp_Mesh')\n\
         m.from_pydata([(0, 0, 0), (1, 0, 0), (0, 1, 0)], [], [(0, 1, 2)])\n\
         child = D.objects.new('Imp_Child', m)\n\
         C.scene.collection.objects.link(child)\n\
         child.parent = root\n\
         shelf = D.collections.new('Shelf')\n\
         C.scene.collection.children.link(shelf)",
    );
    mcp.ok(
        "file",
        json!({"action": "save_as", "path": path("lib.blend")}),
    );
    for ext in ["glb", "obj"] {
        mcp.ok(
            "file",
            json!({"action": "export", "path": path(&format!("fx.{ext}")), "objects": ["Imp_*"]}),
        );
    }
    std::fs::write(dir.0.join("bad.glb"), b"not a gltf file").unwrap();
    std::fs::write(
        dir.0.join("fx.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\">\
         <rect x=\"1\" y=\"1\" width=\"3\" height=\"3\"/><circle cx=\"7\" cy=\"7\" r=\"2\"/></svg>",
    )
    .unwrap();
    // Plain imports set the reference for selection and active object.
    import_reset(&mut mcp);
    let before = import_state(&mut mcp);
    mcp.ok("file", json!({"action": "import", "path": path("fx.glb")}));
    let after = import_state(&mut mcp);
    let glb_ref = selection(&after, &added(&before, &after));
    import_reset(&mut mcp);
    let before = import_state(&mut mcp);
    mcp.ok("file", json!({"action": "import", "path": path("fx.obj")}));
    let after = import_state(&mut mcp);
    let obj_ref = selection(&after, &added(&before, &after));
    checks.add(
        "engine_glb_import_selects_its_objects",
        glb_ref == (true, true),
        format!("{glb_ref:?}"),
    );
    checks.add(
        "engine_obj_import_selects_its_objects",
        obj_ref.0,
        format!("{obj_ref:?}"),
    );

    // Destinations outside the active scene, physics collections and NUL
    // names are refused before anything changes.
    let refusals: [(&str, &str, &str, &[&str]); 6] = [
        (
            "refuse_orphan_destination",
            "o = D.collections.new('Orphan_Dest')\n\
             o.objects.link(D.objects.new('Orphan_Old', None))",
            "Orphan_Dest",
            &["scene"],
        ),
        (
            "refuse_other_scene_destination",
            "s = D.scenes.new('Elsewhere')\n\
             c = D.collections.new('Other_Props')\n\
             s.collection.children.link(c)\n\
             c.objects.link(D.objects.new('Other_Obj', None))",
            "Other_Props",
            &["'Elsewhere'"],
        ),
        (
            "refuse_other_scene_nested_destination",
            "s = D.scenes.new('Elsewhere')\n\
             p = D.collections.new('Other_Parent')\n\
             s.collection.children.link(p)\n\
             c = D.collections.new('Other_Child')\n\
             p.children.link(c)",
            "Other_Child",
            &["'Elsewhere'"],
        ),
        (
            "refuse_rigid_body_collection",
            "bpy.ops.rigidbody.world_add()\n\
             c = D.collections.new('RBW_Coll')\n\
             C.scene.collection.children.link(c)\n\
             c.objects.link(D.objects.new('RBW_Obj', None))\n\
             C.scene.rigidbody_world.collection = c",
            "RBW_Coll",
            &["rigid body", "physics"],
        ),
        (
            "refuse_rigid_body_constraints_collection",
            "bpy.ops.rigidbody.world_add()\n\
             c = D.collections.new('RBW_Cons')\n\
             C.scene.collection.children.link(c)\n\
             C.scene.rigidbody_world.constraints = c",
            "RBW_Cons",
            &["rigid body", "physics"],
        ),
        ("refuse_nul_in_name", "pass", "Nul\u{0}Dest", &["NUL"]),
    ];
    for (name, setup, dest, why) in refusals {
        import_reset(&mut mcp);
        let set = mcp.call("exec", json!({"code": setup}));
        if set.error {
            checks.add(name, false, format!("fixture failed: {}", set.text));
            continue;
        }
        let before = import_state(&mut mcp);
        let out = mcp.call(
            "file",
            json!({"action": "import", "path": path("fx.glb"), "collection": dest}),
        );
        let after = import_state(&mut mcp);
        checks.add(
            name,
            out.error
                && why.iter().any(|w| out.text.contains(w))
                && !out.text.contains("Error:")
                && after == before
                && !after.is_null(),
            format!("{} | unchanged: {}", out.text, after == before),
        );
    }

    // An existing nested destination stays where it is.
    import_reset(&mut mcp);
    exec(
        &mut mcp,
        "p = D.collections.new('Nest_Parent')\n\
         C.scene.collection.children.link(p)\n\
         c = D.collections.new('Nest_Child')\n\
         p.children.link(c)",
    );
    let before = import_state(&mut mcp);
    let out = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.glb"), "collection": "Nest_Child"}),
    );
    let after = import_state(&mut mcp);
    let new = added(&before, &after);
    checks.add(
        "nested_destination_keeps_its_parent",
        !out.error
            && new.len() == 2
            && new
                .iter()
                .all(|o| users(&after, o) == json!(["Nest_Child"]) && in_scene(&after, o))
            && coll(&after, "Nest_Parent")[0] == json!(["Nest_Child"])
            && after["root"] == json!([["Nest_Parent"], []])
            && out.data["created"] == json!(false)
            && after["active_coll"] == before["active_coll"],
        format!("{} {after}", out.text),
    );
    checks.add(
        "nested_destination_selection_as_plain_import",
        selection(&after, &new) == glb_ref,
        format!("{:?} vs {glb_ref:?} {after}", selection(&after, &new)),
    );

    // The active collection, nested, as destination: no unlink/relink, so the
    // importer's selection and active object survive.
    import_reset(&mut mcp);
    exec(
        &mut mcp,
        "p = D.collections.new('Act_Parent')\n\
         C.scene.collection.children.link(p)\n\
         c = D.collections.new('Act_Dest')\n\
         p.children.link(c)\n\
         c.objects.link(D.objects.new('Act_Old', None))\n\
         C.view_layer.active_layer_collection = \
         C.view_layer.layer_collection.children['Act_Parent'].children['Act_Dest']",
    );
    let before = import_state(&mut mcp);
    let out = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.glb"), "collection": "Act_Dest"}),
    );
    let after = import_state(&mut mcp);
    let new = added(&before, &after);
    checks.add(
        "active_nested_destination_membership",
        !out.error
            && new.len() == 2
            && new
                .iter()
                .all(|o| users(&after, o) == json!(["Act_Dest"]) && in_scene(&after, o))
            && coll(&after, "Act_Parent")[0] == json!(["Act_Dest"])
            && after["root"] == json!([["Act_Parent"], []])
            && users(&after, "Act_Old") == json!(["Act_Dest"])
            && after["active_coll"] == json!("Act_Dest"),
        format!("{} {after}", out.text),
    );
    checks.add(
        "active_destination_selection_as_plain_import",
        selection(&after, &new) == glb_ref,
        format!("{:?} vs {glb_ref:?} {after}", selection(&after, &new)),
    );

    // The scene collection while it is active, with obj.
    import_reset(&mut mcp);
    let before = import_state(&mut mcp);
    let out = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.obj"), "collection": "Scene Collection"}),
    );
    let after = import_state(&mut mcp);
    let new = added(&before, &after);
    checks.add(
        "scene_collection_selection_as_plain_import",
        !out.error && !new.is_empty() && selection(&after, &new) == obj_ref,
        format!(
            "{} {:?} vs {obj_ref:?} {after}",
            out.text,
            selection(&after, &new)
        ),
    );

    // A new destination other than the active collection: linked before the
    // old link goes, so the objects never leave the view layer.
    for (name, file, reference) in [
        (
            "new_destination_selection_as_plain_import_glb",
            "fx.glb",
            glb_ref,
        ),
        (
            "new_destination_selection_as_plain_import_obj",
            "fx.obj",
            obj_ref,
        ),
    ] {
        import_reset(&mut mcp);
        let before = import_state(&mut mcp);
        let out = mcp.call(
            "file",
            json!({"action": "import", "path": path(file), "collection": "Sel_Dest"}),
        );
        let after = import_state(&mut mcp);
        let new = added(&before, &after);
        checks.add(
            name,
            !out.error
                && !new.is_empty()
                && new.iter().all(|o| users(&after, o) == json!(["Sel_Dest"]))
                && selection(&after, &new) == reference
                && after["active_coll"] == before["active_coll"],
            format!(
                "{} {:?} vs {reference:?} {after}",
                out.text,
                selection(&after, &new)
            ),
        );
    }

    // An excluded active collection does not stop an import into a valid
    // destination.
    import_reset(&mut mcp);
    exec(
        &mut mcp,
        "x = D.collections.new('Excl')\n\
         C.scene.collection.children.link(x)\n\
         lc = C.view_layer.layer_collection.children['Excl']\n\
         C.view_layer.active_layer_collection = lc\n\
         lc.exclude = True",
    );
    let before = import_state(&mut mcp);
    let out = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.glb"), "collection": "Excl_Good"}),
    );
    let after = import_state(&mut mcp);
    let new = added(&before, &after);
    checks.add(
        "excluded_active_collection_still_imports",
        !out.error
            && new.len() == 2
            && new
                .iter()
                .all(|o| users(&after, o) == json!(["Excl_Good"]) && in_scene(&after, o))
            && coll(&after, "Excl")[1] == json!([])
            && after["active_coll"] == before["active_coll"],
        format!("{} {after}", out.text),
    );

    // A library-linked active collection does not stop it either.
    import_reset(&mut mcp);
    mcp.ok(
        "file",
        json!({"action": "import", "path": path("lib.blend"), "link": true, "collections": ["Shelf"]}),
    );
    let set = mcp.call(
        "exec",
        json!({"code": "C.view_layer.active_layer_collection = C.view_layer.layer_collection.children['Shelf']"}),
    );
    let before = import_state(&mut mcp);
    let out = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.glb"), "collection": "Lib_Good"}),
    );
    let after = import_state(&mut mcp);
    let new = added(&before, &after);
    checks.add(
        "linked_active_collection_still_imports",
        !set.error
            && before["active_coll"] == json!("Shelf")
            && !out.error
            && new.len() == 2
            && new
                .iter()
                .all(|o| users(&after, o) == json!(["Lib_Good"]) && in_scene(&after, o))
            && after["active_coll"] == json!("Shelf"),
        format!("{} | {} {after}", set.text, out.text),
    );

    // An excluded destination: the importer cannot use it as the active
    // collection, nor the linked one, so it imports into the scene collection.
    exec(
        &mut mcp,
        "x = D.collections.new('Excl_Dest')\n\
         C.scene.collection.children.link(x)\n\
         C.view_layer.layer_collection.children['Excl_Dest'].exclude = True\n\
         C.view_layer.active_layer_collection = C.view_layer.layer_collection.children['Shelf']",
    );
    let before = import_state(&mut mcp);
    let out = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.glb"), "collection": "Excl_Dest"}),
    );
    let after = import_state(&mut mcp);
    let new = added(&before, &after);
    checks.add(
        "excluded_destination_with_linked_active_collection",
        before["active_coll"] == json!("Shelf")
            && !out.error
            && new.len() == 2
            && new.iter().all(|o| users(&after, o) == json!(["Excl_Dest"]))
            && after["root"][1] == json!([])
            && after["active_coll"] == json!("Shelf"),
        format!("{} {after}", out.text),
    );

    let before = import_state(&mut mcp);
    let out = mcp.call(
        "file",
        json!({"action": "import", "path": path("bad.glb"), "collection": "Lib_Bad"}),
    );
    let after = import_state(&mut mcp);
    checks.add(
        "linked_active_collection_restored_after_failed_import",
        out.error && after == before && after["active_coll"] == json!("Shelf"),
        format!("{} | {after}", out.text),
    );

    // SVG: the requested name is the importer's own collection name.
    for (name, existing) in [
        ("svg_name_collision_new", false),
        ("svg_name_collision_existing", true),
    ] {
        import_reset(&mut mcp);
        if existing {
            mcp.ok("file", json!({"action": "import", "path": path("fx.svg")}));
        }
        let before = import_state(&mut mcp);
        let out = mcp.call(
            "file",
            json!({"action": "import", "path": path("fx.svg"), "collection": "fx.svg"}),
        );
        let after = import_state(&mut mcp);
        let new = added(&before, &after);
        let inner = out.data["collections"][0]
            .as_str()
            .unwrap_or("")
            .to_string();
        let old_kept =
            !existing || before["collections"]["fx.svg"][1] == after["collections"]["fx.svg"][1];
        checks.add(
            name,
            !out.error
                && out.data["collection"] == json!("fx.svg")
                && out.data["created"] == json!(!existing)
                && inner.starts_with("fx.svg.")
                && coll(&after, "fx.svg")[0] == json!([inner])
                && after["root"][0] == json!(["fx.svg"])
                && new.len() == 2
                && new.iter().all(|o| users(&after, o) == json!([inner]))
                && old_kept,
            format!("{} {} {after}", out.text, out.data),
        );
    }

    // A collection that the active scene and another scene both hold, or that
    // is a rigid body world's: what an importer links into it stays there too.
    import_reset(&mut mcp);
    exec(
        &mut mcp,
        "both = D.collections.new('Both')\n\
         C.scene.collection.children.link(both)\n\
         D.scenes.new('Elsewhere').collection.children.link(both)\n\
         C.view_layer.active_layer_collection = C.view_layer.layer_collection.children['Both']",
    );
    let before = import_state(&mut mcp);
    let out = mcp.call(
        "file",
        json!({"action": "import", "path": path("fx.obj"), "collection": "Here_Only"}),
    );
    let after = import_state(&mut mcp);
    let new = added(&before, &after);
    checks.add(
        "object_in_a_collection_shared_by_two_scenes_stays_in_both",
        !out.error
            && new.len() == 1
            && users(&after, &new[0]) == json!(["Both", "Here_Only"])
            && in_scene(&after, &new[0])
            && after["scenes"]["Elsewhere"] == json!([new, ["Both"]]),
        format!("{} {after}", out.text),
    );
    for attr in ["collection", "constraints"] {
        import_reset(&mut mcp);
        exec(
            &mut mcp,
            &format!(
                "bpy.ops.rigidbody.world_add()\n\
                 sim = D.collections.new('Sim')\n\
                 C.scene.collection.children.link(sim)\n\
                 C.scene.rigidbody_world.{attr} = sim\n\
                 C.view_layer.active_layer_collection = C.view_layer.layer_collection.children['Sim']"
            ),
        );
        let before = import_state(&mut mcp);
        let out = mcp.call(
            "file",
            json!({"action": "import", "path": path("fx.obj"), "collection": "Sim_Dest"}),
        );
        let after = import_state(&mut mcp);
        let new = added(&before, &after);
        checks.add(
            &format!("object_in_a_rigid_body_{attr}_collection_stays_in_it"),
            !out.error
                && new.len() == 1
                && users(&after, &new[0]) == json!(["Sim", "Sim_Dest"])
                && in_scene(&after, &new[0]),
            format!("{} {after}", out.text),
        );
    }

    // A linked collection in two places of the layer tree: the one that was
    // active is active again, not the other.
    for (name, active, exclude, file) in [
        (
            "first_of_two_active_places_restored",
            "Place_A",
            "",
            "fx.glb",
        ),
        (
            "second_of_two_active_places_restored",
            "Place_B",
            "",
            "fx.glb",
        ),
        (
            "active_place_restored_beside_an_excluded_one",
            "Place_A",
            "Place_B",
            "fx.glb",
        ),
        (
            "active_place_restored_after_failed_import",
            "Place_A",
            "",
            "bad.glb",
        ),
    ] {
        import_reset(&mut mcp);
        mcp.ok(
            "file",
            json!({"action": "import", "path": path("lib.blend"), "link": true, "collections": ["Shelf"]}),
        );
        exec(
            &mut mcp,
            &format!(
                "shelf = D.collections['Shelf']\n\
                 for n in ('Place_A', 'Place_B'):\n    \
                     p = D.collections.new(n)\n    \
                     C.scene.collection.children.link(p)\n    \
                     p.children.link(shelf)\n\
                 C.scene.collection.children.unlink(shelf)\n\
                 top = C.view_layer.layer_collection.children\n\
                 if '{exclude}': top['{exclude}'].children['Shelf'].exclude = True\n\
                 C.view_layer.active_layer_collection = top['{active}'].children['Shelf']"
            ),
        );
        let before = import_state(&mut mcp);
        let out = mcp.call(
            "file",
            json!({"action": "import", "path": path(file), "collection": "Place_Dest"}),
        );
        let after = import_state(&mut mcp);
        let fails = file == "bad.glb";
        checks.add(
            name,
            before["active_path"] == json!([active, "Shelf"])
                && after["active_path"] == before["active_path"]
                && out.error == fails
                && added(&before, &after).len() == if fails { 0 } else { 2 },
            format!(
                "{} {} -> {}",
                out.text, before["active_path"], after["active_path"]
            ),
        );
    }

    mcp.ok("session", json!({"action": "close"}));
    checks.finish("IMPORT_DESTINATION_CHECKS");
}

/// Stands in for the SVG importer. Each file name picks one fixed scenario;
/// nothing is read from the file. `sys.standin_runs` records what each run
/// added and the order of all collections, also when the scenario fails.
const STAND_IN_IMPORTER: &str = r#"
import os, sys
sys.standin_runs = []
def new_coll(name, *parents):
    c = bpy.data.collections.new(name)
    for p in parents: p.children.link(c)
    return c
def new_obj(name, *holders):
    o = bpy.data.objects.new(name, None)
    for h in holders: h.objects.link(o)
    return o
def nest(sc):
    outer = new_coll('Nest_Outer', sc)
    inner = new_coll('Nest_Inner', outer, sc)
    new_obj('Nest_A', inner, sc)
    new_obj('Nest_InLoose', new_coll('Nest_Loose'))
    new_obj('Nest_Orphan')
def dual(sc):
    loose = new_coll('Dual_Loose')
    a = new_obj('Dual_A', loose, sc)
    new_obj('Dual_B', new_coll('Dual_Sub', loose, sc)).parent = a
def many(sc):
    for i in range(300): new_obj(f'NewObj_{i}', new_coll(f'New_{i}', sc))
def deep(sc):
    outer = new_coll('Deep_Outer', sc)
    new_coll('Deep_Leaf', new_coll('Deep_Mid', outer), sc)
    new_obj('Deep_Far', bpy.data.collections['Far_Coll'], sc)
    shared = bpy.data.collections['Shared_Old']
    outer.children.link(shared)
    new_obj('Deep_Shared', shared, sc)
    new_obj('Deep_GrandObj', new_coll('Deep_Grand', shared))
    new_obj('Deep_Grand2Obj', new_coll('Deep_Grand2', shared, sc))
def held(sc):
    olds = [bpy.data.collections[n] for n in ('Held_A', 'Held_B') if n in bpy.data.collections]
    new_obj('Held_Obj', sc, *olds)
    new_obj('Held_SubObj', new_coll('Held_Sub', sc, *olds))
def switch(sc):
    new_obj('Switch_Obj', sc)
    vl = bpy.context.view_layer
    vl.active_layer_collection = vl.layer_collection.children['Place_B'].children['Twice']
def partial_raise(sc):
    new_obj('Partial_Obj', new_coll('Partial_Coll', sc))
    new_obj('Partial_Loose', sc)
    raise RuntimeError('stand-in importer failed halfway')
def partial_cancel(sc):
    new_obj('Partial_Obj', new_coll('Partial_Coll', sc))
    return 'CANCELLED'
def place_fail(sc):
    new_obj('Fail_Obj', new_coll('Fail_A', sc))
    new_coll('Fail_Z', sc).children.link(bpy.data.collections['Fail_Dest'])
def drop_active(sc):
    new_obj('Drop_Obj', sc)
    bpy.data.collections['Drop_Parent'].children.unlink(bpy.data.collections['Drop_Active'])
def drop_active_raise(sc):
    drop_active(sc)
    raise RuntimeError('stand-in importer failed halfway')
SCENARIOS = {f.__name__ + '.svg': f for f in
             (nest, dual, many, deep, held, switch, partial_raise, partial_cancel, place_fail,
              drop_active, drop_active_raise)}
class StandIn(bpy.types.Operator):
    bl_idname = 'import_curve.svg'
    bl_label = 'Stand-in importer'
    filepath: bpy.props.StringProperty()
    def execute(self, context):
        name = os.path.basename(self.filepath)
        old = set(bpy.data.objects.keys())
        try:
            return {SCENARIOS[name](context.scene.collection) or 'FINISHED'}
        finally:
            sys.standin_runs.append([name, sorted(set(bpy.data.objects.keys()) - old),
                                     bpy.data.collections.keys()])
bpy.utils.register_class(StandIn)
"#;

/// Placement after importers that link things in ways no importer of this
/// Blender does, and imports that fail halfway.
#[test]
#[ignore = "needs Blender installed"]
fn import_collection_places_what_unusual_importers_add() {
    let dir = TestDir::new("import_standin");
    let path = |name: &str| dir.0.join(name).to_string_lossy().replace('\\', "/");
    // Full exec: the stand-in importer registers an operator.
    let mut mcp = Mcp::start_with(&["--exec", "full"]);
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    let mut checks = Checks::default();
    let exec = |mcp: &mut Mcp, code: &str| mcp.ok("exec", json!({"code": code})).text;
    let users = |st: &Value, o: &str| st["objects"][o][0].clone();
    let in_scene = |st: &Value, o: &str| st["objects"][o][2] == json!(true);
    let coll = |st: &Value, c: &str| st["collections"][c].clone();
    for name in [
        "nest",
        "dual",
        "many",
        "deep",
        "held",
        "switch",
        "partial_raise",
        "partial_cancel",
        "place_fail",
        "drop_active",
        "drop_active_raise",
    ] {
        std::fs::write(dir.0.join(format!("{name}.svg")), "<svg/>").unwrap();
    }
    exec(&mut mcp, STAND_IN_IMPORTER);

    // A new collection nested in another and also linked in the scene, an
    // object in a new collection and the scene, a new collection linked
    // nowhere, and an object in no collection.
    import_reset(&mut mcp);
    let nest = mcp.call(
        "file",
        json!({"action": "import", "path": path("nest.svg"), "collection": "Nest_Dest"}),
    );
    let st = import_state(&mut mcp);
    checks.add(
        "nested_collections_keep_their_nesting",
        !nest.error
            && coll(&st, "Nest_Dest") == json!([["Nest_Outer"], [], true])
            && coll(&st, "Nest_Outer") == json!([["Nest_Inner"], [], true])
            && !st["root"][0].as_array().is_some_and(|s| {
                s.contains(&json!("Nest_Outer")) || s.contains(&json!("Nest_Inner"))
            }),
        format!("{} {st}", nest.text),
    );
    checks.add(
        "object_in_new_and_old_collection_stays_in_new_only",
        users(&st, "Nest_A") == json!(["Nest_Inner"]),
        st["objects"].to_string(),
    );
    checks.add(
        "unlinked_collection_and_orphan_left_alone",
        users(&st, "Nest_Orphan") == json!([])
            && users(&st, "Nest_InLoose") == json!(["Nest_Loose"])
            && st["collections"]["Nest_Dest"][0] == json!(["Nest_Outer"]),
        st["objects"].to_string(),
    );
    checks.add(
        "nested_reply_lists_placed_and_left_out",
        nest.data["objects"] == json!(["Nest_A"])
            && nest.data["collections"] == json!(["Nest_Outer"])
            && nest.data["left_out"] == json!(["Nest_InLoose", "Nest_Orphan"]),
        nest.data.to_string(),
    );

    // Loose memberships: what the importer linked into the scene moves into
    // the destination and stays reachable; links to the loose collection stay.
    import_reset(&mut mcp);
    let before = import_state(&mut mcp);
    let out = mcp.call(
        "file",
        json!({"action": "import", "path": path("dual.svg"), "collection": "Dual_Dest"}),
    );
    let after = import_state(&mut mcp);
    checks.add(
        "dual_linked_object_stays_in_scene_via_destination",
        !out.error
            && users(&after, "Dual_A") == json!(["Dual_Dest", "Dual_Loose"])
            && in_scene(&after, "Dual_A"),
        format!("{} {after}", out.text),
    );
    checks.add(
        "dual_linked_subcollection_stays_in_scene_via_destination",
        coll(&after, "Dual_Dest")[0] == json!(["Dual_Sub"])
            && coll(&after, "Dual_Loose")[0] == json!(["Dual_Sub"])
            && coll(&after, "Dual_Sub")[2] == json!(true)
            && users(&after, "Dual_B") == json!(["Dual_Sub"])
            && in_scene(&after, "Dual_B"),
        after["collections"].to_string(),
    );
    checks.add(
        "dual_linked_hierarchy_and_scene_identity_kept",
        after["objects"]["Dual_B"][1] == json!("Dual_A")
            && after["scene"] == before["scene"]
            && coll(&after, "Dual_Loose")[2] == json!(false)
            && coll(&after, "Dual_Loose")[1] == json!(["Dual_A"])
            && after["root"] == json!([["Dual_Dest"], []]),
        after.to_string(),
    );
    checks.add(
        "dual_linked_reply_places_both",
        out.data["objects"] == json!(["Dual_A", "Dual_B"])
            && out.data["left_out"] == json!([])
            && out.data["collections"] == json!(["Dual_Sub"]),
        out.data.to_string(),
    );

    // Many new top-level collections next to many old ones: every new one
    // moves, no old one does (correctness of the one-pass index).
    import_reset(&mut mcp);
    exec(
        &mut mcp,
        "for i in range(300):\n    c = D.collections.new(f'Old_{i}')\n    C.scene.collection.children.link(c)\n    \
         c.objects.link(D.objects.new(f'OldObj_{i}', None))",
    );
    let out = mcp.call(
        "file",
        json!({"action": "import", "path": path("many.svg"), "collection": "Many_Dest"}),
    );
    // The full state is too large for one exec reply here; count instead.
    let summary = exec(
        &mut mcp,
        "import json\n\
         root = [c.name for c in C.scene.collection.children]\n\
         dest = D.collections.get('Many_Dest') or C.scene.collection\n\
         bad_old = [i for i in range(300) if [c.name for c in D.objects[f'OldObj_{i}'].users_collection] != [f'Old_{i}']]\n\
         bad_new = [i for i in range(300) if [c.name for c in D.objects[f'NewObj_{i}'].users_collection] != [f'New_{i}']]\n\
         print('MANY', json.dumps({'root': len(root), 'root_ok': all(n == 'Many_Dest' or n.startswith('Old_') for n in root),\n\
         'dest_children': len(dest.children), 'dest_all': len(dest.all_objects), 'bad_old': bad_old, 'bad_new': bad_new}))",
    );
    let many: Value = summary
        .lines()
        .find_map(|l| l.split_once("MANY "))
        .and_then(|(_, j)| serde_json::from_str(j).ok())
        .unwrap_or(Value::Null);
    checks.add(
        "many_new_collections_all_placed_old_ones_kept",
        !out.error
            && out.data["collections"]
                .as_array()
                .is_some_and(|c| c.len() == 300)
            && out.data["objects"]
                .as_array()
                .is_some_and(|o| o.len() == 300)
            && many
                == json!({"root": 301, "root_ok": true, "dest_children": 300, "dest_all": 300,
                              "bad_old": [], "bad_new": []}),
        format!(
            "{} {many}",
            out.text
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect::<String>()
        ),
    );

    import_reset(&mut mcp);
    exec(
        &mut mcp,
        "s = D.scenes.new('Elsewhere')\n\
         far = D.collections.new('Far_Coll')\n\
         s.collection.children.link(far)\n\
         far.objects.link(D.objects.new('Far_Old', None))\n\
         shared = D.collections.new('Shared_Old')\n\
         C.scene.collection.children.link(shared)",
    );
    let out = mcp.call(
        "file",
        json!({"action": "import", "path": path("deep.svg"), "collection": "Deep_Dest"}),
    );
    let after = import_state(&mut mcp);
    checks.add(
        "deep_nesting_kept_below_the_top_collection",
        !out.error
            && coll(&after, "Deep_Dest")[0] == json!(["Deep_Outer"])
            && coll(&after, "Deep_Outer")[0] == json!(["Deep_Mid", "Shared_Old"])
            && coll(&after, "Deep_Mid")[0] == json!(["Deep_Leaf"])
            && coll(&after, "Deep_Leaf")[2] == json!(true)
            && after["root"][0] == json!(["Deep_Dest", "Shared_Old"]),
        format!("{} {}", out.text, after["collections"]),
    );
    checks.add(
        "other_scene_links_of_new_objects_kept",
        users(&after, "Deep_Far") == json!(["Deep_Dest", "Far_Coll"])
            && in_scene(&after, "Deep_Far")
            && coll(&after, "Far_Coll")[1] == json!(["Deep_Far", "Far_Old"])
            && coll(&after, "Far_Coll")[2] == json!(false),
        after["objects"].to_string(),
    );
    checks.add(
        "old_collection_inside_a_placed_one_keeps_its_objects",
        users(&after, "Deep_Shared") == json!(["Shared_Old"])
            && in_scene(&after, "Deep_Shared")
            && after["root"][1] == json!([]),
        after["objects"].to_string(),
    );
    checks.add(
        "new_collection_linked_only_under_an_old_one_inside_a_placed_one_kept",
        coll(&after, "Shared_Old")[0] == json!(["Deep_Grand", "Deep_Grand2"])
            && coll(&after, "Deep_Grand")[2] == json!(true)
            && users(&after, "Deep_GrandObj") == json!(["Deep_Grand"])
            && in_scene(&after, "Deep_GrandObj"),
        format!("{} {}", after["collections"], after["objects"]),
    );
    checks.add(
        "new_collection_under_an_old_one_inside_a_placed_one_loses_its_root_link",
        coll(&after, "Deep_Grand2")[2] == json!(true)
            && users(&after, "Deep_Grand2Obj") == json!(["Deep_Grand2"])
            && in_scene(&after, "Deep_Grand2Obj")
            && after["root"][0] == json!(["Deep_Dest", "Shared_Old"]),
        format!("{} {}", after["root"], after["collections"]),
    );
    checks.add(
        "deep_reply_places_everything",
        out.data["objects"]
            == json!(["Deep_Far", "Deep_Grand2Obj", "Deep_GrandObj", "Deep_Shared"])
            && out.data["collections"] == json!(["Deep_Outer"])
            && out.data["left_out"] == json!([]),
        out.data.to_string(),
    );

    // The old collections that also hold the new object and collection belong
    // to another scene too, or to the rigid body world: those links stay.
    for (name, setup, other) in [
        (
            "links_in_collections_shared_with_another_scene_kept",
            "s = D.scenes.new('Elsewhere')\n\
             a = D.collections.new('Held_A')\n\
             C.scene.collection.children.link(a)\n\
             s.collection.children.link(a)\n\
             p = D.collections.new('Elsewhere_Parent')\n\
             s.collection.children.link(p)\n\
             b = D.collections.new('Held_B')\n\
             C.scene.collection.children.link(b)\n\
             p.children.link(b)",
            Some("Elsewhere"),
        ),
        (
            "links_in_rigid_body_collections_kept",
            "bpy.ops.rigidbody.world_add()\n\
             a = D.collections.new('Held_A')\n\
             b = D.collections.new('Held_B')\n\
             C.scene.collection.children.link(a)\n\
             C.scene.collection.children.link(b)\n\
             C.scene.rigidbody_world.collection = a\n\
             C.scene.rigidbody_world.constraints = b",
            None,
        ),
    ] {
        import_reset(&mut mcp);
        exec(&mut mcp, setup);
        let out = mcp.call(
            "file",
            json!({"action": "import", "path": path("held.svg"), "collection": "Held_Dest"}),
        );
        let after = import_state(&mut mcp);
        let sub = json!(["Held_Sub"]);
        checks.add(
            name,
            !out.error
                && users(&after, "Held_Obj") == json!(["Held_A", "Held_B", "Held_Dest"])
                && ["Held_A", "Held_B", "Held_Dest"]
                    .iter()
                    .all(|c| coll(&after, c)[0] == sub)
                && users(&after, "Held_SubObj") == sub
                && in_scene(&after, "Held_SubObj")
                && after["root"] == json!([["Held_A", "Held_B", "Held_Dest"], []])
                && other
                    .is_none_or(|s| after["scenes"][s][0] == json!(["Held_Obj", "Held_SubObj"])),
            format!("{} {after}", out.text),
        );
    }

    // An importer that activates another place of the same collection.
    import_reset(&mut mcp);
    exec(
        &mut mcp,
        "twice = D.collections.new('Twice')\n\
         for n in ('Place_A', 'Place_B'):\n    \
             p = D.collections.new(n)\n    \
             C.scene.collection.children.link(p)\n    \
             p.children.link(twice)\n\
         C.view_layer.active_layer_collection = \
         C.view_layer.layer_collection.children['Place_A'].children['Twice']",
    );
    let before = import_state(&mut mcp);
    let out = mcp.call(
        "file",
        json!({"action": "import", "path": path("switch.svg"), "collection": "Switch_Dest"}),
    );
    let after = import_state(&mut mcp);
    checks.add(
        "active_place_restored_after_the_importer_changed_it",
        !out.error
            && before["active_path"] == json!(["Place_A", "Twice"])
            && after["active_path"] == before["active_path"]
            && users(&after, "Switch_Obj") == json!(["Switch_Dest"]),
        format!("{} {after}", out.text),
    );

    // Failures after the importer added data, by raising, by cancelling and
    // while placing it. `runs` proves that the importer got that far.
    type Failure<'a> = (&'a str, &'a str, &'a str, &'a str, Value, &'a [&'a str]);
    let failures: [Failure; 6] = [
        (
            "partial_raise_new_destination_rolled_back",
            "partial_raise.svg",
            "Partial_Dest",
            "pass",
            json!(["Partial_Loose", "Partial_Obj"]),
            &["stand-in importer failed halfway"],
        ),
        (
            "partial_raise_existing_destination_rolled_back",
            "partial_raise.svg",
            "Partial_Keep",
            "k = D.collections.new('Partial_Keep')\n\
             C.scene.collection.children.link(k)\n\
             k.objects.link(D.objects.new('Partial_Old', None))",
            json!(["Partial_Loose", "Partial_Obj"]),
            &["stand-in importer failed halfway"],
        ),
        (
            "partial_cancel_new_destination_rolled_back",
            "partial_cancel.svg",
            "Partial_Dest",
            "pass",
            json!(["Partial_Obj"]),
            &["did not finish (returned {'CANCELLED'})"],
        ),
        // Fail_A is placed first; Fail_Z holds the destination, so linking it
        // there would make a loop, which Blender refuses.
        (
            "failed_placement_rolled_back",
            "place_fail.svg",
            "Fail_Dest",
            "C.scene.collection.children.link(D.collections.new('Fail_Dest'))",
            json!(["Fail_Obj"]),
            &[
                "moving it into collection 'Fail_Dest' failed: RuntimeError: Error: Collection 'Fail_Z'",
            ],
        ),
        // The importer takes the active collection away, so it cannot be
        // made active again.
        (
            "active_collection_removed_by_the_importer_rolled_back",
            "drop_active.svg",
            "Drop_Dest",
            "p = D.collections.new('Drop_Parent')\n\
             C.scene.collection.children.link(p)\n\
             p.children.link(D.collections.new('Drop_Active'))\n\
             C.view_layer.active_layer_collection = \
             C.view_layer.layer_collection.children['Drop_Parent'].children['Drop_Active']",
            json!(["Drop_Obj"]),
            &[
                "but restoring the active collection failed: RuntimeError: it is no longer in the view layer",
            ],
        ),
        (
            "active_collection_removed_by_a_failing_importer_rolled_back",
            "drop_active_raise.svg",
            "Drop_Dest",
            "p = D.collections.new('Drop_Parent')\n\
             C.scene.collection.children.link(p)\n\
             p.children.link(D.collections.new('Drop_Active'))\n\
             C.view_layer.active_layer_collection = \
             C.view_layer.layer_collection.children['Drop_Parent'].children['Drop_Active']",
            json!(["Drop_Obj"]),
            &[
                "stand-in importer failed halfway",
                "; restoring the active collection also failed: RuntimeError: it is no longer in the view layer",
            ],
        ),
    ];
    for (name, file, dest, setup, adds, why) in failures {
        import_reset(&mut mcp);
        exec(&mut mcp, setup);
        exec(&mut mcp, "import sys\nsys.standin_runs.clear()");
        let before = import_state(&mut mcp);
        let out = mcp.call(
            "file",
            json!({"action": "import", "path": path(file), "collection": dest}),
        );
        let after = import_state(&mut mcp);
        let runs = exec(
            &mut mcp,
            "import json, sys\nprint('RUNS', json.dumps(sys.standin_runs))",
        );
        let runs: Value = runs
            .lines()
            .find_map(|l| l.split_once("RUNS "))
            .and_then(|(_, j)| serde_json::from_str(j).ok())
            .unwrap_or(Value::Null);
        let at = |c: &str| {
            runs[0][2]
                .as_array()
                .and_then(|all| all.iter().position(|n| n == c))
        };
        checks.add(
            name,
            out.error
                && why.iter().all(|w| out.text.contains(w))
                && out.text.contains("The scene was rolled back.")
                && runs.as_array().is_some_and(|r| r.len() == 1)
                && runs[0][0] == json!(file)
                && runs[0][1] == adds
                && (file != "place_fail.svg"
                    || (at("Fail_A").is_some() && at("Fail_A") < at("Fail_Z")))
                && after == before
                && !after.is_null(),
            format!("{} | {runs} | {after}", out.text),
        );
    }

    mcp.ok("session", json!({"action": "close"}));
    checks.finish("IMPORT_STAND_IN_CHECKS");
}

#[test]
#[ignore = "needs Blender installed"]
fn import_blend_selective_link_and_export_receipt() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    let dir = std::env::temp_dir().join(format!("bmcp_e2e_imp_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let lib = dir.join("lib.blend");
    let glb = dir.join("out.glb");

    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "Lib_Keep", "collection": "LibColl"}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "sphere", "name": "Lib_Skip", "collection": "LibColl"}),
    );
    mcp.ok("file", json!({"action": "save_as", "path": lib}));

    // Export receipt includes size_bytes and sha256
    let exp = mcp.ok(
        "file",
        json!({"action": "export", "path": glb, "objects": ["Lib_Keep"]}),
    );
    assert!(exp.text.contains("sha256="), "{}", exp.text);
    assert_eq!(exp.data["object_count"], json!(1));
    assert!(exp.data["sha256"].as_str().unwrap_or("").len() == 64);

    // Start fresh file and selectively link only Lib_Keep into ImportedColl
    mcp.ok("file", json!({"action": "new", "discard_changes": true}));
    let imp = mcp.ok(
        "file",
        json!({"action": "import", "path": lib, "link": true, "objects": ["Lib_Keep"], "collection": "ImportedColl"}),
    );
    assert!(imp.text.contains("Linked 1 object(s)"), "{}", imp.text);
    let sc = mcp.ok("scene", json!({"name": "Lib_*"}));
    assert!(
        sc.text.contains("Lib_Keep") && !sc.text.contains("Lib_Skip"),
        "{}",
        sc.text
    );

    let _ = std::fs::remove_dir_all(&dir);
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn stage_hdri_twopoint_camera_and_color_management() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    // Architectural 2-point camera: strictly vertical camera Y axis and centered target.
    let staged = mcp.ok(
        "stage",
        json!({
            "targets": ["Cube"],
            "camera": "iso",
            "lens": 35.0,
            "two_point": true,
            "clip": [0.05, 500.0],
            "dof_fstop": 2.8,
            "view_transform": "AgX",
            "exposure": -0.5,
            "look": "None"
        }),
    );
    assert!(staged.text.contains("2-point"), "{}", staged.text);
    let data = &staged.data;
    assert_eq!(data["camera"]["name"], "Stage_Camera", "{data}");
    assert_eq!(data["camera"]["two_point"], true, "{data}");
    assert_eq!(data["camera"]["dof"]["enabled"], true, "{data}");
    assert_eq!(data["color_management"]["view_transform"], "AgX", "{data}");
    assert!(
        (data["color_management"]["exposure"].as_f64().unwrap_or(0.0) - (-0.5)).abs() < 1e-4,
        "{data}"
    );
    let shift_y = data["camera"]["shift"][1].as_f64().unwrap_or(0.0);
    assert!(
        shift_y.abs() > 0.05,
        "expected non-zero two_point shift_y: {data}"
    );

    // Verify camera local Y is strictly (0, 0, 1) and Cube origin projects dead-center (0.5, 0.5).
    let check_cam = mcp.ok(
        "exec",
        json!({
            "read_only": true,
            "code": "from bpy_extras.object_utils import world_to_camera_view\ncam = C.scene.camera\nup = cam.matrix_world.to_3x3() @ mathutils.Vector((0, 1, 0))\nndc = world_to_camera_view(C.scene, cam, D.objects['Cube'].location)\n(round(up.z, 5), round(ndc.x, 4), round(ndc.y, 4), round(cam.data.clip_start, 4), round(cam.data.clip_end, 1), cam.data.dof.use_dof, round(cam.data.dof.aperture_fstop, 2))"
        }),
    );
    assert!(
        check_cam
            .text
            .contains("(1.0, 0.5, 0.5, 0.05, 500.0, True, 2.8)"),
        "{}",
        check_cam.text
    );

    // Tune existing camera in-place without passing `camera`.
    let tuned = mcp.ok(
        "stage",
        json!({
            "lens": 50.0,
            "shift": [0.1, -0.2],
            "dof_distance": 4.25
        }),
    );
    assert!(tuned.text.contains("lens 50 mm"), "{}", tuned.text);
    let tdata = &tuned.data;
    assert_eq!(tdata["camera"]["name"], "Stage_Camera", "{tdata}");
    assert!((tdata["camera"]["lens"].as_f64().unwrap() - 50.0).abs() < 1e-4);
    assert!((tdata["camera"]["shift"][0].as_f64().unwrap() - 0.1).abs() < 1e-4);
    assert!((tdata["camera"]["shift"][1].as_f64().unwrap() - (-0.2)).abs() < 1e-4);
    assert!((tdata["camera"]["dof"]["focus_distance"].as_f64().unwrap() - 4.25).abs() < 1e-4);

    // Create a small test image on disk and load it as a local HDRI world with rotation.
    let hdri_path =
        std::env::temp_dir().join(format!("bmcp_stage_hdri_{}.png", std::process::id()));
    let hdri_s = hdri_path.to_string_lossy().replace('\\', "/");
    mcp.ok(
        "exec",
        json!({
            "code": format!(
                "img = D.images.new('TmpHdri', width=8, height=4)\nimg.filepath_raw = '{hdri_s}'\nimg.file_format = 'PNG'\nimg.save()\nD.images.remove(img)"
            )
        }),
    );
    let hdri_res = mcp.ok(
        "stage",
        json!({
            "hdri": hdri_s,
            "hdri_rotation": 90.0,
            "world_strength": 1.75
        }),
    );
    assert!(hdri_res.text.contains("world HDRI"), "{}", hdri_res.text);
    let rot_only = mcp.ok("stage", json!({"hdri_rotation": 180.0}));
    assert!(
        rot_only.text.contains("rotation 180 deg"),
        "{}",
        rot_only.text
    );
    let check_world = mcp.ok(
        "exec",
        json!({
            "read_only": true,
            "code": "nt = C.scene.world.node_tree\nm = [n for n in nt.nodes if n.bl_idname == 'ShaderNodeMapping'][0]\nb = [n for n in nt.nodes if n.bl_idname == 'ShaderNodeBackground'][0]\ne = [n for n in nt.nodes if n.bl_idname == 'ShaderNodeTexEnvironment'][0]\n(round(math.degrees(m.inputs['Rotation'].default_value[2]), 1), round(b.inputs['Strength'].default_value, 2), e.image is not None)"
        }),
    );
    assert!(
        check_world.text.contains("(180.0, 1.75, True)"),
        "{}",
        check_world.text
    );
    let _ = std::fs::remove_file(&hdri_path);

    // Validation errors.
    let bad_top = mcp.call("stage", json!({"camera": "top", "two_point": true}));
    assert!(
        bad_top.error && bad_top.text.contains("two_point"),
        "{}",
        bad_top.text
    );
    let bad_both = mcp.call(
        "stage",
        json!({"world": [0.1, 0.1, 0.1], "hdri": "/tmp/nope.hdr"}),
    );
    assert!(
        bad_both.error && bad_both.text.contains("not both"),
        "{}",
        bad_both.text
    );
    let bad_missing = mcp.call(
        "stage",
        json!({"hdri": "/tmp/definitely_missing_hdri_99999.hdr"}),
    );
    assert!(
        bad_missing.error && bad_missing.text.contains("not found"),
        "{}",
        bad_missing.text
    );

    mcp.ok("session", json!({"action": "close"}));
}

/// A cancel that lands while an undo step is saved or a rollback runs breaks
/// neither: every edit that stays has an undo step of its own, and a failed
/// edit is taken back. One that lands before that ends the call and changes
/// nothing, even when something in Blender swallows the exception.
///
/// Where the exception must not arrive, nothing in Blender shows that the
/// cancel did. Most of those cases are the first step of an atomic=false batch,
/// which runs it as a call of its own: the second step is skipped only if the
/// cancel came in time, and if it did not, the case runs again with a longer
/// hold. "exec, commit", "exec, rollback" and the two of the atomic batch
/// cannot tell: a cancel later than their 2 s makes them prove nothing, but
/// never fail. The batch twins of the two exec cases do prove it.
#[test]
#[ignore = "needs Blender installed"]
fn a_cancel_never_leaves_an_edit_without_its_undo_step() {
    let dir = TestDir::new("undo_cancel");
    let (held, go) = (dir.0.join("held"), dir.0.join("go"));
    // hold() says where the call is and stays there until the cancel was sent
    // and had `margin` seconds to arrive, unless the exception ends it first.
    // hold_op() does that once, in front of one of the bpy.ops.ed operators.
    let setup = format!(
        r#"
import bpy, functools, itertools, operator, os, time
def note(text):
    with open({held} + '.new', 'w') as f:
        f.write(text)
    os.replace({held} + '.new', {held})
def wait():
    end = time.monotonic() + 60
    while not os.path.exists({go}):
        if time.monotonic() > end:
            raise RuntimeError('no go within 60 s')
        time.sleep(0.005)
    end = time.monotonic() + margin
    while time.monotonic() < end:
        time.sleep(0.005)
def hold():
    try:
        # In here, for the cancel can come as soon as the file is there.
        note('held')
        wait()
    except KeyboardInterrupt:
        note('interrupted')
        raise
def hold_op(name, message=''):
    real = bpy.ops.ed
    class Ed:
        def __getattr__(self, op):
            def run(**kw):
                if op == name and kw.get('message', '').startswith(message):
                    del bpy.ops.ed
                    hold()
                return getattr(real, op)(**kw)
            return run
    bpy.ops.ed = Ed()
def hold_save(*_):
    bpy.app.handlers.save_pre.remove(hold_save)
    hold()
def moved(self, context):
    self.location.x += 100
    hold()
class Slow:
    # Its text is ready 5 s after the cancel was sent, once, and all of it is
    # made in C: the exception has to wait. all() ends when the file is there.
    no_go = map(operator.not_, map(os.access, itertools.repeat({go}, 6000),
        map(bool, map(time.sleep, itertools.repeat(0.01)))))
    __str__ = staticmethod(functools.partial(''.join, filter(None, map(operator.call, [
        functools.partial(os.replace, {held} + '.new', {held}),
        functools.partial(all, no_go),
        functools.partial(time.sleep, 5)]))))
def hold_in_c():
    with open({held} + '.new', 'w') as f:
        f.write('held')
    bpy.app.handlers.depsgraph_update_post.append(functools.partial('{{0}}'.format, Slow()))
bpy.types.Object.e2e_hold = bpy.props.IntProperty(update=moved)
bpy.app.driver_namespace['hold'] = hold
"#,
        held = json!(held),
        go = json!(go)
    );
    // Where the cube is, and the objects the case made.
    let state = |mcp: &mut Mcp| {
        let out = mcp.call(
            "exec",
            json!({"read_only": true, "code": "str(round(D.objects['Cube'].location.x)) + ':' + ' '.join(sorted(o.name for o in D.objects if o.name.startswith('E2E_')))"}),
        );
        out.text
            .trim()
            .trim_start_matches("=> ")
            .trim_matches('\'')
            .to_string()
    };
    let script = |code: &str| json!({"code": code});
    let step = |code: &str| json!({"op": "exec", "args": {"code": code}});
    let batch = |atomic: bool, steps: [Value; 2]| json!({"atomic": atomic, "steps": steps});
    let make = |name: &str| format!("C.collection.objects.link(D.objects.new('{name}', None))\n");
    let (a, b) = (make("E2E_A"), make("E2E_B"));
    let fail = format!("{a}raise ValueError('no luck')");
    let swallow = format!(
        "{a}try:\n    bpy.app.driver_namespace['hold']()\nexcept KeyboardInterrupt:\n    pass"
    );
    let mesh = json!({"op": "set_geometry", "objects": ["E2E_A"],
        "verts": [[0,0,0],[1,0,0],[0,1,0]], "faces": [[0,1,2]]});
    let bad_set = json!({"target": "object:Cube", "values": {"location": [500, 0, 0], "nope": 1}});
    let save = |action: &str| json!({"op": "file", "args": {"action": action, "path": dir.0.join(format!("{action}.blend"))}});
    let mesh_step = json!({"op": "mesh_edit", "args": mesh.clone()});
    let bad_step = json!({"op": "set", "args": bad_set});

    let commit = "hold_op('undo_push', 'MCP: ')";
    let failed = "hold_op('undo_push', 'MCP failed step')";
    let undo = "hold_op('undo')";
    // Case, where it is held, the call, what it made that stays, and whether
    // the exception may reach Python there.
    #[rustfmt::skip]
    let cases = [
        // The first change of a session: nothing to undo to is saved yet.
        ("before the first edit", "hold_op('undo_push', 'MCP baseline')", "mesh_edit", mesh, "", true),
        ("edit, commit", commit, "batch", batch(false, [mesh_step, step(&b)]), "E2E_A", false),
        ("exec, commit", commit, "exec", script(&a), "E2E_A", false),
        ("atomic batch, commit", commit, "batch", batch(true, [step(&a), step(&b)]), "E2E_A E2E_B", false),
        ("sequential batch, commit", commit, "batch", batch(false, [step(&a), step(&b)]), "E2E_A", false),
        ("edit, rollback step", failed, "batch", batch(false, [bad_step.clone(), step(&b)]), "", false),
        ("edit, rollback", undo, "batch", batch(false, [bad_step, step(&b)]), "", false),
        ("exec, rollback step", failed, "batch", batch(false, [step(&fail), step(&b)]), "", false),
        ("exec, rollback", undo, "exec", script(&fail), "", false),
        ("atomic batch, rollback", undo, "batch", batch(true, [step(&a), step(&fail)]), "", false),
        ("sequential batch, rollback", undo, "batch", batch(false, [step(&fail), step(&b)]), "", false),
        ("edit, swallowed", "0", "set", json!({"target": "object:Cube", "values": {"e2e_hold": 1}}), "", true),
        ("exec, swallowed", "0", "exec", script(&swallow), "", true),
        ("atomic batch, swallowed", "0", "batch", batch(true, [step(&b), step(&swallow)]), "", true),
        ("sequential batch, swallowed", "0", "batch", batch(false, [step(&swallow), step(&b)]), "", true),
        // Raised in the middle of the edit, but not delivered before its end.
        ("edit, still pending", "hold_in_c()", "set", json!({"target": "object:Cube", "values": {"location": [500, 0, 0]}}), "", false),
        // The first step has its own undo step; the second can be interrupted.
        ("sequential batch, second step", "0", "batch", batch(false, [step(&b), step(&swallow)]), "E2E_B", true),
        // The file is written, so the scene has to keep what is in it.
        ("atomic batch, swallowed in its save", "bpy.app.handlers.save_pre.append(hold_save)",
            "batch", batch(true, [step(&a), save("save_as")]), "E2E_A", true),
        ("atomic batch, swallowed in its save copy", "bpy.app.handlers.save_pre.append(hold_save)",
            "batch", batch(true, [step(&a), save("save_copy")]), "E2E_A", true),
    ];
    let mut wrong = Vec::new();
    let mut margins = Vec::new();
    for (case, at, tool, args, made, reaches) in cases {
        // Longer costs nothing where the exception ends the hold.
        margins.extend(if reaches { vec![30] } else { vec![30, 10, 2] });
        while let Some(margin) = margins.pop() {
            let _ = std::fs::remove_file(&held);
            let _ = std::fs::remove_file(&go);
            // Its own Blender: without the fix, an atomic batch crashed one that
            // earlier cases had used, and that would hide the cases after it.
            let mut mcp = Mcp::start_with(&["--exec", "full"]);
            mcp.ok(
                "session",
                json!({"action": "launch", "headless": true, "factory_startup": true}),
            );
            // A change before the edit, except where the edit has to be the first.
            let first = case == "before the first edit";
            let nudge = json!({"code": "D.objects['Cube'].location.x += 1"});
            if !first {
                mcp.ok("exec", nudge.clone());
            }
            mcp.ok(
                "exec",
                json!({"read_only": true, "code": format!("{setup}\nmargin = {margin}\n{at}")}),
            );
            let id = mcp.next;
            mcp.next += 1;
            mcp.send(&json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": tool, "arguments": args}
            }));
            let sent = Instant::now();
            while !held.exists() {
                let reply = mcp.replies.try_recv();
                assert!(
                    reply.is_err() && sent.elapsed() < Duration::from_secs(60),
                    "{case}: not reached: {reply:?}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            mcp.send(&json!({
                "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}
            }));
            std::fs::write(&go, "").unwrap();

            // The next call finds the edit whole or not at all, one undo takes back
            // that edit alone (or else the change before it), and an ordinary edit
            // and its undo work afterwards.
            let mut seen = vec![state(&mut mcp)];
            let reached = std::fs::read_to_string(&held).unwrap();
            mcp.call("undo", json!({}));
            seen.push(state(&mut mcp));
            mcp.call("exec", nudge);
            seen.push(state(&mut mcp));
            mcp.call("undo", json!({}));
            seen.push(state(&mut mcp));
            // The step after the tested one ran, so the cancel came too late.
            let late = !reaches && !made.contains("E2E_B") && seen[0].contains("E2E_B");
            if late && !margins.is_empty() {
                mcp.call("session", json!({"action": "close"}));
                continue;
            }
            margins.clear();
            let x = i32::from(!first);
            let undone = if made.is_empty() { 0 } else { x };
            let expected = [
                format!("{x}:{made}"),
                format!("{undone}:"),
                format!("{}:", undone + 1),
                format!("{undone}:"),
            ];
            let expected_reached = if reaches { "interrupted" } else { "held" };
            if seen != expected || reached != expected_reached {
                wrong.push(format!(
                "{case}: {reached}, expected {expected_reached}\n  {seen:?}\n  expected {expected:?}"
            ));
            }
            mcp.call("session", json!({"action": "close"}));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} case(s) wrong\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

#[test]
#[ignore = "needs Blender installed"]
fn batch_atomic_transactions_dry_run_and_revisions() {
    let mut mcp = Mcp::start();
    let launched = mcp.ok("session", json!({"action": "launch", "headless": true}));
    for needle in [
        "headless",
        concat!("bridge ", env!("CARGO_PKG_VERSION")),
        "capabilities: batch, revisions",
        "exec policy guarded",
    ] {
        assert!(
            launched.text.contains(needle),
            "{needle}: {}",
            launched.text
        );
    }
    assert_eq!(launched.data["headless"], true, "{}", launched.data);
    assert_eq!(
        launched.data["capabilities"],
        json!(["batch", "revisions"]),
        "{}",
        launched.data
    );
    let pid = launched.data["pid"]
        .as_u64()
        .expect("pid in structured content");
    let listed = mcp.ok("session", json!({"action": "list"}));
    assert!(
        listed.text.contains(&format!("* pid {pid} |"))
            && listed.text.contains("capabilities: batch, revisions"),
        "{}",
        listed.text
    );
    assert_eq!(listed.data["active_pid"], pid, "{}", listed.data);

    let revision = |mcp: &mut Mcp| -> u64 {
        let info = mcp.ok("file", json!({}));
        let r = info.data["revision"]
            .as_u64()
            .unwrap_or_else(|| panic!("no revision in {}", info.data));
        assert!(
            info.text.contains(&format!("revision: {r}")),
            "{}",
            info.text
        );
        r
    };
    let names = |mcp: &mut Mcp| -> String {
        mcp.ok(
            "exec",
            json!({"code": "sorted(o.name for o in D.objects if o.name.startswith('E2EB_'))", "read_only": true}),
        )
        .text
    };
    let r0 = revision(&mut mcp);
    let scene = mcp.ok("scene", json!({}));
    assert!(
        scene.text.contains(&format!("revision: {r0}")),
        "{}",
        scene.text
    );

    let steps = json!([
        {"id": "a", "op": "object", "args": {"action": "create", "kind": "cube", "name": "E2EB_A", "location": [0, 0, 1]}},
        {"id": "b", "op": "object", "args": {"action": "create", "kind": "sphere", "name": "E2EB_B", "location": [3, 0, 1]}},
        {"id": "paint", "op": "material", "args": {"name": "E2EB_Mat", "base_color": [0.8, 0.2, 0.1], "objects": ["E2EB_A", "E2EB_B"]}},
        {"id": "move", "op": "object", "args": {"action": "transform", "objects": ["E2EB_B"], "location": [3, 2, 1], "rotation": [0, 0, 45]}},
        {"id": "look", "op": "scene", "args": {"name": "E2EB_*"}}
    ]);

    // A dry run checks every step and changes nothing.
    let dry = mcp.ok("batch", json!({"steps": steps, "dry_run": true}));
    assert_eq!(dry.data["dry_run"], true, "{}", dry.data);
    assert_eq!(dry.data["committed"], false, "{}", dry.data);
    assert_eq!(dry.data["revision_before"], r0, "{}", dry.data);
    assert_eq!(dry.data["revision_after"], r0, "{}", dry.data);
    let results = dry.data["results"].as_array().unwrap();
    assert_eq!(results.len(), 5);
    assert!(results.iter().all(|r| r["ok"] == true), "{}", dry.data);
    assert_eq!(results[3]["id"], "move");
    assert!(dry.text.contains("valid, reads only"), "{}", dry.text);
    assert_eq!(names(&mut mcp).trim(), "=> []");
    assert_eq!(revision(&mut mcp), r0);

    // A dry run also reports every invalid step, by index.
    let invalid = mcp.call(
        "batch",
        json!({"dry_run": true, "steps": [
            {"op": "object", "args": {"action": "explode"}},
            {"op": "scene", "args": {}},
            {"op": "render", "args": {}},
            {"op": "batch", "args": {"steps": []}},
            {"op": "exec", "args": {"code": "def broken(:"}}
        ]}),
    );
    for needle in [
        "4 of 5 step(s)",
        "[0] object: bad arguments",
        "[2] render",
        "another batch",
        "[4] exec",
    ] {
        assert!(
            invalid.error && invalid.text.contains(needle),
            "{needle}: {}",
            invalid.text
        );
    }

    // One call creates both objects, the material and the transform.
    let done = mcp.ok(
        "batch",
        json!({"steps": steps, "expected_revision": r0, "label": "E2E batch"}),
    );
    assert_eq!(done.data["committed"], true, "{}", done.data);
    assert_eq!(done.data["atomic"], true, "{}", done.data);
    let r1 = done.data["revision_after"].as_u64().unwrap();
    assert_eq!(done.data["revision_before"], r0);
    assert!(r1 > r0, "{}", done.data);
    assert_eq!(revision(&mut mcp), r1);
    let results = done.data["results"].as_array().unwrap();
    assert!(results.iter().all(|r| r["ok"] == true), "{}", done.data);
    assert!(
        results[4]["text"].as_str().unwrap().contains("E2EB_B"),
        "{}",
        done.data
    );
    for needle in ["Batch committed: 5 step(s)", "+ E2EB_A", "+ E2EB_B"] {
        assert!(done.text.contains(needle), "{needle}: {}", done.text);
    }
    let state = mcp.ok(
        "exec",
        json!({"code": "b = D.objects['E2EB_B']\n(sorted(o.name for o in D.objects if o.name.startswith('E2EB_')), [s.material.name for s in D.objects['E2EB_A'].material_slots], [s.material.name for s in b.material_slots], tuple(round(v, 3) for v in b.location), round(math.degrees(b.rotation_euler.z), 3))", "read_only": true}),
    );
    assert!(
        state.text.contains(
            "=> (['E2EB_A', 'E2EB_B'], ['E2EB_Mat'], ['E2EB_Mat'], (3.0, 2.0, 1.0), 45.0)"
        ),
        "{}",
        state.text
    );

    // ONE undo takes back the whole batch.
    let undone = mcp.ok("undo", json!({}));
    assert!(
        undone.text.contains("Undid 1")
            && undone.text.contains("- E2EB_A")
            && undone.text.contains("- E2EB_B"),
        "{}",
        undone.text
    );
    let gone = mcp.ok(
        "exec",
        json!({"code": "([o.name for o in D.objects if o.name.startswith('E2EB_')], 'E2EB_Mat' in D.materials)", "read_only": true}),
    );
    assert!(gone.text.contains("=> ([], False)"), "{}", gone.text);
    let r2 = revision(&mut mcp);
    assert!(r2 > r1, "undo is a change too: {r1} -> {r2}");

    // A stale revision is refused before anything runs.
    let stale = mcp.call(
        "batch",
        json!({"expected_revision": r1, "steps": [
            {"op": "object", "args": {"action": "create", "kind": "cube", "name": "E2EB_Conflict"}}
        ]}),
    );
    assert!(
        stale.error
            && stale
                .text
                .contains(&format!("revision conflict: expected {r1}, current {r2}")),
        "{}",
        stale.text
    );
    assert_eq!(names(&mut mcp).trim(), "=> []");
    assert_eq!(revision(&mut mcp), r2);

    // A step that fails after another one changed the scene rolls back both.
    let failed = mcp.call(
        "batch",
        json!({"steps": [
            {"id": "make", "op": "object", "args": {"action": "create", "kind": "cube", "name": "E2EB_Rollback"}},
            {"id": "break", "op": "set", "args": {"target": "object:E2EB_Missing", "values": {"location": [1, 2, 3]}}}
        ]}),
    );
    for needle in [
        "Batch step [1] set (break) of 2 failed",
        "E2EB_Missing",
        "[0] object (make): ok",
        "The whole batch was rolled back",
    ] {
        assert!(
            failed.error && failed.text.contains(needle),
            "{needle}: {}",
            failed.text
        );
    }
    assert_eq!(names(&mut mcp).trim(), "=> []");
    assert_eq!(revision(&mut mcp), r2);
    // A failing script rolls back the steps before it as well.
    let script = mcp.call(
        "batch",
        json!({"steps": [
            {"op": "object", "args": {"action": "create", "kind": "empty", "name": "E2EB_Empty"}},
            {"op": "exec", "args": {"code": "D.objects['E2EB_Empty'].location.z = 9\nraise RuntimeError('batch boom')"}}
        ]}),
    );
    assert!(
        script.error && script.text.contains("batch boom") && script.text.contains("rolled back"),
        "{}",
        script.text
    );
    assert_eq!(names(&mut mcp).trim(), "=> []");

    // Not atomic: each step stands alone and a failure does not stop the rest.
    let loose = mcp.ok(
        "batch",
        json!({"atomic": false, "steps": [
            {"op": "object", "args": {"action": "create", "kind": "cube", "name": "E2EB_Loose"}},
            {"op": "set", "args": {"target": "object:E2EB_Missing", "values": {"hide_render": true}}},
            {"op": "object", "args": {"action": "transform", "objects": ["E2EB_Loose"], "location": [0, 0, 5]}}
        ]}),
    );
    assert_eq!(loose.data["committed"], false, "{}", loose.data);
    let oks: Vec<bool> = loose.data["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["ok"].as_bool().unwrap())
        .collect();
    assert_eq!(oks, [true, false, true], "{}", loose.data);
    assert!(
        loose.text.contains("2 succeeded, 1 failed"),
        "{}",
        loose.text
    );
    assert_eq!(names(&mut mcp).trim(), "=> ['E2EB_Loose']");
    assert!(revision(&mut mcp) > r2);

    // A read-only server can validate a batch but not change the scene with one.
    let pid_arg = pid.to_string();
    let mut read_only = Mcp::start_with(&["--read-only", "--pid", &pid_arg]);
    let refused = read_only.call(
        "batch",
        json!({"steps": [{"op": "object", "args": {"action": "delete", "objects": ["E2EB_Loose"]}}]}),
    );
    assert!(
        refused.error && refused.text.contains("read-only"),
        "{}",
        refused.text
    );
    let reads = read_only.ok(
        "batch",
        json!({"steps": [{"op": "measure", "args": {"objects": ["E2EB_Loose"]}}, {"op": "file", "args": {}}]}),
    );
    assert!(reads.text.contains("only read"), "{}", reads.text);
    drop(read_only);

    mcp.ok(
        "object",
        json!({"action": "delete", "objects": ["E2EB_Loose"]}),
    );
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn object_shared_policy_curves_custom_props_and_gn_sockets() {
    fn input<'a>(listed: &'a Outcome, modifier: &str, socket: &str) -> &'a Value {
        listed.data["objects"][0]["modifiers"]
            .as_array()
            .expect("modifiers are listed")
            .iter()
            .find(|m| m["name"] == modifier)
            .and_then(|m| m["inputs"].as_array())
            .and_then(|inputs| inputs.iter().find(|i| i["name"] == socket))
            .unwrap_or_else(|| panic!("no input {socket} in {}", listed.data))
    }

    let mut mcp = Mcp::start();
    let launched = mcp.ok("session", json!({"action": "launch", "headless": true}));
    let pid = launched
        .text
        .split_once("pid ")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();

    // Shared mesh data: reject refuses, make_single_user copies first.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Shared", "location": [0, 0, 0]}),
    );
    mcp.ok(
        "object",
        json!({"action": "duplicate", "objects": ["E2E_Shared"], "linked": true,
               "name": "E2E_Twin", "location": [4, 0, 0]}),
    );
    mcp.ok(
        "object",
        json!({"action": "transform", "objects": ["E2E_Twin"], "rotation": [30, 20, 45], "scale": [2, 2, 2]}),
    );
    let refused = mcp.call(
        "object",
        json!({"action": "apply", "objects": ["E2E_Twin"], "shared_policy": "reject"}),
    );
    assert!(
        refused.error
            && refused.text.contains("shares mesh")
            && refused.text.contains("2 users")
            && refused.text.contains("E2E_Shared")
            && refused.text.contains("make_single_user"),
        "{}",
        refused.text
    );
    let bogus = mcp.call(
        "object",
        json!({"action": "apply", "objects": ["E2E_Twin"], "shared_policy": "sometimes"}),
    );
    assert!(
        bogus.error && bogus.text.contains("edit_shared"),
        "{}",
        bogus.text
    );
    let still = mcp.ok(
        "exec",
        json!({"code": "(D.objects['E2E_Twin'].data == D.objects['E2E_Shared'].data, D.objects['E2E_Twin'].data.users, tuple(round(v, 3) for v in D.objects['E2E_Twin'].scale))",
               "read_only": true}),
    );
    assert!(
        still.text.contains("(True, 2, (2.0, 2.0, 2.0))"),
        "{}",
        still.text
    );
    let applied = mcp.ok(
        "object",
        json!({"action": "apply", "objects": ["E2E_Twin"], "shared_policy": "make_single_user"}),
    );
    assert!(
        applied.text.contains("E2E_Twin now has its own mesh")
            && applied.text.contains("Applied transforms on E2E_Twin"),
        "{}",
        applied.text
    );
    let split = mcp.ok(
        "exec",
        json!({"code": "(D.objects['E2E_Twin'].data != D.objects['E2E_Shared'].data, D.objects['E2E_Shared'].data.users, tuple(round(v, 3) for v in D.objects['E2E_Twin'].scale), round(D.objects['E2E_Shared'].dimensions.x, 3), round(max(abs(v.co.z) for v in D.objects['E2E_Twin'].data.vertices), 2) > 1.5)",
               "read_only": true}),
    );
    assert!(
        split.text.contains("(True, 1, (1.0, 1.0, 1.0), 2.0, True)"),
        "{}",
        split.text
    );

    // Upright placement: X and Y tilt are dropped.
    mcp.ok(
        "object",
        json!({"action": "transform", "objects": ["E2E_Shared"], "rotation": [15, 25, 90], "yaw_only": true}),
    );
    let upright = mcp.ok(
        "exec",
        json!({"code": "tuple(round(math.degrees(r), 3) for r in D.objects['E2E_Shared'].rotation_euler)",
               "read_only": true}),
    );
    assert!(
        upright.text.contains("(0.0, 0.0, 90.0)"),
        "{}",
        upright.text
    );

    // Custom properties.
    let set = mcp.ok(
        "object",
        json!({"action": "custom_props", "objects": ["E2E_Shared", "E2E_Twin"],
               "props": {"price": 120, "tag": "oak", "size": [1.5, 2, 3]}}),
    );
    assert!(set.text.contains("price = 120"), "{}", set.text);
    let props = mcp.ok(
        "exec",
        json!({"code": "(D.objects['E2E_Shared']['price'], D.objects['E2E_Twin']['tag'], list(D.objects['E2E_Twin']['size']))",
               "read_only": true}),
    );
    assert!(
        props.text.contains("(120, 'oak', [1.5, 2.0, 3.0])"),
        "{}",
        props.text
    );
    let unset = mcp.ok(
        "object",
        json!({"action": "custom_props", "objects": ["E2E_Shared"], "unset": ["tag", "missing"]}),
    );
    assert!(
        unset.text.contains("removed tag") && unset.text.contains("not set: missing"),
        "{}",
        unset.text
    );
    let left = mcp.ok(
        "exec",
        json!({"code": "('tag' in D.objects['E2E_Shared'], 'price' in D.objects['E2E_Shared'], 'tag' in D.objects['E2E_Twin'])",
               "read_only": true}),
    );
    assert!(left.text.contains("(False, True, True)"), "{}", left.text);
    let empty = mcp.call(
        "object",
        json!({"action": "custom_props", "objects": ["E2E_Shared"]}),
    );
    assert!(empty.error, "{}", empty.text);

    // A closed, bevelled 3D curve from points.
    let curve = mcp.ok(
        "object",
        json!({"action": "create", "kind": "curve", "name": "E2E_Path", "location": [0, 6, 0],
               "options": {"points": [[0, 0, 0], [1, 0, 0.5], [1, 1, 1], [0, 1, 0.5]],
                           "spline_type": "POLY", "closed": true, "bevel_depth": 0.05,
                           "resolution_u": 6}}),
    );
    assert!(
        curve.text.contains("Created curve 'E2E_Path'")
            && curve.text.contains("4 POLY point(s), closed"),
        "{}",
        curve.text
    );
    let spline = mcp.ok(
        "exec",
        json!({"code": "c = D.objects['E2E_Path'].data\ns = c.splines[0]\n(s.type, len(s.points), s.use_cyclic_u, round(c.bevel_depth, 3), c.resolution_u, tuple(round(x, 3) for x in s.points[2].co[:3]), c.dimensions, tuple(D.objects['E2E_Path'].location))",
               "read_only": true}),
    );
    assert!(
        spline
            .text
            .contains("('POLY', 4, True, 0.05, 6, (1.0, 1.0, 1.0), '3D', (0.0, 6.0, 0.0))"),
        "{}",
        spline.text
    );
    let bezier = mcp.ok(
        "object",
        json!({"action": "create", "kind": "curve", "name": "E2E_Bez",
               "options": {"points": [[0, 0, 0], [1, 0, 1], [2, 0, 0]], "spline_type": "bezier"}}),
    );
    assert!(bezier.text.contains("3 BEZIER point(s)"), "{}", bezier.text);
    let bad_spline = mcp.call(
        "object",
        json!({"action": "create", "kind": "curve", "options": {"points": [[0, 0, 0], [1, 0, 0]], "spline_type": "ARC"}}),
    );
    assert!(
        bad_spline.error && bad_spline.text.contains("NURBS"),
        "{}",
        bad_spline.text
    );
    // Without points, curve keeps making the stock Bezier primitive.
    let stock = mcp.ok(
        "object",
        json!({"action": "create", "kind": "curve", "name": "E2E_Stock"}),
    );
    assert!(stock.text.contains("Created curve"), "{}", stock.text);

    // An upright collection instance.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_KitPart", "collection": "E2E_Kit"}),
    );
    let instance = mcp.ok(
        "object",
        json!({"action": "create", "kind": "instance", "name": "E2E_KitCopy",
               "options": {"collection": "E2E_Kit"}, "location": [8, 0, 0],
               "rotation": [10, 5, 30], "yaw_only": true}),
    );
    assert!(
        instance.text.contains("instancing collection 'E2E_Kit'"),
        "{}",
        instance.text
    );
    let inst = mcp.ok(
        "exec",
        json!({"code": "o = D.objects['E2E_KitCopy']\n(o.type, o.instance_type, o.instance_collection.name, tuple(round(math.degrees(r), 3) for r in o.rotation_euler), o.name in C.scene.objects)",
               "read_only": true}),
    );
    assert!(
        inst.text
            .contains("('EMPTY', 'COLLECTION', 'E2E_Kit', (0.0, 0.0, 30.0), True)"),
        "{}",
        inst.text
    );
    let no_source = mcp.call("object", json!({"action": "create", "kind": "instance"}));
    assert!(
        no_source.error && no_source.text.contains("E2E_Kit"),
        "{}",
        no_source.text
    );

    // Geometry Nodes inputs by socket name and by identifier.
    mcp.ok(
        "exec",
        json!({"code": "ng = D.node_groups.new('E2E_Scatter', 'GeometryNodeTree')\nng.interface.new_socket('Geometry', in_out='INPUT', socket_type='NodeSocketGeometry')\nng.interface.new_socket('Geometry', in_out='OUTPUT', socket_type='NodeSocketGeometry')\nng.interface.new_socket('Radius', in_out='INPUT', socket_type='NodeSocketFloat')\nng.interface.new_socket('Count', in_out='INPUT', socket_type='NodeSocketInt')\ngi = ng.nodes.new('NodeGroupInput')\ngo = ng.nodes.new('NodeGroupOutput')\nline = ng.nodes.new('GeometryNodeMeshLine')\nico = ng.nodes.new('GeometryNodeMeshIcoSphere')\ninst = ng.nodes.new('GeometryNodeInstanceOnPoints')\nng.links.new(gi.outputs['Count'], line.inputs['Count'])\nng.links.new(gi.outputs['Radius'], ico.inputs['Radius'])\nng.links.new(line.outputs['Mesh'], inst.inputs['Points'])\nng.links.new(ico.outputs['Mesh'], inst.inputs['Instance'])\nng.links.new(inst.outputs['Instances'], go.inputs['Geometry'])\nng.name"}),
    );
    let added = mcp.ok(
        "modifier",
        json!({"action": "add", "objects": ["E2E_Twin"], "type": "NODES", "name": "Scatter",
               "props": {"node_group": "E2E_Scatter", "Radius": 1.25, "count": 5}}),
    );
    assert!(
        added.text.contains("Radius (Socket_") && added.text.contains("= 1.25"),
        "{}",
        added.text
    );
    let listed = mcp.ok(
        "modifier",
        json!({"action": "list", "objects": ["E2E_Twin"]}),
    );
    let radius = input(&listed, "Scatter", "Radius");
    assert_eq!(radius["value"], json!(1.25), "{}", listed.text);
    assert_eq!(radius["type"], "Float");
    let count = input(&listed, "Scatter", "Count");
    assert_eq!(count["value"], json!(5), "{}", listed.text);
    let count_id = count["identifier"].as_str().unwrap().to_string();
    assert!(count_id.starts_with("Socket_"), "{count_id}");
    assert_eq!(listed.data["objects"][0]["instances"], json!(5));
    assert_eq!(
        listed.data["objects"][0]["modifiers"][0]["node_group"],
        "E2E_Scatter"
    );
    assert!(
        listed.text.contains("Radius [Socket_") && listed.text.contains("5 evaluated instance(s)"),
        "{}",
        listed.text
    );

    mcp.ok(
        "modifier",
        json!({"action": "set", "objects": ["E2E_Twin"], "name": "Scatter",
               "props": {"Radius": 2.5, count_id.clone(): 7}, "render": false}),
    );
    let listed = mcp.ok(
        "modifier",
        json!({"action": "list", "objects": ["E2E_Twin"]}),
    );
    assert_eq!(input(&listed, "Scatter", "Radius")["value"], json!(2.5));
    assert_eq!(input(&listed, "Scatter", "Count")["value"], json!(7));
    assert_eq!(listed.data["objects"][0]["instances"], json!(7));
    let scatter = &listed.data["objects"][0]["modifiers"][0];
    assert_eq!(scatter["show_render"], false, "{}", listed.data);
    assert_eq!(scatter["show_viewport"], true, "{}", listed.data);
    mcp.ok(
        "modifier",
        json!({"action": "set", "objects": ["E2E_Twin"], "name": "Scatter", "viewport": false}),
    );
    let evaluated = mcp.ok(
        "exec",
        json!({"code": "m = D.objects['E2E_Twin'].modifiers['Scatter']\n(m.show_viewport, m.show_render)",
               "read_only": true}),
    );
    assert!(
        evaluated.text.contains("(False, False)"),
        "{}",
        evaluated.text
    );
    let wrong = mcp.call(
        "modifier",
        json!({"action": "set", "objects": ["E2E_Twin"], "name": "Scatter", "props": {"Density": 3}}),
    );
    assert!(
        wrong.error && wrong.text.contains("Radius (Socket_") && wrong.text.contains("Count"),
        "{}",
        wrong.text
    );
    let nothing = mcp.call(
        "modifier",
        json!({"action": "set", "objects": ["E2E_Twin"], "name": "Scatter"}),
    );
    assert!(nothing.error, "{}", nothing.text);
    // Every object with modifiers when none are named.
    let all = mcp.ok("modifier", json!({"action": "list"}));
    assert!(all.text.contains("E2E_Twin: 1 modifier(s)"), "{}", all.text);

    // list is read-only: a read-only server may call it.
    let mut read_only = Mcp::start_with(&["--read-only", "--pid", &pid]);
    let seen = read_only.ok(
        "modifier",
        json!({"action": "list", "objects": ["E2E_Twin"]}),
    );
    assert!(seen.text.contains("Scatter (NODES)"), "{}", seen.text);
    let denied = read_only.call(
        "modifier",
        json!({"action": "set", "objects": ["E2E_Twin"], "name": "Scatter", "viewport": true}),
    );
    assert!(
        denied.error && denied.text.contains("read-only"),
        "{}",
        denied.text
    );
    drop(read_only);

    mcp.ok("session", json!({"action": "close"}));
}

/// Runs look and returns its reply and its first picture.
fn look_picture(mcp: &mut Mcp, args: Value) -> (Value, image::RgbImage) {
    use base64::Engine;

    let reply = mcp.request(
        "tools/call",
        json!({"name": "look", "arguments": args, "_meta": {}}),
    );
    let result = reply["result"].clone();
    assert!(
        !result["isError"].as_bool().unwrap_or(false),
        "look failed: {result}"
    );
    let content = result["content"].as_array().cloned().unwrap_or_default();
    let image = content
        .iter()
        .find(|c| c["type"] == "image")
        .expect("look returns a picture");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(image["data"].as_str().unwrap())
        .unwrap();
    (result, image::load_from_memory(&bytes).unwrap().to_rgb8())
}

fn reply_text(result: &Value) -> String {
    result["content"]
        .as_array()
        .map(|c| {
            c.iter()
                .filter_map(|c| c["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// The middle pixel, wide enough to compare multiples of a channel.
fn centre_pixel(img: &image::RgbImage) -> [u32; 3] {
    img.get_pixel(img.width() / 2, img.height() / 2)
        .0
        .map(u32::from)
}

/// Pixels where one channel clearly dominates: [red, green, blue].
fn dominant_pixels(img: &image::RgbImage) -> [usize; 3] {
    let mut n = [0; 3];
    for p in img.pixels() {
        let c = p.0.map(u32::from);
        for i in 0..3 {
            let (a, b) = (c[(i + 1) % 3], c[(i + 2) % 3]);
            if c[i] > 90 && c[i] > 2 * a && c[i] > 2 * b {
                n[i] += 1;
            }
        }
    }
    n
}

#[test]
#[ignore = "needs Blender installed"]
fn look_pose_and_camera_isolate_hide_unrelated_objects() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    // A red subject at the origin, a blue box in front of it and a green box
    // beside it, seen from 10 m along +Y by the scene camera and by a pose.
    mcp.ok(
        "exec",
        json!({"code": ([
            "def mat(name, rgba):",
            "    m = D.materials.new(name)",
            "    m.use_nodes = True",
            "    m.node_tree.nodes['Principled BSDF'].inputs['Base Color'].default_value = rgba",
            "    return m",
            "D.objects['Cube'].material_slots[0].material = mat('IsoRed', (0.8, 0.02, 0.02, 1))",
            "boxes = (('IsoFront', (0, -3, 0), (0.02, 0.02, 0.8, 1)),",
            "         ('IsoSide', (2.5, 0, 0), (0.02, 0.8, 0.02, 1)))",
            "for name, loc, rgba in boxes:",
            "    me = D.meshes.new(name)",
            "    v = [(x, y, z) for x in (-0.5, 0.5) for y in (-0.5, 0.5) for z in (-0.5, 0.5)]",
            "    f = [(0, 1, 3, 2), (4, 6, 7, 5), (0, 4, 5, 1), (2, 3, 7, 6), (0, 2, 6, 4), (1, 5, 7, 3)]",
            "    me.from_pydata(v, [], f)",
            "    me.materials.append(mat(name + 'Mat', rgba))",
            "    o = D.objects.new(name, me)",
            "    o.location = loc",
            "    C.scene.collection.objects.link(o)",
            "cam = D.objects['Camera']",
            "cam.location = (0, -10, 0)",
            "cam.rotation_euler = (1.5707963, 0, 0)",
            "cam.data.lens = 50",
        ].join("\n"))}),
    );
    // Yellow boxes in view that were hidden before look: isolation must
    // leave their flags exactly as they were.
    mcp.ok(
        "exec",
        json!({"code": ([
            "for i, (name, render, viewport) in enumerate((('PreHidRender', True, False),",
            "        ('PreHidBoth', True, True), ('PreHidViewport', False, True))):",
            "    o = D.objects['IsoSide'].copy()",
            "    o.name = name",
            "    o.location = (-2.5, 0, 1.2 * (i - 1))",
            "    m = D.materials.new(name + 'Mat')",
            "    m.use_nodes = True",
            "    m.node_tree.nodes['Principled BSDF'].inputs['Base Color'].default_value = (0.8, 0.8, 0.02, 1)",
            "    o.data = o.data.copy()",
            "    o.data.materials[0] = m",
            "    C.scene.collection.objects.link(o)",
            "    o.hide_render = render",
            "    o.hide_viewport = viewport",
        ].join("\n"))}),
    );
    let flags = json!({"read_only": true, "code": ([
        "names = ('Cube', 'IsoFront', 'IsoSide', 'PreHidRender', 'PreHidBoth', 'PreHidViewport')",
        "[(n, D.objects[n].hide_render, D.objects[n].hide_viewport) for n in names]",
    ].join("\n"))});
    let before = mcp.ok("exec", flags.clone()).text;
    for expected in [
        "('IsoFront', False, False)",
        "('PreHidRender', True, False)",
        "('PreHidBoth', True, True)",
        "('PreHidViewport', False, True)",
    ] {
        assert!(before.contains(expected), "{before}");
    }

    let pose = json!({"eye": [0, -10, 0], "target": [0, 0, 0], "lens": 50});
    for view in ["camera", "pose"] {
        let mut args = json!({"view": view, "shading": "solid", "size": 160});
        if view == "pose" {
            args["pose"] = pose.clone();
        }
        // engine: without isolate the front box hides the subject's centre
        // and the side box is in the picture.
        let (_, plain) = look_picture(&mut mcp, args.clone());
        let [_, green, blue] = dominant_pixels(&plain);
        let [r, g, b] = centre_pixel(&plain);
        assert!(
            b > 90 && b > 2 * r && b > 2 * g,
            "{view}: the blue box covers the centre without isolate, got {:?}",
            [r, g, b]
        );
        assert!(
            green > 50 && blue > 50,
            "{view}: control {green} green, {blue} blue"
        );

        args["isolate"] = json!(true);
        args["targets"] = json!(["Cube"]);
        let (reply, alone) = look_picture(&mut mcp, args.clone());
        let [red, green, blue] = dominant_pixels(&alone);
        let [r, g, b] = centre_pixel(&alone);
        assert!(
            r > 90 && r > 2 * g && r > 2 * b,
            "{view}: isolate shows the red subject at the centre, got {:?}: {}",
            [r, g, b],
            reply_text(&reply)
        );
        assert!(
            green == 0 && blue == 0 && red > 200,
            "{view}: isolate leaves only the subject: {red} red, {green} green, {blue} blue pixels"
        );
        assert_eq!(
            mcp.ok("exec", flags.clone()).text,
            before,
            "{view}: look restores every object's visibility"
        );

        // A failure after the objects were hidden still shows them again.
        args["overlay"] = json!("no_such_overlay_photo.png");
        let failed = mcp.call("look", args);
        assert!(
            failed.error && failed.text.contains("overlay file not found"),
            "{view}: {}",
            failed.text
        );
        assert_eq!(
            mcp.ok("exec", flags.clone()).text,
            before,
            "{view}: a failed look restores visibility"
        );
    }
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn look_material_names_the_active_image_it_shows_instead_of_base_color() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    // The startup cube's Base Color is set on the node only (unlinked).
    mcp.ok(
        "exec",
        json!({"code": "D.objects['Cube'].material_slots[0].material.node_tree.nodes['Principled BSDF'].inputs['Base Color'].default_value = (0.8, 0.02, 0.02, 1)"}),
    );
    let material = json!({"view": "camera", "shading": "material", "size": 128});
    let centre = centre_pixel;
    let previews = |reply: &Value| reply["structuredContent"]["material_preview"].clone();

    // Control: no image node, so the unlinked Base Color shows (#36).
    let (reply, img) = look_picture(&mut mcp, material.clone());
    let [r, g, b] = centre(&img);
    assert!(
        r > 60 && r > 3 * g && r > 3 * b,
        "the unlinked red Base Color shows, got {:?}",
        [r, g, b]
    );
    assert!(previews(&reply).is_null(), "{reply}");
    assert!(!reply_text(&reply).contains("Image Texture"), "{reply}");

    // A real bake leaves its image node active in the material.
    mcp.ok(
        "bake",
        json!({"object": "Cube", "kind": "normal", "size": 32, "samples": 1, "image": "BakedNormal", "preview_size": 0}),
    );
    let (reply, baked) = look_picture(&mut mcp, material.clone());
    let text = reply_text(&reply);
    let [r, g, b] = centre(&baked);
    // engine: Workbench draws the baked normal map (blue-violet), not the
    // red Base Color the shader uses.
    assert!(
        b > r + 15 && b > g + 15 && r < 120,
        "the bake image shows, not the red Base Color, got {:?}",
        [r, g, b]
    );
    assert!(
        text.contains("active Image Texture")
            && text.contains("Material shows image 'BakedNormal' (Base Color: unlinked colour)"),
        "look names the image it shows instead of the Base Color: {text}"
    );
    assert_eq!(
        previews(&reply),
        json!([{"material": "Material", "shows": "image", "image": "BakedNormal", "base_color": "colour"}]),
        "{reply}"
    );

    // Control: the Base Color is wired to the image the preview shows.
    let wire = |node: &str| {
        format!(
            "t = D.materials['Material'].node_tree\nt.links.new(t.nodes['{node}'].outputs['Color'], t.nodes['Principled BSDF'].inputs['Base Color'])"
        )
    };
    mcp.ok("exec", json!({"code": wire("Bake BakedNormal")}));
    let (reply, wired) = look_picture(&mut mcp, material.clone());
    // engine: the same picture as before wiring: the bake image was drawn.
    assert_eq!(
        (wired.width(), wired.height()),
        (baked.width(), baked.height())
    );
    let diff = wired
        .pixels()
        .zip(baked.pixels())
        .map(|(x, y)| {
            (0..3)
                .map(|i| u64::from(x.0[i].abs_diff(y.0[i])))
                .sum::<u64>()
        })
        .sum::<u64>() as f64
        / (3 * wired.width() * wired.height()) as f64;
    assert!(
        diff < 2.0,
        "wiring the bake image changes nothing drawn: mean difference {diff}"
    );
    assert!(previews(&reply).is_null(), "{reply}");
    assert!(!reply_text(&reply).contains("Image Texture"), "{reply}");

    // Base Color wired to another image: the preview still shows the bake.
    mcp.ok(
        "exec",
        json!({"code": ([
            "img = D.images.new('GreenAlbedo', 8, 8)",
            "img.pixels = [0.02, 0.8, 0.02, 1.0] * 64",
            "n = D.materials['Material'].node_tree.nodes.new('ShaderNodeTexImage')",
            "n.name = 'Albedo'",
            "n.image = img",
        ].join("\n"))}),
    );
    mcp.ok("exec", json!({"code": wire("Albedo")}));
    let (reply, img) = look_picture(&mut mcp, material.clone());
    let [r, g, b] = centre(&img);
    assert!(
        b > g + 15 && b > r + 15,
        "the bake image, not the green Base Color image, got {:?}",
        [r, g, b]
    );
    assert!(
        reply_text(&reply)
            .contains("Material shows image 'BakedNormal' (Base Color: image 'GreenAlbedo')"),
        "{reply}"
    );

    // A procedural texture node made active: no image is drawn, so the
    // preview falls back to the viewport colour (default grey here).
    mcp.ok(
        "exec",
        json!({"code": "t = D.materials['Material'].node_tree\nn = t.nodes.new('ShaderNodeTexNoise')\nt.nodes.active = n"}),
    );
    let (reply, img) = look_picture(&mut mcp, material.clone());
    let [r, g, b] = centre(&img);
    assert!(
        r.abs_diff(g) < 25 && g.abs_diff(b) < 25 && r > 60,
        "the grey viewport colour shows, got {:?}",
        [r, g, b]
    );
    let text = reply_text(&reply);
    assert!(
        text.contains("Shown in their viewport colour (their Base Color image is not the active Image Texture node): Material"),
        "{text}"
    );
    assert_eq!(
        previews(&reply),
        json!([{"material": "Material", "shows": "viewport_colour", "base_color": "image", "base_image": "GreenAlbedo"}]),
        "{reply}"
    );

    // Two nodes marked for display and neither active: which one Blender
    // draws depends on internal node order, so look does not guess.
    mcp.ok(
        "exec",
        json!({"code": "t = D.materials['Material'].node_tree\nt.nodes.active = t.nodes['Principled BSDF']\nt.nodes['Albedo'].show_texture = True\nt.nodes['Bake BakedNormal'].show_texture = True\nt.nodes['Noise Texture'].show_texture = False"}),
    );
    let (reply, _) = look_picture(&mut mcp, material.clone());
    assert!(
        reply_text(&reply).contains("could not tell which image, if any, it shows: Material"),
        "{reply}"
    );
    assert_eq!(
        previews(&reply),
        json!([{"material": "Material", "shows": "unknown", "base_color": "image", "base_image": "GreenAlbedo", "reason": "node_order"}]),
        "{reply}"
    );

    // Two marked, one of them active: that one draws.
    mcp.ok(
        "exec",
        json!({"code": "t = D.materials['Material'].node_tree\nt.nodes.active = t.nodes['Bake BakedNormal']\nt.nodes['Albedo'].show_texture = True"}),
    );
    let (reply, img) = look_picture(&mut mcp, material.clone());
    let [r, g, b] = centre(&img);
    assert!(
        b > g + 15 && b > r + 15,
        "the active bake image, got {:?}",
        [r, g, b]
    );
    assert!(
        reply_text(&reply)
            .contains("Material shows image 'BakedNormal' (Base Color: image 'GreenAlbedo')"),
        "{reply}"
    );

    // Isolated views leave out the materials of the objects they hide.
    mcp.ok(
        "exec",
        json!({"code": ([
            "t = D.materials['Material'].node_tree",
            "t.nodes.active = t.nodes['Albedo']",
            "m = D.materials.new('HiddenMix')",
            "m.use_nodes = True",
            "r = m.node_tree.nodes.new('ShaderNodeRGB')",
            "m.node_tree.links.new(r.outputs[0], m.node_tree.nodes['Principled BSDF'].inputs['Base Color'])",
            "me = D.meshes.new('Hidden')",
            "me.from_pydata([(3, 0, 0), (4, 0, 0), (3, 1, 0)], [], [(0, 1, 2)])",
            "me.materials.append(m)",
            "C.scene.collection.objects.link(D.objects.new('Hidden', me))",
        ].join("\n"))}),
    );
    let plain = mcp.ok(
        "look",
        json!({"view": "camera", "shading": "material", "size": 64}),
    );
    assert!(plain.text.contains("HiddenMix"), "control: {}", plain.text);
    for args in [
        json!({"view": "camera"}),
        json!({"view": "pose", "pose": {"eye": [7, -7, 5], "target": [0, 0, 0]}}),
        json!({"view": "angles", "angles": ["front"]}),
    ] {
        let mut args = args;
        args["shading"] = json!("material");
        args["size"] = json!(64);
        args["isolate"] = json!(true);
        args["targets"] = json!(["Cube"]);
        let o = mcp.ok("look", args.clone());
        assert!(!o.text.contains("HiddenMix"), "{args}: {}", o.text);
    }

    // Which node is drawn follows Blender's own pick (node_get_active):
    // each case below is checked against the picture.
    let step = |mcp: &mut Mcp, code: &[&str], colour: usize, shown: Option<&str>| {
        mcp.ok("exec", json!({"code": code.join("\n")}));
        let (reply, img) = look_picture(mcp, material.clone());
        let c = centre(&img);
        let (a, b) = (c[(colour + 1) % 3], c[(colour + 2) % 3]);
        assert!(
            c[colour] > a + 15 && c[colour] > b + 15,
            "{code:?}: channel {colour} dominates, got {c:?}"
        );
        let text = reply_text(&reply);
        match shown {
            Some(image) => assert!(
                text.contains(&format!(
                    "Material shows image '{image}' (Base Color: image 'GreenAlbedo')"
                )),
                "{code:?}: {text}"
            ),
            None => assert!(
                !text.contains("Image Texture") && !text.contains("could not tell"),
                "{code:?}: {text}"
            ),
        }
    };
    // No node marked: the first texture node draws; a Texture Coordinate
    // node is not one.
    step(
        &mut mcp,
        &[
            "t = D.materials['Material'].node_tree",
            "t.nodes.remove(t.nodes['Bake BakedNormal'])",
            "t.nodes.remove(t.nodes['Noise Texture'])",
            "t.nodes.new('ShaderNodeTexCoord')",
            "for n in t.nodes: n.show_texture = False",
            "t.nodes.active = t.nodes['Principled BSDF']",
        ],
        1,
        None,
    );
    // An active group node: its own active image wins over a marked node
    // outside it.
    step(
        &mut mcp,
        &[
            "g = D.node_groups.new('ImageGroup', 'ShaderNodeTree')",
            "g.interface.new_socket('Color', in_out='OUTPUT', socket_type='NodeSocketColor')",
            "img = D.images.new('GroupBlue', 8, 8)",
            "img.pixels = [0.02, 0.02, 0.8, 1.0] * 64",
            "i = g.nodes.new('ShaderNodeTexImage')",
            "i.image = img",
            "o = g.nodes.new('NodeGroupOutput')",
            "g.links.new(i.outputs[0], o.inputs[0])",
            "g.nodes.active = i",
            "t = D.materials['Material'].node_tree",
            "gn = t.nodes.new('ShaderNodeGroup')",
            "gn.name = 'Group'",
            "gn.node_tree = g",
            "t.nodes.active = t.nodes['Albedo']",
            "t.nodes.active = gn",
        ],
        2,
        Some("GroupBlue"),
    );
    // A marked image inside an inactive group wins over an unmarked one.
    step(
        &mut mcp,
        &[
            "t = D.materials['Material'].node_tree",
            "t.nodes.active = t.nodes['Principled BSDF']",
            "t.nodes['Albedo'].show_texture = False",
        ],
        2,
        Some("GroupBlue"),
    );
    // A marked image outside the group wins over it.
    step(
        &mut mcp,
        &["D.materials['Material'].node_tree.nodes['Albedo'].show_texture = True"],
        1,
        None,
    );
    // An unmarked image inside the group loses to an unmarked one outside.
    step(
        &mut mcp,
        &[
            "D.materials['Material'].node_tree.nodes['Albedo'].show_texture = False",
            "D.node_groups['ImageGroup'].nodes['Image Texture'].show_texture = False",
        ],
        1,
        None,
    );
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn look_material_preview_names_an_empty_base_color_image() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let material = json!({"view": "camera", "shading": "material", "size": 96});
    let centre = centre_pixel;
    let previews = |reply: &Value| reply["structuredContent"]["material_preview"].clone();
    // Base Color wired to an Image Texture node that is active but has no
    // image: the viewport colour shows, and look says why.
    mcp.ok(
        "exec",
        json!({"code": ([
            "t = D.materials['Material'].node_tree",
            "n = t.nodes.new('ShaderNodeTexImage')",
            "n.name = 'Empty'",
            "t.links.new(n.outputs['Color'], t.nodes['Principled BSDF'].inputs['Base Color'])",
            "t.nodes.active = n",
            "assert n.show_texture and n.image is None",
        ].join("\n"))}),
    );
    let (reply, img) = look_picture(&mut mcp, material.clone());
    let [r, g, b] = centre(&img);
    assert!(
        r.abs_diff(g) < 25 && g.abs_diff(b) < 25 && r > 60,
        "engine: the grey viewport colour shows, got {:?}",
        [r, g, b]
    );
    let text = reply_text(&reply);
    assert!(
        text.contains(
            "Shown in their viewport colour (their Base Color Image Texture node has no image): Material."
        ) && !text.contains("is not the active"),
        "{text}"
    );
    assert_eq!(
        previews(&reply),
        json!([{"material": "Material", "shows": "viewport_colour", "base_color": "empty_image"}]),
        "{reply}"
    );
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn look_material_preview_reads_shared_groups_once_and_says_when_it_cannot_tell() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok(
        "exec",
        json!({"code": "D.materials['Material'].node_tree.nodes['Principled BSDF'].inputs['Base Color'].default_value = (0.8, 0.02, 0.02, 1)"}),
    );
    let material = json!({"view": "camera", "shading": "material", "size": 96});
    let centre = centre_pixel;
    let previews = |reply: &Value| reply["structuredContent"]["material_preview"].clone();
    let blue = |c: [u32; 3]| c[2] > 60 && c[2] > c[0] + 40 && c[2] > c[1] + 40;
    let red = |c: [u32; 3]| c[0] > 60 && c[0] > 3 * c[1] && c[0] > 3 * c[2];

    // An image node marked for display at the bottom of nested groups,
    // `fan` group nodes per level all using the level below.
    let nest = |depth: usize, fan: usize| {
        json!({"code": ([
            "for g in list(D.node_groups): D.node_groups.remove(g)",
            "img = D.images.get('DeepBlue') or D.images.new('DeepBlue', 8, 8)",
            "img.pixels = [0.02, 0.02, 0.8, 1.0] * 64",
            "g = D.node_groups.new('Level0', 'ShaderNodeTree')",
            "i = g.nodes.new('ShaderNodeTexImage')",
            "i.image = img",
            "g.nodes.active = i",
            "for k in range(1, DEPTH + 1):",
            "    h = D.node_groups.new('Level%d' % k, 'ShaderNodeTree')",
            "    for _ in range(FAN):",
            "        h.nodes.new('ShaderNodeGroup').node_tree = g",
            "    assert h.nodes.active is None",
            "    g = h",
            "t = D.materials['Material'].node_tree",
            "old = t.nodes.get('Deep')",
            "if old: t.nodes.remove(old)",
            "n = t.nodes.new('ShaderNodeGroup')",
            "n.name = 'Deep'",
            "n.node_tree = g",
            "t.nodes.active = t.nodes['Principled BSDF']",
            "len(D.node_groups)",
        ]
        .join("\n")
        .replace("DEPTH", &depth.to_string())
        .replace("FAN", &fan.to_string()))})
    };
    let deep_blue = "Material shows image 'DeepBlue' (Base Color: unlinked colour)";

    // 40 levels: deeper than any fixed cut-off of a few dozen, and Blender
    // still draws the image.
    mcp.ok("exec", nest(40, 1));
    let (reply, img) = look_picture(&mut mcp, material.clone());
    assert!(
        blue(centre(&img)),
        "engine: the deep image shows, got {:?}",
        centre(&img)
    );
    assert!(reply_text(&reply).contains(deep_blue), "{reply}");

    // Two group nodes per level over 20 levels: 2^20 paths through 21
    // distinct groups. Each group is read once, so the answer stays exact
    // within the limit of 1024 group reads (a walk of every path would
    // exceed it). Deeper fan-outs are not built: Blender's own node tree
    // updates take twice as long per level.
    let made = mcp.ok("exec", nest(20, 2)).text;
    assert!(made.contains("21"), "{made}");
    let (reply, img) = look_picture(&mut mcp, material.clone());
    assert!(
        blue(centre(&img)),
        "engine: the deep image shows, got {:?}",
        centre(&img)
    );
    assert!(reply_text(&reply).contains(deep_blue), "{reply}");
    assert_eq!(
        previews(&reply),
        json!([{"material": "Material", "shows": "image", "image": "DeepBlue", "base_color": "colour"}]),
        "{reply}"
    );

    let too_complex = "Too complex to tell which image node, if any, material shading draws (node groups \
                       nested over 100 deep, or over 64 possible outcomes): Material.";
    let unknown = json!([{"material": "Material", "shows": "unknown", "base_color": "colour", "reason": "too_complex"}]);
    // Past the nesting limit look says it cannot tell instead of guessing,
    // although Blender draws the image.
    mcp.ok("exec", nest(110, 1));
    let (reply, img) = look_picture(&mut mcp, material.clone());
    assert!(
        blue(centre(&img)),
        "engine: the deep image shows, got {:?}",
        centre(&img)
    );
    assert!(reply_text(&reply).contains(too_complex), "{reply}");
    assert!(!reply_text(&reply).contains("DeepBlue"), "{reply}");
    assert_eq!(previews(&reply), unknown, "{reply}");

    // Past the request's limit on distinct groups: unknown, said as such,
    // here where Blender finds no image and draws the Base Color.
    mcp.ok(
        "exec",
        json!({"code": ([
            "for g in list(D.node_groups): D.node_groups.remove(g)",
            "t = D.materials['Material'].node_tree",
            "for k in range(1100):",
            "    t.nodes.new('ShaderNodeGroup').node_tree = D.node_groups.new('Wide%d' % k, 'ShaderNodeTree')",
            "t.nodes.active = t.nodes['Principled BSDF']",
        ].join("\n"))}),
    );
    let (reply, img) = look_picture(&mut mcp, material.clone());
    assert!(
        red(centre(&img)),
        "engine: the red Base Color shows, got {:?}",
        centre(&img)
    );
    assert!(
        reply_text(&reply).contains(
            "Not checked which image node, if any, material shading draws: this look already read its \
             limit of 1024 node groups: Material."
        ),
        "{reply}"
    );
    assert_eq!(
        previews(&reply),
        json!([{"material": "Material", "shows": "unknown", "base_color": "colour", "reason": "group_budget"}]),
        "{reply}"
    );

    // More candidate images than the outcome limit: unknown as well.
    mcp.ok(
        "exec",
        json!({"code": ([
            "t = D.materials['Material'].node_tree",
            "for n in [n for n in t.nodes if n.type == 'GROUP']: t.nodes.remove(n)",
            "for k in range(70):",
            "    i = t.nodes.new('ShaderNodeTexImage')",
            "    i.image = D.images.new('Many%d' % k, 1, 1)",
            "t.nodes.active = t.nodes['Principled BSDF']",
        ].join("\n"))}),
    );
    let (reply, _) = look_picture(&mut mcp, material.clone());
    assert!(reply_text(&reply).contains(too_complex), "{reply}");
    assert_eq!(previews(&reply), unknown, "{reply}");
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn look_material_preview_limits_of_one_material_do_not_spill_onto_the_next() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let material = json!({"view": "camera", "shading": "material", "size": 96});
    let centre = centre_pixel;
    let previews = |reply: &Value| reply["structuredContent"]["material_preview"].clone();
    let blue = |c: [u32; 3]| c[2] > 60 && c[2] > c[0] + 40 && c[2] > c[1] + 40;
    // A group 'Shared' holding a group whose active image is blue. 'Deep'
    // reaches Shared through 99 more levels (the image sits 101 deep), the
    // cube's 'Material' reaches it directly (2 deep). Deep is read first.
    let order = mcp
        .ok(
            "exec",
            json!({"code": ([
                "D.materials['Material'].node_tree.nodes['Principled BSDF'].inputs['Base Color'].default_value = (0.8, 0.02, 0.02, 1)",
                "img = D.images.new('LeafBlue', 8, 8)",
                "img.pixels = [0.02, 0.02, 0.8, 1.0] * 64",
                "leaf = D.node_groups.new('Leaf', 'ShaderNodeTree')",
                "i = leaf.nodes.new('ShaderNodeTexImage')",
                "i.image = img",
                "leaf.nodes.active = i",
                "g = D.node_groups.new('Shared', 'ShaderNodeTree')",
                "g.nodes.new('ShaderNodeGroup').node_tree = leaf",
                "shared = g",
                "for k in range(1, 100):",
                "    h = D.node_groups.new('D%d' % k, 'ShaderNodeTree')",
                "    h.nodes.new('ShaderNodeGroup').node_tree = g",
                "    g = h",
                "deep = D.materials.new('Deep')",
                "deep.use_nodes = True",
                "n = deep.node_tree.nodes.new('ShaderNodeGroup')",
                "n.name = 'Chain'",
                "n.node_tree = g",
                "deep.node_tree.nodes.active = deep.node_tree.nodes['Principled BSDF']",
                "me = D.meshes.new('DeepMesh')",
                "me.from_pydata([(30, 0, 0), (31, 0, 0), (30, 1, 0)], [], [(0, 1, 2)])",
                "me.materials.append(deep)",
                "C.scene.collection.objects.link(D.objects.new('DeepObj', me))",
                "cube = D.objects['Cube']",
                "for c in list(cube.users_collection): c.objects.unlink(cube)",
                "C.scene.collection.objects.link(cube)",
                "t = D.materials['Material'].node_tree",
                "s = t.nodes.new('ShaderNodeGroup')",
                "s.name = 'Shared'",
                "s.node_tree = shared",
                "t.nodes.active = t.nodes['Principled BSDF']",
                "[o.name for o in C.scene.objects if o.type == 'MESH']",
            ].join("\n"))}),
        )
        .text;
    assert!(
        order.contains("['DeepObj', 'Cube']"),
        "Deep is read first: {order}"
    );
    let (reply, img) = look_picture(&mut mcp, material.clone());
    assert!(
        blue(centre(&img)),
        "engine: the cube shows the blue image, got {:?}",
        centre(&img)
    );
    assert!(
        reply_text(&reply)
            .contains("Material shows image 'LeafBlue' (Base Color: unlinked colour)"),
        "{reply}"
    );
    assert_eq!(
        previews(&reply),
        json!([
            {"material": "Deep", "shows": "unknown", "base_color": "colour", "reason": "too_complex"},
            {"material": "Material", "shows": "image", "image": "LeafBlue", "base_color": "colour"},
        ]),
        "{reply}"
    );

    // The same answer when the shallow material is read first.
    let order = mcp
        .ok(
            "exec",
            json!({"code": ([
                "o = D.objects['DeepObj']",
                "C.scene.collection.objects.unlink(o)",
                "C.scene.collection.objects.link(o)",
                "[o.name for o in C.scene.objects if o.type == 'MESH']",
            ].join("\n"))}),
        )
        .text;
    assert!(order.contains("['Cube', 'DeepObj']"), "{order}");
    let (reply, _) = look_picture(&mut mcp, material.clone());
    assert_eq!(
        previews(&reply),
        json!([
            {"material": "Material", "shows": "image", "image": "LeafBlue", "base_color": "colour"},
            {"material": "Deep", "shows": "unknown", "base_color": "colour", "reason": "too_complex"},
        ]),
        "{reply}"
    );
    mcp.ok(
        "exec",
        json!({"code": ([
            "o = D.objects['Cube']",
            "C.scene.collection.objects.unlink(o)",
            "C.scene.collection.objects.link(o)",
        ].join("\n"))}),
    );

    // Deep now uses up the group budget; the cube's direct active image is
    // still named.
    mcp.ok(
        "exec",
        json!({"code": ([
            "t = D.materials['Deep'].node_tree",
            "t.nodes.remove(t.nodes['Chain'])",
            "for k in range(1100):",
            "    t.nodes.new('ShaderNodeGroup').node_tree = D.node_groups.new('Wide%d' % k, 'ShaderNodeTree')",
            "t.nodes.active = t.nodes['Principled BSDF']",
            "img = D.images.new('Direct', 8, 8)",
            "img.pixels = [0.02, 0.02, 0.8, 1.0] * 64",
            "t = D.materials['Material'].node_tree",
            "t.nodes.remove(t.nodes['Shared'])",
            "i = t.nodes.new('ShaderNodeTexImage')",
            "i.image = img",
            "t.nodes.active = i",
        ].join("\n"))}),
    );
    let (reply, img) = look_picture(&mut mcp, material.clone());
    assert!(
        blue(centre(&img)),
        "engine: the cube shows the blue image, got {:?}",
        centre(&img)
    );
    assert!(
        reply_text(&reply).contains("Material shows image 'Direct' (Base Color: unlinked colour)"),
        "{reply}"
    );
    assert_eq!(
        previews(&reply),
        json!([
            {"material": "Deep", "shows": "unknown", "base_color": "colour", "reason": "group_budget"},
            {"material": "Material", "shows": "image", "image": "Direct", "base_color": "colour"},
        ]),
        "{reply}"
    );
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn look_material_preview_follows_uv_maps_and_display_type() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    // Two cubes side by side share a material: red Base Color, active blue
    // image. The right one is hidden at first.
    mcp.ok(
        "exec",
        json!({"code": ([
            "img = D.images.new('PlainBlue', 8, 8)",
            "img.pixels = [0.02, 0.02, 0.8, 1.0] * 64",
            "t = D.materials['Material'].node_tree",
            "t.nodes['Principled BSDF'].inputs['Base Color'].default_value = (0.8, 0.02, 0.02, 1)",
            "n = t.nodes.new('ShaderNodeTexImage')",
            "n.name = 'Blue'",
            "n.image = img",
            "t.nodes.active = n",
            "left = D.objects['Cube']",
            "right = left.copy()",
            "right.name = 'Right'",
            "right.data = left.data.copy()",
            "right.hide_render = True",
            "C.scene.collection.objects.link(right)",
            "left.location = (-1.5, 0, 0)",
            "right.location = (1.5, 0, 0)",
            "cam = D.objects['Camera']",
            "cam.location = (0, -12, 0)",
            "cam.rotation_euler = (1.5707963, 0, 0)",
        ].join("\n"))}),
    );
    // The colours a quarter of the way in from each side.
    let mut shot = |code: &str| {
        mcp.ok("exec", json!({"code": code}));
        let (reply, img) = look_picture(
            &mut mcp,
            json!({"view": "pose", "pose": {"eye": [0, -8, 0], "target": [0, 0, 0], "lens": 50},
                   "shading": "material", "size": 160}),
        );
        let at = |x: u32| {
            let [r, g, b] = img
                .get_pixel(img.width() * x / 100, img.height() / 2)
                .0
                .map(u32::from);
            if b > r + 40 && b > g + 40 {
                "blue"
            } else if r > g + 40 && r > b + 40 {
                "red"
            } else if r > 90 && r.abs_diff(g) < 25 && g.abs_diff(b) < 25 {
                "grey"
            } else {
                panic!("{code}: unexpected colour {:?} at {x}%", [r, g, b])
            }
        };
        let left = at(30);
        let right = if code.contains("# both") {
            at(70)
        } else {
            left
        };
        (
            [left, right],
            reply["structuredContent"]["material_preview"].clone(),
            reply_text(&reply),
        )
    };
    let shows_image = json!([{"material": "Material", "shows": "image", "image": "PlainBlue", "base_color": "colour"}]);
    let no_image = json!([{"material": "Material", "shows": "viewport_colour", "base_color": "image", "base_image": "PlainBlue", "reason": "object_state"}]);
    let unsure = json!([{"material": "Material", "shows": "unknown", "image": "PlainBlue", "base_color": "image", "base_image": "PlainBlue", "reason": "object_state"}]);
    let fallback = "Shown in their viewport colour (their objects have no UV map, or a display \
                    type below Textured): Material.";
    let unconfirmed = "Could not confirm that all objects with these materials show the active \
                       image: one without a UV map or with a display type below Textured shows \
                       the viewport colour: Material.";

    // Control: a UV map and the Textured display type.
    let (seen, data, text) = shot("");
    assert_eq!((seen, &data), (["blue"; 2], &shows_image), "{text}");
    // Without a UV map the Base Color shows, and nothing needs saying.
    let (seen, data, text) = shot("uv = D.objects['Cube'].data.uv_layers\nuv.remove(uv[0])");
    assert_eq!((seen, &data), (["red"; 2], &Value::Null), "{text}");
    assert!(!text.contains("PlainBlue"), "{text}");
    // The image is now the Base Color too, but still cannot be drawn.
    let (seen, data, text) = shot(
        "t = D.materials['Material'].node_tree\nt.links.new(t.nodes['Blue'].outputs['Color'], t.nodes['Principled BSDF'].inputs['Base Color'])",
    );
    assert_eq!((seen, &data), (["grey"; 2], &no_image), "{text}");
    assert!(text.contains(fallback), "{text}");
    // One object with a UV map and one without.
    let (seen, data, text) = shot("D.objects['Right'].hide_render = False # both");
    assert_eq!((seen, &data), (["grey", "blue"], &unsure), "{text}");
    assert!(text.contains(unconfirmed), "{text}");
    // Control: both with a UV map, and with a modifier that keeps it.
    let (seen, data, text) = shot(
        "D.objects['Right'].modifiers.new('Sub', 'SUBSURF')\nD.objects['Cube'].data = D.objects['Right'].data # both",
    );
    assert_eq!((seen, &data), (["blue"; 2], &Value::Null), "{text}");
    // A display type below Textured draws no image.
    let (seen, data, text) =
        shot("for n in ('Cube', 'Right'): D.objects[n].display_type = 'SOLID' # both");
    assert_eq!((seen, &data), (["grey"; 2], &no_image), "{text}");
    assert!(text.contains(fallback), "{text}");
    // A modifier that drops the UV map in renders only: not guessed.
    let (seen, data, text) = shot(
        "D.objects['Right'].hide_render = True\no = D.objects['Cube']\no.display_type = 'TEXTURED'\nm = o.modifiers.new('Remesh', 'REMESH')\nm.voxel_size = 0.2\nm.show_viewport = False",
    );
    assert_eq!((seen, &data), (["grey"; 2], &unsure), "{text}");
    assert!(text.contains(unconfirmed), "{text}");
    // Not guessed either: a mesh in Edit Mode, and a curve. Both draw the
    // image here.
    for code in [
        "import bpy\no = D.objects['Cube']\no.modifiers.clear()\nC.view_layer.objects.active = o\nbpy.ops.object.mode_set(mode='EDIT')",
        "import bpy\nbpy.ops.object.mode_set(mode='OBJECT')\nD.objects['Cube'].hide_render = True\nc = D.curves.new('Tube', 'CURVE')\nc.dimensions = '3D'\nc.bevel_depth = 0.8\ns = c.splines.new('POLY')\ns.points.add(1)\ns.points[0].co = (-3, 0, 0, 1)\ns.points[1].co = (0, 0, 0, 1)\nc.materials.append(D.materials['Material'])\nC.scene.collection.objects.link(D.objects.new('Tube', c))",
    ] {
        let (seen, data, text) = shot(code);
        assert_eq!((seen, &data), (["blue"; 2], &unsure), "{code}: {text}");
    }

    // Two images, neither marked: which one Blender picks is not known, but
    // both are blue. Control: an object that draws the pick.
    let ambiguous = json!([{"material": "Material", "shows": "unknown", "base_color": "image", "base_image": "PlainBlue", "reason": "node_order"}]);
    let untold = "look could not tell which image, if any, it shows: Material.";
    let (seen, data, text) = shot(
        "D.objects['Tube'].hide_render = True\nD.objects['Cube'].hide_render = False\nt = D.materials['Material'].node_tree\nn = t.nodes.new('ShaderNodeTexImage')\nn.name = 'Other'\nn.image = D.images['PlainBlue'].copy()\nn.image.name = 'OtherBlue'\nfor n in t.nodes: n.show_texture = False\nt.nodes.active = t.nodes['Principled BSDF']",
    );
    assert_eq!((seen, &data), (["blue"; 2], &ambiguous), "{text}");
    // Neither can be drawn on these objects, so the picture is certain.
    for code in [
        "D.objects['Cube'].display_type = 'SOLID'",
        "o = D.objects['Cube']\no.display_type = 'TEXTURED'\no.data = o.data.copy()\no.data.uv_layers.remove(o.data.uv_layers[0])",
    ] {
        let (seen, data, text) = shot(code);
        assert_eq!((seen, &data), (["grey"; 2], &no_image), "{code}: {text}");
        assert!(
            text.contains(fallback) && !text.contains("could not tell"),
            "{text}"
        );
    }
    // One object that draws the pick and one that cannot.
    let (seen, data, text) =
        shot("o = D.objects['Right']\no.hide_render = False\no.display_type = 'TEXTURED' # both");
    assert_eq!((seen, &data), (["grey", "blue"], &ambiguous), "{text}");
    assert!(text.contains(untold), "{text}");
    // One of the two nodes has no image: blue or grey, and look says neither.
    let (_, data, text) = shot(
        "D.objects['Right'].hide_render = True\nD.objects['Cube'].data = D.objects['Right'].data\nD.materials['Material'].node_tree.nodes['Other'].image = None",
    );
    assert_eq!(&data, &ambiguous, "{text}");
    assert!(text.contains(untold), "{text}");
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn look_material_preview_reports_alpha_and_indirect_base_color_as_linked() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok(
        "exec",
        json!({"code": ([
            "img = D.images.new('RedOpaque', 8, 8)",
            "img.pixels = [0.8, 0.02, 0.02, 1.0] * 64",
            "t = D.materials['Material'].node_tree",
            "n = t.nodes.new('ShaderNodeTexImage')",
            "n.name = 'Red'",
            "n.image = img",
            "t.nodes.new('NodeReroute').name = 'Via'",
            "t.links.new(n.outputs['Color'], t.nodes['Via'].inputs[0])",
            "t.nodes.active = n",
        ].join("\n"))}),
    );
    let mut wire = |from: &str| {
        mcp.ok(
            "exec",
            json!({"code": format!("t = D.materials['Material'].node_tree\nt.links.new(t.nodes{from}, t.nodes['Principled BSDF'].inputs['Base Color'])")}),
        );
        let (reply, img) = look_picture(
            &mut mcp,
            json!({"view": "camera", "shading": "material", "size": 96}),
        );
        let [r, g, b] = centre_pixel(&img);
        assert!(
            r > 60 && r > 3 * g && r > 3 * b,
            "engine: {from}: the red image shows, got {:?}",
            [r, g, b]
        );
        (
            reply["structuredContent"]["material_preview"].clone(),
            reply_text(&reply),
        )
    };
    // Control: the Color output is what the picture shows.
    let (data, text) = wire("['Red'].outputs['Color']");
    assert!(data.is_null() && !text.contains("RedOpaque"), "{text}");
    // Its Alpha output (white here) is not.
    let (data, text) = wire("['Red'].outputs['Alpha']");
    assert_eq!(
        data,
        json!([{"material": "Material", "shows": "image", "image": "RedOpaque", "base_color": "image_alpha", "base_image": "RedOpaque"}]),
        "{text}"
    );
    assert!(
        text.contains("Material shows image 'RedOpaque' (Base Color: Alpha of image 'RedOpaque')"),
        "{text}"
    );
    // The same image through a reroute: named, without calling it a mismatch.
    let (data, text) = wire("['Via'].outputs[0]");
    assert_eq!(
        data,
        json!([{"material": "Material", "shows": "image", "image": "RedOpaque", "base_color": "nodes"}]),
        "{text}"
    );
    assert!(
        text.contains(
            "Material shows image 'RedOpaque' (Base Color: linked from another node, not compared)"
        ) && !text.contains("not its Base Color"),
        "{text}"
    );
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn look_diagnostics_labels_crop_and_image_compare() {
    use base64::Engine;

    /// Calls look and decodes the one picture it returns.
    fn look(mcp: &mut Mcp, args: Value) -> (Value, String, image::RgbImage) {
        let reply = mcp.request(
            "tools/call",
            json!({"name": "look", "arguments": args, "_meta": {}}),
        );
        let result = &reply["result"];
        let content = result["content"].as_array().cloned().unwrap_or_default();
        let text = content
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !result["isError"].as_bool().unwrap_or(false),
            "look {args} failed: {text}"
        );
        let images: Vec<&Value> = content.iter().filter(|c| c["type"] == "image").collect();
        assert_eq!(images.len(), 1, "look {args}: {text}");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(images[0]["data"].as_str().unwrap())
            .unwrap();
        let img = image::load_from_memory(&bytes).unwrap().to_rgb8();
        (result["structuredContent"].clone(), text, img)
    }
    fn bright(img: &image::RgbImage) -> usize {
        img.pixels()
            .filter(|p| p.0.iter().map(|c| u32::from(*c)).sum::<u32>() > 330)
            .count()
    }
    fn centre(img: &image::RgbImage) -> [u8; 3] {
        img.get_pixel(img.width() / 2, img.height() / 2).0
    }

    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    // Everything look must leave as it found it.
    let state = json!({"read_only": true, "code": "\
cube = D.objects['Cube']\n\
mat = cube.material_slots[0].material\n\
sh = C.scene.display.shading\n\
cam = C.scene.camera.data\n\
r = C.scene.render\n\
(mat.name, tuple(round(c, 4) for c in mat.diffuse_color), len(mat.node_tree.nodes), \
[vl.material_override for vl in C.scene.view_layers], r.engine, r.resolution_x, r.resolution_y, \
r.use_border, r.image_settings.file_format, C.scene.view_settings.view_transform, \
sh.light, sh.color_type, sh.studio_light, len(D.materials), len(D.images), len(D.objects), \
len(D.cameras), round(cam.clip_start, 4), round(cam.clip_end, 4), len(cube.modifiers), \
C.scene.eevee.taa_render_samples, C.scene.cycles.device, C.scene.cycles.samples, \
C.scene.cycles.use_denoising)"});
    let before = mcp.ok("exec", state.clone()).text;
    assert!(before.contains("'Material'"), "{before}");

    // Diagnostic shadings, through the scene camera (the cube fills the centre).
    let mut solid_pixels = 0;
    for shading in [
        "material_id",
        "clay",
        "face_orientation",
        "uv_checker",
        "wireframe",
    ] {
        let (data, text, img) = look(
            &mut mcp,
            json!({"view": "camera", "shading": shading, "size": 256}),
        );
        assert!(
            img.width() == 256 || img.height() == 256,
            "{shading}: {text}"
        );
        assert_eq!(data["shading"], shading, "{shading}: {text}");
        let c = centre(&img);
        match shading {
            "material_id" => {
                let legend = data["materials"].as_array().unwrap();
                let entry = legend
                    .iter()
                    .find(|l| l["material"] == "Material")
                    .unwrap_or_else(|| panic!("{data}"));
                let hex = entry["color"].as_str().unwrap();
                let want: Vec<u8> = (0..3)
                    .map(|i| u8::from_str_radix(&hex[1 + 2 * i..3 + 2 * i], 16).unwrap())
                    .collect();
                assert!(
                    (0..3).all(|i| c[i].abs_diff(want[i]) <= 12),
                    "flat material colour {c:?} vs legend {hex}: {text}"
                );
                assert!(text.contains("Material #"), "{text}");
            }
            "face_orientation" => {
                assert!(
                    c[2] > 120 && c[2] > c[0] + 60 && c[2] > c[1] + 40,
                    "front faces are blue, got {c:?}"
                );
            }
            "clay" => {
                let spread = c.iter().max().unwrap() - c.iter().min().unwrap();
                assert!(spread < 60 && c[0] > 40, "clay is neutral, got {c:?}");
                solid_pixels = bright(&img);
            }
            "wireframe" => {
                let wires = bright(&img);
                assert!(
                    wires * 3 < solid_pixels,
                    "only the edges are drawn: {wires} vs {solid_pixels} bright pixels"
                );
            }
            "uv_checker" => {
                let spread = c.iter().max().unwrap() - c.iter().min().unwrap();
                assert!(spread > 25, "UV checker has a colored grid, got {c:?}");
            }
            _ => unreachable!(),
        }
    }
    assert_eq!(
        mcp.ok("exec", state.clone()).text,
        before,
        "look changed the scene"
    );

    // A flipped face shows red.
    mcp.ok(
        "mesh_edit",
        json!({"op": "set_geometry", "objects": ["E2E_Flipped"], "verts": [[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0]],
               "faces": [[0, 3, 2, 1]]}),
    );
    let (_, text, img) = look(
        &mut mcp,
        json!({"view": "angles", "angles": ["top"], "targets": ["E2E_Flipped"],
               "isolate": true, "shading": "face_orientation", "size": 128}),
    );
    let c = centre(&img);
    assert!(
        c[0] > 120 && c[0] > c[2] + 60,
        "back faces are red, got {c:?}: {text}"
    );
    mcp.ok(
        "object",
        json!({"action": "delete", "objects": ["E2E_Flipped"]}),
    );
    let before = mcp.ok("exec", state.clone()).text;

    // Labels and crop: the cube's centre sits in the middle of the camera
    // frame, so in the middle of the centre crop.
    let (data, text, img) = look(
        &mut mcp,
        json!({"view": "camera", "labels": true, "crop": [0.25, 0.25, 0.75, 0.75], "size": 256}),
    );
    assert_eq!(data["crop"], json!([0.25, 0.25, 0.75, 0.75]), "{text}");
    let full = data["full_size"].as_array().unwrap();
    let (fw, fh) = (full[0].as_f64().unwrap(), full[1].as_f64().unwrap());
    assert!(
        fw.max(fh) >= 510.0,
        "the crop is rendered zoomed in: {data}"
    );
    let crop_size = data["crop_size"].as_array().unwrap();
    assert_eq!(
        crop_size[0]
            .as_u64()
            .unwrap()
            .max(crop_size[1].as_u64().unwrap()),
        256,
        "{data}"
    );
    assert_eq!(
        (img.width(), img.height()),
        (
            crop_size[0].as_u64().unwrap() as u32,
            crop_size[1].as_u64().unwrap() as u32
        ),
        "{text}"
    );
    let labels = data["labels"].as_array().unwrap();
    let cube = labels
        .iter()
        .find(|l| l["object"] == "Cube")
        .unwrap_or_else(|| panic!("{data}"));
    assert_eq!(cube["view"], "camera");
    assert_eq!(cube["in_view"], true, "{cube}");
    let (u, v) = (cube["u"].as_f64().unwrap(), cube["v"].as_f64().unwrap());
    assert!((u - 0.5).abs() < 0.05 && (v - 0.5).abs() < 0.05, "{cube}");
    let (x, y) = (cube["x"].as_f64().unwrap(), cube["y"].as_f64().unwrap());
    assert!(
        (x - img.width() as f64 / 2.0).abs() < 15.0 && (y - img.height() as f64 / 2.0).abs() < 15.0,
        "{cube} in a {}x{} crop",
        img.width(),
        img.height()
    );
    // The marker is drawn on the picture.
    let p = img.get_pixel(x.round() as u32, y.round() as u32).0;
    assert!(
        p[0] > 180 && p[1] > 140 && p[2] < 110,
        "label marker, got {p:?}"
    );
    assert!(text.contains("label(s) in view"), "{text}");

    // One set of labels per angle.
    let (data, _, _) = look(
        &mut mcp,
        json!({"angles": ["front", "top"], "labels": true, "targets": ["Cube"], "size": 128}),
    );
    let views: Vec<&str> = data["labels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l["view"].as_str())
        .collect();
    assert_eq!(views, ["front", "top"], "{data}");

    // A clip that ends before the cube leaves only the background.
    let (data, text, img) = look(
        &mut mcp,
        json!({"view": "camera", "clip": [0.1, 1.0], "shading": "face_orientation", "size": 128}),
    );
    assert_eq!(data["clip"], json!([0.1, 1.0]), "{text}");
    let c = centre(&img);
    assert!(c[2] < c[0] + 40, "the cube is clipped away, got {c:?}");
    let bad = mcp.call(
        "look",
        json!({"view": "camera", "crop": [0.5, 0.5, 0.4, 0.9]}),
    );
    assert!(bad.error && bad.text.contains("crop"), "{}", bad.text);
    let bad = mcp.call("look", json!({"view": "camera", "clip": [2, 1]}));
    assert!(bad.error && bad.text.contains("clip"), "{}", bad.text);
    assert_eq!(
        mcp.ok("exec", state.clone()).text,
        before,
        "look changed the scene"
    );

    // Two renders that differ a little, compared.
    let dir = std::env::temp_dir();
    let first = dir.join(format!("bmcp_e2e_cmp_a_{}.png", std::process::id()));
    let second = dir.join(format!("bmcp_e2e_cmp_b_{}.png", std::process::id()));
    let render = |mcp: &mut Mcp, path: &std::path::Path| {
        mcp.ok(
            "render",
            json!({"engine": "BLENDER_WORKBENCH", "resolution": [96, 64], "output": path,
                   "preview_size": 64}),
        );
        assert!(path.is_file(), "render wrote {}", path.display());
    };
    render(&mut mcp, &first);
    mcp.ok(
        "object",
        json!({"action": "transform", "objects": ["Cube"], "location": [0.3, 0, 0]}),
    );
    render(&mut mcp, &second);

    let images = json!({"code": "sorted(i.name for i in D.images)", "read_only": true});
    let images_before = mcp.ok("exec", images.clone());
    let (data, text, img) = look(
        &mut mcp,
        json!({"view": "compare", "targets": [first, second]}),
    );
    let cmp = &data["compare"];
    for key in ["mae", "rmse", "max_diff", "changed_pixel_pct"] {
        assert!(cmp[key].as_f64().unwrap() > 0.0, "{key}: {data}");
    }
    assert!(cmp["rmse"].as_f64().unwrap() >= cmp["mae"].as_f64().unwrap());
    assert_eq!(cmp["size"], json!([96, 64]));
    assert_eq!(cmp["resized"], false);
    assert!(img.width() > img.height() * 3, "three panels side by side");
    assert!(text.contains("MAE") && text.contains("RMSE"), "{text}");

    let (data, text, _) = look(
        &mut mcp,
        json!({"view": "compare", "targets": [first, first]}),
    );
    let cmp = &data["compare"];
    assert_eq!(cmp["mae"], json!(0.0), "{text}");
    assert_eq!(cmp["rmse"], json!(0.0), "{text}");
    assert_eq!(cmp["changed_pixels"], json!(0), "{text}");
    let one = mcp.call("look", json!({"view": "compare", "targets": [first]}));
    assert!(one.error && one.text.contains("two"), "{}", one.text);
    assert_eq!(
        mcp.ok("exec", images.clone()).text,
        images_before.text,
        "compare leaves no image behind"
    );

    let _ = std::fs::remove_file(&first);
    let _ = std::fs::remove_file(&second);
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn measure_batch_rays_section_placement_and_object_drape() {
    let close = |a: &Value, b: f64, tol: f64| {
        let v = a.as_f64().unwrap_or_else(|| panic!("not a number: {a}"));
        assert!((v - b).abs() <= tol, "{v} is not {b} (within {tol})");
    };
    let slope = 10f64.to_radians().tan();
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok("object", json!({"action": "delete", "objects": ["Cube"]}));

    // A 20 m ground rising 10 degrees towards +Y, a floating box, a tilted
    // box standing over a road strip, and a flat patch to lay on the ground.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "plane", "name": "E2E_Ground", "rotation": [10, 0, 0], "options": {"size": 20}}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Float", "location": [2, 0, 3], "options": {"size": 1}}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Tilt", "location": [-3, 0, 1], "rotation": [15, 0, 0], "options": {"size": 1}}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "plane", "name": "E2E_Road", "location": [-3, 0, 0.02], "rotation": [10, 0, 0], "options": {"size": 3}}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "plane", "name": "E2E_Patch", "location": [0, 4, 5], "options": {"size": 2}}),
    );

    // The audit finds the floating box, the tilt and the road underneath.
    let audit = mcp.ok(
        "measure",
        json!({"action": "placement", "objects": ["E2E_Float", "E2E_Tilt"], "ground": ["E2E_Ground"], "exclude": ["E2E_Road"]}),
    );
    assert!(
        audit.text.contains("E2E_Float: floating") && audit.text.contains("tilted 15 deg"),
        "{}",
        audit.text
    );
    assert!(
        audit.text.contains("stands over E2E_Road"),
        "{}",
        audit.text
    );
    let items = audit.data["items"].as_array().expect("placement items");
    assert_eq!(audit.data["checked"], 2, "{}", audit.data);
    assert!(
        audit.data["issues"].as_u64().unwrap() >= 3,
        "{}",
        audit.data
    );
    let float = &items[0];
    assert_eq!(float["name"], "E2E_Float");
    assert_eq!(float["ground"], "E2E_Ground");
    // Bottom at z=2.5; the ground is highest under the box's +Y edge.
    close(&float["gap"], 2.5 - 0.5 * slope, 1e-3);
    close(&float["tilt_deg"], 0.0, 1e-6);
    close(&items[1]["tilt_deg"], 15.0, 1e-3);
    assert_eq!(items[1]["exclude"][0]["object"], "E2E_Road");

    // Draping lands the box on the slope.
    let draped = mcp.ok(
        "object",
        json!({"action": "drape", "objects": ["E2E_Float"], "mode": "rigid_contact", "surface": ["E2E_Ground"]}),
    );
    assert!(
        draped.text.contains("E2E_Float: lowered"),
        "{}",
        draped.text
    );
    close(&draped.data["items"][0]["dz"], -(2.5 - 0.5 * slope), 1e-3);
    let landed = draped.data["items"][0]["location"].clone();
    let again = mcp.ok(
        "measure",
        json!({"action": "placement", "objects": ["E2E_Float"], "ground": ["E2E_Ground"]}),
    );
    assert!(again.text.contains("OK"), "{}", again.text);
    assert_eq!(again.data["issues"], 0, "{}", again.data);
    close(&again.data["items"][0]["gap"], 0.0, 1e-4);

    // Rigid draping can follow the surface normal; vertex draping bends a
    // flat patch onto the slope.
    let aligned = mcp.ok(
        "object",
        json!({"action": "drape", "objects": ["E2E_Tilt"], "surface": ["E2E_Ground"], "align_normal": true}),
    );
    close(&aligned.data["items"][0]["tilt_deg"], 10.0, 1e-3);
    close(&aligned.data["items"][0]["location"][2], 0.0, 1e-4);
    let projected = mcp.ok(
        "object",
        json!({"action": "drape", "objects": ["E2E_Patch"], "mode": "vertex_project", "offset": 0.005, "surface": ["E2E_Ground"]}),
    );
    assert_eq!(
        projected.data["items"][0]["vertices"], 4,
        "{}",
        projected.data
    );
    let patch = mcp.ok(
        "measure",
        json!({"action": "placement", "objects": ["E2E_Patch"], "ground": ["E2E_Ground"]}),
    );
    close(&patch.data["items"][0]["gap"], 0.005, 1e-4);
    assert_eq!(patch.data["issues"], 0, "{}", patch.text);

    // Batch rays: the scene, then only the ground (through the box).
    let rays = mcp.ok(
        "measure",
        json!({"action": "raycast", "rays": [
            {"origin": [0, 0, 10]},
            {"origin": [-6, -4, 10]},
            {"origin": [50, 50, 10]},
            {"origin": [0, -20, 0], "direction": [0, 1, 0], "max_distance": 5}
        ]}),
    );
    assert!(
        rays.text.contains("4 ray(s): 2 hit, 2 missed."),
        "{}",
        rays.text
    );
    let results = rays.data["results"].as_array().expect("ray results");
    assert_eq!(results[0]["object"], "E2E_Ground");
    close(&results[0]["point"][2], 0.0, 1e-4);
    close(&results[0]["distance"], 10.0, 1e-4);
    close(&results[0]["normal"][2], 10f64.to_radians().cos(), 1e-4);
    close(&results[1]["point"][2], -4.0 * slope, 1e-4);
    assert_eq!(results[2]["hit"], false);
    assert_eq!(results[3]["hit"], false);
    let through = mcp.ok(
        "measure",
        json!({"action": "raycast", "objects": ["E2E_Ground"], "rays": [{"origin": [2, 0, 10]}]}),
    );
    assert_eq!(through.data["results"][0]["object"], "E2E_Ground");
    close(&through.data["results"][0]["point"][2], 0.0, 1e-4);
    let single = mcp.ok(
        "measure",
        json!({"action": "raycast", "origin": [2, 0, 10]}),
    );
    assert!(single.text.starts_with("Hit E2E_Float"), "{}", single.text);
    assert_eq!(single.data["hits"], 1);

    // A height grid over the ground.
    let grid = mcp.ok(
        "measure",
        json!({"action": "surface_sample", "objects": ["E2E_Ground"], "spacing": 1}),
    );
    assert_eq!(grid.data["grid"], json!([20, 19]), "{}", grid.text);
    assert_eq!(grid.data["hits"], 380, "{}", grid.text);
    assert_eq!(grid.data["misses"], 0, "{}", grid.text);
    close(&grid.data["z"]["mean"], 0.0, 1e-4);
    close(&grid.data["z"]["max"], 9.0 * slope, 1e-4);
    close(&grid.data["z"]["min"], -9.0 * slope, 1e-4);
    close(&grid.data["max_slope_deg"], 10.0, 1e-3);
    assert_eq!(grid.data["points"].as_array().unwrap().len(), 380);
    let capped = mcp.ok(
        "measure",
        json!({"action": "surface_sample", "bounds": [[-10, -10, -3], [10, 10, 3]], "spacing": 0.01}),
    );
    assert!(
        capped.data["samples"].as_u64().unwrap() <= 2500,
        "{}",
        capped.text
    );
    assert!(capped.text.contains("widened"), "{}", capped.text);

    // Sections: the ground and the landed box cut across X, then the box
    // alone cut level through its middle.
    let cut = mcp.ok(
        "measure",
        json!({"action": "section", "objects": ["E2E_Ground", "E2E_Float"], "origin": [2, 0, 0], "direction": [1, 0, 0]}),
    );
    assert_eq!(cut.data["intersected"], 2, "{}", cut.text);
    assert_eq!(cut.data["segments"], 5, "{}", cut.text);
    close(&cut.data["perimeter"], 24.0, 1e-4);
    let level = mcp.ok(
        "measure",
        json!({"action": "section", "objects": ["E2E_Float"], "origin": landed, "direction": [0, 0, 1]}),
    );
    assert_eq!(level.data["segments"], 4, "{}", level.text);
    assert_eq!(level.data["objects"][0]["closed"], true, "{}", level.text);
    close(&level.data["perimeter"], 4.0, 1e-4);
    close(&level.data["plane_max"][0], 0.5, 1e-4);
    let miss = mcp.ok(
        "measure",
        json!({"action": "section", "objects": ["E2E_Float"], "origin": [0, 0, 50]}),
    );
    assert_eq!(miss.data["segments"], 0, "{}", miss.text);

    // Old calls still behave as before.
    let bad = mcp.call("measure", json!({"action": "raycast"}));
    assert!(bad.error && bad.text.contains("origin"), "{}", bad.text);
    let no_ground = mcp.call(
        "measure",
        json!({"action": "placement", "objects": ["E2E_Float"]}),
    );
    assert!(
        no_ground.error && no_ground.text.contains("ground"),
        "{}",
        no_ground.text
    );

    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn material_mapping_linked_policy_replace_and_uv_transform_audit() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let eval = |mcp: &mut Mcp, code: &str| -> String {
        mcp.ok("exec", json!({"code": code, "read_only": true}))
            .text
    };
    mcp.ok(
        "exec",
        json!({"code": "if 'Cube' not in D.objects:\n    bpy.ops.mesh.primitive_cube_add(size=2)\n    C.active_object.name = 'Cube'\nimg = D.images.new('E2E_Checker', 16, 16)\nimg.generated_type = 'UV_GRID'\nm = D.meshes.new('E2E_NoUv')\nm.from_pydata([(0, 0, 0), (1, 0, 0), (0, 1, 0)], [], [(0, 1, 2)])\nC.scene.collection.objects.link(D.objects.new('E2E_NoUv', m))\nlen(D.objects['Cube'].data.polygons)"}),
    );

    // Texture tiling through one Texture Coordinate -> Mapping chain.
    let mapped = mcp.ok(
        "material",
        json!({"name": "E2E_Mapped", "textures": {"base_color": "E2E_Checker"},
               "uv_scale": [2.0, 3.0], "objects": ["Cube"]}),
    );
    assert_eq!(
        mapped.data["mapping"]["scale"],
        json!([2.0, 3.0, 1.0]),
        "{}",
        mapped.text
    );
    assert!(mapped.text.contains("scale 2 x 3"), "{}", mapped.text);
    let wiring = eval(
        &mut mcp,
        "t = D.materials['E2E_Mapped'].node_tree\nmp = [n for n in t.nodes if n.bl_idname == 'ShaderNodeMapping']\nimg = [n for n in t.nodes if n.bl_idname == 'ShaderNodeTexImage'][0]\n(len(mp), tuple(round(v, 4) for v in mp[0].inputs['Scale'].default_value), img.inputs['Vector'].links[0].from_node == mp[0], mp[0].inputs['Vector'].links[0].from_node.bl_idname)",
    );
    assert!(
        wiring.contains("(1, (2.0, 3.0, 1.0), True, 'ShaderNodeTexCoord')"),
        "{wiring}"
    );
    let retiled = mcp.ok(
        "material",
        json!({"name": "E2E_Mapped", "uv_scale": [4.0, 4.0], "uv_rotation": 45.0}),
    );
    assert_eq!(retiled.data["mapping"]["scale"], json!([4.0, 4.0, 1.0]));
    assert!(
        eval(
            &mut mcp,
            "len([n for n in D.materials['E2E_Mapped'].node_tree.nodes if n.bl_idname == 'ShaderNodeMapping'])"
        )
        .contains('1')
    );

    // Values aimed at a texture-driven input.
    let refused = mcp.call(
        "material",
        json!({"name": "E2E_Mapped", "base_color": [1.0, 0.0, 0.0], "linked_policy": "error"}),
    );
    assert!(
        refused.error
            && refused.text.contains("Base Color")
            && refused.text.contains("linked_policy=unlink"),
        "{}",
        refused.text
    );
    let bad_policy = mcp.call(
        "material",
        json!({"name": "E2E_Mapped", "roughness": 0.5, "linked_policy": "maybe"}),
    );
    assert!(
        bad_policy.error && bad_policy.text.contains("warn, error, unlink"),
        "{}",
        bad_policy.text
    );
    let warned = mcp.ok(
        "material",
        json!({"name": "E2E_Mapped", "base_color": [0.0, 1.0, 0.0]}),
    );
    assert!(
        warned.text.contains("Warning: Base Color is driven by"),
        "{}",
        warned.text
    );
    let linked = "b = D.materials['E2E_Mapped'].node_tree.nodes['Principled BSDF'].inputs['Base Color']\n(b.is_linked, tuple(round(v, 3) for v in b.default_value))";
    assert!(eval(&mut mcp, linked).contains("(True, (0.0, 1.0, 0.0, 1.0))"));
    let unlinked = mcp.ok(
        "material",
        json!({"name": "E2E_Mapped", "base_color": [1.0, 0.0, 0.0], "linked_policy": "unlink"}),
    );
    assert_eq!(
        unlinked.data["unlinked"],
        json!(["Base Color"]),
        "{}",
        unlinked.text
    );
    assert!(eval(&mut mcp, linked).contains("(False, (1.0, 0.0, 0.0, 1.0))"));

    // Swap one material for another, keeping slot indices.
    mcp.ok(
        "material",
        json!({"name": "MatA", "base_color": [0.8, 0.1, 0.1], "objects": ["Cube"]}),
    );
    mcp.ok(
        "material",
        json!({"name": "MatB", "base_color": [0.1, 0.1, 0.8]}),
    );
    let swapped = mcp.ok(
        "material",
        json!({"action": "replace", "name": "MatA", "replace_with": "MatB", "objects": ["Cube"]}),
    );
    assert_eq!(
        swapped.data["replaced"],
        json!([{"object": "Cube", "slot": 0}]),
        "{}",
        swapped.text
    );
    assert!(
        eval(
            &mut mcp,
            "[s.material.name for s in D.objects['Cube'].material_slots]"
        )
        .contains("['MatB']")
    );
    let unused = mcp.ok(
        "material",
        json!({"action": "replace", "name": "MatA", "replace_with": "MatB"}),
    );
    assert!(unused.text.contains("nothing replaced"), "{}", unused.text);
    let missing = mcp.call(
        "material",
        json!({"action": "replace", "name": "MatA", "replace_with": "NoSuchMat"}),
    );
    assert!(missing.error, "{}", missing.text);

    // Image listing is read-only; colour spaces are validated.
    let listed = mcp.ok("material", json!({"action": "textures", "mode": "list"}));
    assert!(!listed.text.contains("changes:"), "{}", listed.text);
    let checker = listed.data["images"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "E2E_Checker")
        .cloned()
        .unwrap_or_else(|| panic!("E2E_Checker missing: {}", listed.text));
    assert_eq!(checker["size"], json!([16, 16]));
    assert_eq!(checker["packed"], false);
    assert_eq!(checker["missing"], false);
    assert_eq!(checker["source"], "GENERATED");
    assert!(checker["users"].as_i64().unwrap() >= 1);
    let wrong_space = mcp.call(
        "material",
        json!({"action": "textures", "mode": "set_colorspace", "images": ["E2E_Check*"], "colorspace": "Nope"}),
    );
    assert!(
        wrong_space.error && wrong_space.text.contains("Non-Color"),
        "{}",
        wrong_space.text
    );
    let spaced = mcp.ok(
        "material",
        json!({"action": "textures", "mode": "set_colorspace", "images": ["E2E_Check*"], "colorspace": "Non-Color"}),
    );
    assert_eq!(spaced.data["changed"], json!(["E2E_Checker"]));
    assert_eq!(spaced.data["images"][0]["colorspace"], "Non-Color");

    // Planar projection in metres, then a transform of the existing UVs.
    let bounds = "uv = [c.vector[:] for c in D.objects['Cube'].data.uv_layers.active.uv]\ntuple(round(f(p[i] for p in uv), 3) for i in (0, 1) for f in (min, max))";
    let planar = mcp.ok(
        "uv",
        json!({"objects": ["Cube"], "method": "planar", "axis": "z", "physical_scale": [1.0, 1.0]}),
    );
    assert!(
        planar.text.contains("one tile = 1 x 1 m"),
        "{}",
        planar.text
    );
    assert!(
        eval(&mut mcp, bounds).contains("(-1.0, 1.0, -1.0, 1.0)"),
        "{}",
        eval(&mut mcp, bounds)
    );
    mcp.ok(
        "uv",
        json!({"objects": ["Cube"], "method": "transform", "scale": [2.0, 2.0], "rotation": 90.0}),
    );
    // u, v in [-1, 1] scaled by 2 about 0.5 -> [-3, 1]; rotated 90 degrees.
    let turned = eval(&mut mcp, bounds);
    assert!(turned.contains("(-0.5, 3.5, -2.5, 1.5)"), "{turned}");
    let nothing = mcp.call("uv", json!({"objects": ["Cube"], "method": "transform"}));
    assert!(nothing.error, "{}", nothing.text);

    // Copy the layout onto a UV-less copy of the cube.
    mcp.ok(
        "exec",
        json!({"code": "c = D.objects['Cube'].copy()\nc.data = c.data.copy()\nc.name = 'E2E_CubeCopy'\nwhile c.data.uv_layers:\n    c.data.uv_layers.remove(c.data.uv_layers[0])\nC.scene.collection.objects.link(c)"}),
    );
    let copied = mcp.ok(
        "uv",
        json!({"objects": ["E2E_CubeCopy"], "method": "transfer", "source": "Cube"}),
    );
    assert!(copied.text.contains("copied from Cube"), "{}", copied.text);
    let copy_bounds = bounds.replace("'Cube'", "'E2E_CubeCopy'");
    assert!(
        eval(&mut mcp, &copy_bounds).contains("(-0.5, 3.5, -2.5, 1.5)"),
        "{}",
        eval(&mut mcp, &copy_bounds)
    );

    // Read-only audit.
    let audit = mcp.ok(
        "uv",
        json!({"objects": ["Cube", "E2E_NoUv"], "method": "audit"}),
    );
    assert!(!audit.text.contains("changes:"), "{}", audit.text);
    let cube = &audit.data["objects"][0];
    assert_eq!(cube["object"], "Cube");
    assert_eq!(cube["has_uv"], true);
    assert_eq!(cube["faces"], 6);
    // A top-down projection squashes the four side faces to lines.
    assert_eq!(cube["zero_area_faces"], 4, "{}", audit.text);
    assert!(cube["islands_outside"].as_u64().unwrap() >= 1);
    assert_eq!(cube["has_custom_normals"], false);
    assert!(cube["corner_normals"]["flat_corners"].as_u64().is_some());
    let bare = &audit.data["objects"][1];
    assert_eq!(bare["has_uv"], false);
    assert_eq!(bare["issues"], json!(["no UV layer"]));
    let everything = mcp.ok("uv", json!({"objects": [], "method": "audit"}));
    assert!(
        everything.data["objects"].as_array().unwrap().len() >= 3,
        "{}",
        everything.text
    );
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn mesh_edit_subelement_ops_and_verified_export() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let faces = |out: &Outcome| out.data["objects"][0]["after"]["faces"].as_u64().unwrap();

    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Sub", "options": {"size": 2}}),
    );
    mcp.ok(
        "material",
        json!({"name": "E2E_Top", "base_color": [0.9, 0.2, 0.1]}),
    );
    let top = json!({"bounds": [[-5, -5, 0.5], [5, 5, 5]]});

    // Sub-element selection by bounds: only the top face.
    let painted = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "set_face_material", "material": "E2E_Top", "select": top}),
    );
    assert_eq!(painted.data["objects"][0]["changed"], 1, "{}", painted.text);
    assert_eq!(painted.data["objects"][0]["selected"]["faces"], 1);
    let missing = mcp.call(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "set_face_material", "material": "E2E_Nope"}),
    );
    assert!(
        missing.error && missing.text.contains("E2E_Top"),
        "{}",
        missing.text
    );
    let empty = mcp.call(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "inset", "distance": 0.1,
               "select": {"bounds": [[5, 5, 5], [6, 6, 6]]}}),
    );
    assert!(
        empty.error && empty.text.contains("matched no face"),
        "{}",
        empty.text
    );
    let wrong_op = mcp.call(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "remesh", "select": top}),
    );
    assert!(wrong_op.error, "{}", wrong_op.text);

    let inset = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "inset", "distance": 0.2, "select": top}),
    );
    assert_eq!(faces(&inset), 10, "{}", inset.text);
    let extruded = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "extrude", "distance": 0.5,
               "select": {"bounds": [[-0.5, -0.5, 0.5], [0.5, 0.5, 5]]}}),
    );
    assert_eq!(faces(&extruded), 14, "{}", extruded.text);
    let dims = mcp.ok(
        "exec",
        json!({"code": "round(D.objects['E2E_Sub'].dimensions.z, 4)", "read_only": true}),
    );
    assert!(dims.text.contains("2.5"), "{}", dims.text);
    let beveled = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "bevel", "distance": 0.05, "segments": 2,
               "select": {"domain": "edge", "bounds": [[-5, -5, 1.4], [5, 5, 5]]}}),
    );
    assert_eq!(
        beveled.data["objects"][0]["selected"]["edges"], 4,
        "{}",
        beveled.text
    );
    assert!(faces(&beveled) > 14, "{}", beveled.text);
    let top_material = mcp.ok(
        "exec",
        json!({"code": "o = D.objects['E2E_Sub']\nf = max(o.data.polygons, key=lambda p: p.center.z)\n(o.material_slots[f.material_index].material.name, round(f.center.z, 3))",
               "read_only": true}),
    );
    assert!(
        top_material.text.contains("('E2E_Top', 1.5)"),
        "{}",
        top_material.text
    );

    // Sharp edges by angle, then cleared by selection.
    let sharp = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "set_sharp", "angle": 60}),
    );
    let marked = sharp.data["objects"][0]["changed"].as_u64().unwrap();
    assert!(marked >= 12, "{}", sharp.text);
    let value = |out: Outcome| -> u64 {
        out.text
            .trim()
            .trim_start_matches("=>")
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("not a number: {}", out.text))
    };
    let count_sharp = json!({"code": "sum(1 for e in D.objects['E2E_Sub'].data.edges if e.use_edge_sharp)", "read_only": true});
    assert_eq!(value(mcp.ok("exec", count_sharp.clone())), marked);
    mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "set_sharp", "mode": "clear",
               "select": {"domain": "edge", "bounds": [[-5, -5, -5], [5, 5, 0]]}}),
    );
    let left = value(mcp.ok("exec", count_sharp));
    assert!(left > 0 && left < marked, "{left} of {marked}");

    // Custom normals survive triangulation when asked.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Normals", "location": [5, 0, 0]}),
    );
    mcp.ok(
        "exec",
        json!({"code": "me = D.objects['E2E_Normals'].data\nfor p in me.polygons: p.use_smooth = True\nme.normals_split_custom_set([(0, 0, 1)] * len(me.loops))"}),
    );
    let kept = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Normals"], "op": "triangulate", "preserve_normals": true}),
    );
    assert_eq!(
        kept.data["objects"][0]["custom_normals_preserved"], true,
        "{}",
        kept.text
    );
    assert!(
        kept.text.contains("custom normals preserved"),
        "{}",
        kept.text
    );
    let normals = mcp.ok(
        "exec",
        json!({"code": "me = D.objects['E2E_Normals'].data\n(me.has_custom_normals, len(me.polygons), min(n.vector.z for n in me.corner_normals) > 0.99, me.attributes.get('_bmcp_normals') is None)",
               "read_only": true}),
    );
    assert!(
        normals.text.contains("(True, 12, True, True)"),
        "{}",
        normals.text
    );
    let not_here = mcp.call(
        "mesh_edit",
        json!({"objects": ["E2E_Normals"], "op": "flip", "preserve_normals": true}),
    );
    assert!(not_here.error, "{}", not_here.text);
    mcp.ok(
        "object",
        json!({"action": "delete", "objects": ["E2E_Normals"]}),
    );

    // Decimate rebuilds the mesh: without preserve_normals the reply says the
    // custom normals were not kept, with it they are carried over.
    let custom_sphere = json!({"code": "import bpy\nbpy.ops.mesh.primitive_uv_sphere_add(segments=32, ring_count=16, location=(5, 0, 0))\no = bpy.context.object\no.name = 'E2E_Normals'\nme = o.data\nfor p in me.polygons: p.use_smooth = True\nme.normals_split_custom_set([(0, 0, 1)] * len(me.loops))"});
    let up = json!({"code": "me = D.objects['E2E_Normals'].data\n(me.has_custom_normals, sum(n.vector.z > 0.99 for n in me.corner_normals) == len(me.loops), len(D.objects), len(D.meshes))",
                    "read_only": true});
    let counts = json!({"code": "(len(D.objects), len(D.meshes))", "read_only": true});
    for preserve in [false, true] {
        mcp.ok("exec", custom_sphere.clone());
        let before = mcp.ok("exec", counts.clone()).text;
        let decimated = mcp.ok(
            "mesh_edit",
            json!({"objects": ["E2E_Normals"], "op": "decimate", "ratio": 0.5, "preserve_normals": preserve}),
        );
        let normals = mcp.ok("exec", up.clone()).text;
        if preserve {
            assert_eq!(
                decimated.data["objects"][0]["custom_normals_preserved"], true,
                "{}",
                decimated.text
            );
            assert!(normals.contains("(True, True,"), "{normals}");
            assert_eq!(
                mcp.ok("exec", counts.clone()).text,
                before,
                "copy left behind"
            );
        } else {
            assert!(
                decimated.text.contains("custom normals were not kept"),
                "{}",
                decimated.text
            );
            assert!(normals.contains("(True, False,"), "{normals}");
        }
        mcp.ok(
            "object",
            json!({"action": "delete", "objects": ["E2E_Normals"]}),
        );
    }

    // A boolean that stays a live modifier, with the cutter kept.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Cutter", "location": [1, 1, -1], "options": {"size": 1}}),
    );
    let live = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "boolean", "other": "E2E_Cutter",
               "keep_modifier": true, "solver": "FAST"}),
    );
    assert_eq!(
        live.data["objects"][0]["modifier"], "Boolean",
        "{}",
        live.text
    );
    let base_tris = live.data["objects"][0]["after"]["tris"].as_u64().unwrap();
    let eval_tris = live.data["objects"][0]["evaluated"]["tris"]
        .as_u64()
        .unwrap();
    assert_ne!(base_tris, eval_tris, "{}", live.text);
    let state = mcp.ok(
        "exec",
        json!({"code": "m = D.objects['E2E_Sub'].modifiers['Boolean']\n(m.object.name, m.solver in ('FAST', 'FLOAT'), D.objects['E2E_Cutter'].display_type)",
               "read_only": true}),
    );
    assert!(
        state.text.contains("('E2E_Cutter', True, 'WIRE')"),
        "{}",
        state.text
    );

    // Export with a re-import check that leaves nothing behind.
    let census = json!({"code": "(sorted(o.name for o in D.objects), len(D.meshes), len(D.materials), len(D.collections), len(D.images), len(D.node_groups), C.view_layer.objects.active.name if C.view_layer.objects.active else None)",
                        "read_only": true});
    let before = mcp.ok("exec", census.clone()).text;
    let path = std::env::temp_dir().join(format!("bmcp_e2e_verify_{}.glb", std::process::id()));
    let path_s = path.to_string_lossy().to_string();
    let bad_scale = mcp.call(
        "file",
        json!({"action": "export", "path": path_s, "objects": ["E2E_Sub"], "unit_scale": 100}),
    );
    assert!(
        bad_scale.error && bad_scale.text.contains("scale"),
        "{}",
        bad_scale.text
    );
    let exported = mcp.ok(
        "file",
        json!({"action": "export", "path": path_s, "objects": ["E2E_Sub"], "triangulate": true, "axis_up": "Y",
               "verify_reimport": true}),
    );
    let verify = &exported.data["verify"];
    assert_eq!(verify["parity"], true, "{}", exported.text);
    assert_eq!(verify["expected"]["objects"], 1, "{}", exported.text);
    assert_eq!(verify["imported"]["objects"], 1, "{}", exported.text);
    assert_eq!(
        verify["expected"]["triangles"],
        json!(eval_tris),
        "{}",
        exported.text
    );
    assert_eq!(
        verify["imported"]["triangles"], verify["expected"]["triangles"],
        "{}",
        exported.text
    );
    assert_eq!(verify["imported"]["materials"], 1, "{}", exported.text);
    assert_eq!(verify["leftovers"], 0, "{}", exported.text);
    assert_eq!(exported.data["options"]["export_yup"], true);
    assert!(
        exported.text.contains("match") && exported.text.contains("scene is unchanged"),
        "{}",
        exported.text
    );
    assert_eq!(mcp.ok("exec", census).text, before);
    let scratch = mcp.ok(
        "exec",
        json!({"code": "[c.name for c in D.collections if c.name.startswith('_bmcp')]", "read_only": true}),
    );
    assert!(scratch.text.contains("[]"), "{}", scratch.text);
    std::fs::remove_file(&path).unwrap();

    let fbx = path.with_extension("fbx");
    let fbx_out = mcp.ok(
        "file",
        json!({"action": "export", "path": fbx.to_string_lossy(), "objects": ["E2E_Sub"], "triangulate": true,
               "unit_scale": 1.0, "axis_forward": "-Z", "axis_up": "Y", "verify_reimport": true}),
    );
    assert_eq!(
        fbx_out.data["options"]["use_triangles"], true,
        "{}",
        fbx_out.text
    );
    assert_eq!(fbx_out.data["options"]["axis_forward"], "-Z");
    assert_eq!(fbx_out.data["verify"]["parity"], true, "{}", fbx_out.text);
    std::fs::remove_file(&fbx).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn verified_export_counts_text_curves_surfaces_and_metaballs() {
    let mut mcp = Mcp::start_with(&["--factory-startup"]);
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    // Exporters turn these into meshes, so the check has to count them too.
    mcp.ok(
        "exec",
        json!({"code": "for o in list(D.objects):\n    D.objects.remove(o)\n\
def add(op, name, x, **kw):\n    op(location=(x, 0, 0), **kw)\n    C.object.name = name\n    return C.object\n\
add(bpy.ops.mesh.primitive_cube_add, 'V_Cube', 0)\n\
add(bpy.ops.object.text_add, 'V_Text', 3)\n\
add(bpy.ops.curve.primitive_bezier_circle_add, 'V_Pipe', 6).data.bevel_depth = 0.1\n\
add(bpy.ops.curve.primitive_bezier_curve_add, 'V_Wire', 9)\n\
add(bpy.ops.surface.primitive_nurbs_surface_sphere_add, 'V_Surf', 12)\n\
add(bpy.ops.object.metaball_add, 'V_Meta', 15)\n\
add(bpy.ops.object.metaball_add, 'V_Meta.001', 18)"}),
    );
    let dir = std::env::temp_dir();
    let id = std::process::id();
    // (format, objects to export, mesh objects the file holds)
    let cases = [
        // glTF skips the wire (no faces) and the metaballs.
        ("glb", json!([]), 4),
        // FBX writes every one, the wire and the second metaball (whose family's
        // mesh is on V_Meta) as empty meshes.
        ("fbx", json!([]), 7),
        // OBJ skips the second metaball, which has no vertices of its own.
        // The bevelled pipe is left out: Blender 5.3 writes it to OBJ twice.
        (
            "obj",
            json!([
                "V_Cube",
                "V_Text",
                "V_Wire",
                "V_Surf",
                "V_Meta",
                "V_Meta.001"
            ]),
            5,
        ),
    ];
    for (ext, objects, meshes) in cases {
        let path = dir.join(format!("bmcp_e2e_converted_{id}.{ext}"));
        let out = mcp.ok(
            "file",
            json!({"action": "export", "path": path.to_string_lossy(), "objects": objects,
                   "verify_reimport": true}),
        );
        let verify = &out.data["verify"];
        assert_eq!(verify["parity"], true, "{ext}: {}", out.text);
        assert_eq!(verify["expected"]["objects"], meshes, "{ext}: {}", out.text);
        assert!(
            verify["expected"]["triangles"].as_u64().unwrap() > 1500,
            "{ext}: {}",
            out.text
        );
        std::fs::remove_file(&path).unwrap();
    }
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn view_layers_saved_viewpoints_and_atomic_cold_validate() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    // View layers: two collections and an override material to flag.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "QA_Prop", "collection": "QA_Props"}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "sphere", "name": "QA_Ghost", "collection": "QA_Hidden"}),
    );
    mcp.ok(
        "material",
        json!({"name": "QA_Clay", "base_color": [0.8, 0.8, 0.8]}),
    );
    let before = mcp.ok("scene", json!({"view_layer_action": "list"}));
    let original = before.data["active"].as_str().unwrap().to_string();
    assert_eq!(
        before.data["view_layers"].as_array().unwrap().len(),
        1,
        "{}",
        before.text
    );
    let created = mcp.ok(
        "scene",
        json!({"view_layer_action": "create", "view_layer": "QA_Layer"}),
    );
    assert!(created.text.contains("QA_Layer"), "{}", created.text);
    let duplicate = mcp.call(
        "scene",
        json!({"view_layer_action": "create", "view_layer": "QA_Layer"}),
    );
    assert!(
        duplicate.error && duplicate.text.contains("already exists"),
        "{}",
        duplicate.text
    );
    mcp.ok(
        "scene",
        json!({"view_layer_action": "set", "view_layer": "QA_Layer", "collection": "QA_Props",
               "collection_flags": {"holdout": true}, "material_override": "QA_Clay"}),
    );
    mcp.ok(
        "scene",
        json!({"view_layer_action": "set", "view_layer": "QA_Layer", "collection": "QA_Hidden",
               "collection_flags": {"exclude": true}}),
    );
    let bad_flag = mcp.call(
        "scene",
        json!({"view_layer_action": "set", "view_layer": "QA_Layer", "collection": "QA_Props",
               "collection_flags": {"visible": false}}),
    );
    assert!(
        bad_flag.error && bad_flag.text.contains("indirect_only"),
        "{}",
        bad_flag.text
    );
    mcp.ok(
        "scene",
        json!({"view_layer_action": "activate", "view_layer": "QA_Layer"}),
    );
    let listed = mcp.ok("scene", json!({"view_layer_action": "list"}));
    assert_eq!(listed.data["active"], "QA_Layer", "{}", listed.text);
    let layers = listed.data["view_layers"].as_array().unwrap();
    assert_eq!(layers.len(), 2, "{}", listed.text);
    let qa = layers.iter().find(|l| l["name"] == "QA_Layer").unwrap();
    assert_eq!(qa["material_override"], "QA_Clay");
    let flags = |name: &str| {
        qa["collections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} missing: {}", listed.text))
    };
    assert_eq!(flags("QA_Props")["holdout"], true);
    assert_eq!(flags("QA_Props")["exclude"], false);
    assert_eq!(flags("QA_Hidden")["exclude"], true);
    let first = layers.iter().find(|l| l["name"] == original).unwrap();
    assert_eq!(first["material_override"], Value::Null);
    assert!(
        first["collections"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["exclude"] == false && c["holdout"] == false),
        "{}",
        listed.text
    );
    mcp.ok(
        "scene",
        json!({"view_layer_action": "activate", "view_layer": original}),
    );
    mcp.ok(
        "scene",
        json!({"view_layer_action": "delete", "view_layer": "QA_Layer"}),
    );
    let after = mcp.ok("scene", json!({"view_layer_action": "list"}));
    assert_eq!(after.data["active"], json!(original), "{}", after.text);
    assert_eq!(after.data["view_layers"].as_array().unwrap().len(), 1);
    let last = mcp.call(
        "scene",
        json!({"view_layer_action": "delete", "view_layer": original}),
    );
    assert!(
        last.error && last.text.contains("only view layer"),
        "{}",
        last.text
    );

    // Saved viewpoints: save, disturb everything, load, compare exactly.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "camera", "name": "QA_Cam",
               "location": [6.5, -5.25, 3.75], "rotation": [68.0, 0.0, 49.5]}),
    );
    mcp.ok(
        "set",
        json!({"target": "scene", "values": {
            "camera": "QA_Cam", "render.resolution_x": 640, "render.resolution_y": 360,
            "view_settings.exposure": 0.5}}),
    );
    mcp.ok(
        "set",
        json!({"target": "object:QA_Cam", "values": {
            "data.lens": 35.0, "data.shift_x": 0.125, "data.clip_end": 250.0,
            "data.dof.use_dof": true, "data.dof.focus_distance": 4.5}}),
    );
    let saved = mcp.ok(
        "stage",
        json!({"viewpoint_action": "save", "viewpoint": "Hero_A"}),
    );
    let hero = saved.data["viewpoints"]["Hero_A"].clone();
    assert_eq!(hero["camera"], "QA_Cam", "{}", saved.text);
    assert_eq!(hero["resolution_x"], 640);
    assert_eq!(hero["lens"], 35.0);
    let matrix = hero["matrix_world"].clone();
    mcp.ok(
        "object",
        json!({"action": "transform", "objects": ["QA_Cam"],
               "location": [-2.0, 3.0, 9.0], "rotation": [10.0, 20.0, 30.0]}),
    );
    mcp.ok(
        "set",
        json!({"target": "scene", "values": {
            "render.resolution_x": 1024, "render.resolution_y": 1024,
            "view_settings.exposure": -1.0}}),
    );
    mcp.ok(
        "set",
        json!({"target": "object:QA_Cam", "values": {"data.lens": 85.0, "data.shift_x": 0.0,
               "data.dof.use_dof": false}}),
    );
    let listed = mcp.ok("stage", json!({"viewpoint_action": "list"}));
    assert!(listed.text.contains("Hero_A"), "{}", listed.text);
    let loaded = mcp.ok(
        "stage",
        json!({"viewpoint_action": "load", "viewpoint": "Hero_A"}),
    );
    assert!(
        loaded.text.contains("Loaded viewpoint Hero_A"),
        "{}",
        loaded.text
    );
    let check = mcp.ok(
        "exec",
        json!({"read_only": true, "code": format!(
            "o = D.objects['QA_Cam']\nexp = {matrix}\nerr = max(abs(o.matrix_world[i][j] - exp[i][j]) for i in range(4) for j in range(4))\n\
             (err < 1e-6, C.scene.camera.name, C.scene.render.resolution_x, C.scene.render.resolution_y, \
             o.data.lens, round(o.data.shift_x, 6), o.data.clip_end, o.data.dof.use_dof, \
             round(o.data.dof.focus_distance, 6), C.scene.view_settings.exposure)"
        )}),
    );
    assert!(
        check
            .text
            .contains("(True, 'QA_Cam', 640, 360, 35.0, 0.125, 250.0, True, 4.5, 0.5)"),
        "{}",
        check.text
    );
    let missing = mcp.call(
        "stage",
        json!({"viewpoint_action": "load", "viewpoint": "Nope"}),
    );
    assert!(
        missing.error && missing.text.contains("Hero_A"),
        "{}",
        missing.text
    );

    // Atomic checkpoint over an existing file, then a cold reopen.
    let dir = std::env::temp_dir().join(format!("bmcp_e2e_atomic_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("checkpoint.blend");
    std::fs::write(&path, b"an older checkpoint").unwrap();
    let path_str = path.to_str().unwrap();
    mcp.ok(
        "exec",
        json!({"code": "C.preferences.filepaths.save_version = 1"}),
    );
    let saved = mcp.ok(
        "file",
        json!({"action": "save_copy", "path": path_str, "atomic": true}),
    );
    assert_eq!(saved.data["atomic"], true, "{}", saved.text);
    let bytes = std::fs::read(&path).unwrap();
    // Plain, or zstd-compressed when Blender's preferences compress files.
    assert!(
        bytes.starts_with(b"BLENDER") || bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]),
        "{}",
        saved.text
    );
    assert!(
        saved.data["header"]
            .as_str()
            .unwrap()
            .starts_with("BLENDER"),
        "{}",
        saved.text
    );
    assert_eq!(saved.data["size_bytes"], bytes.len());
    let leftovers: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "checkpoint.blend" && n != "checkpoint.blend1")
        .collect();
    assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    assert_eq!(
        std::fs::read(dir.join("checkpoint.blend1")).unwrap(),
        b"an older checkpoint"
    );
    let info = mcp.ok("file", json!({}));
    assert!(info.text.contains("<never saved>"), "{}", info.text);

    let counts = mcp.ok(
        "exec",
        json!({"read_only": true, "code": "(len(D.objects), len(C.scene.objects), C.scene.render.engine)"}),
    );
    let validated = mcp.ok(
        "file",
        json!({"action": "validate", "path": path_str, "cold_reopen": true}),
    );
    let report = &validated.data;
    assert_eq!(report["valid"], true, "{}", validated.text);
    assert_eq!(report["sha256"], saved.data["sha256"]);
    assert_eq!(report["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(report["header"], saved.data["header"]);
    let cold = &report["cold_reopen"];
    assert_eq!(cold["active_camera"], "QA_Cam", "{}", validated.text);
    assert_eq!(cold["missing_images"], 0);
    assert!(
        counts.text.contains(&format!(
            "({}, {}, '{}')",
            cold["objects"],
            cold["scene_objects"],
            cold["engine"].as_str().unwrap()
        )),
        "live {} vs cold {}",
        counts.text,
        validated.text
    );

    println!("{}", validated.text);

    // save_as atomic adopts the path; validate then defaults to that file.
    let working = dir.join("working.blend");
    let adopted = mcp.ok(
        "file",
        json!({"action": "save_as", "path": working.to_str().unwrap(), "atomic": true}),
    );
    assert_eq!(adopted.data["atomic"], true, "{}", adopted.text);
    let info = mcp.ok("file", json!({}));
    assert!(
        info.text.contains("working.blend") && info.text.contains("unsaved changes: no"),
        "{}",
        info.text
    );
    let current = mcp.ok("file", json!({"action": "validate"}));
    assert_eq!(current.data["valid"], true, "{}", current.text);
    assert_eq!(current.data["sha256"].as_str().unwrap().len(), 64);

    // A damaged file is reported, not opened.
    let broken = dir.join("broken.blend");
    std::fs::write(&broken, b"not a blend file").unwrap();
    let bad = mcp.ok(
        "file",
        json!({"action": "validate", "path": broken.to_str().unwrap(), "cold_reopen": true}),
    );
    assert_eq!(bad.data["valid"], false, "{}", bad.text);

    // A save that cannot be put in place fails cleanly: the target is left
    // as it was and no temporary file remains.
    let occupied = dir.join("occupied.blend");
    std::fs::create_dir(&occupied).unwrap();
    std::fs::write(occupied.join("keep.txt"), b"keep").unwrap();
    let refused = mcp.call(
        "file",
        json!({"action": "save_copy", "path": occupied.to_str().unwrap(), "atomic": true}),
    );
    assert!(refused.error, "{}", refused.text);
    assert_eq!(std::fs::read(occupied.join("keep.txt")).unwrap(), b"keep");
    let stray: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp."))
        .collect();
    assert!(stray.is_empty(), "temporary files left: {stray:?}");

    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

/// The instance file a bridge writes, where dirs::data_local_dir puts it.
fn instance_file(pid: u32) -> std::path::PathBuf {
    let home = || std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME is set"));
    let base = if cfg!(windows) {
        std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA is set"))
    } else if cfg!(target_os = "macos") {
        home().join("Library/Application Support")
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join(".local/share"))
    };
    base.join("rust-blender-mcp")
        .join("instances")
        .join(format!("{pid}.json"))
}

#[test]
#[ignore = "needs Blender installed"]
fn tcp_remote_bridge_and_deterministic_scatter() {
    // A headless Blender that also listens on TCP, on any free port.
    let mut host = Mcp::start_with(&["--tcp-listen", "127.0.0.1:0"]);
    let launched = host.ok("session", json!({"action": "launch", "headless": true}));
    let pid: u32 = launched
        .text
        .split("pid ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no pid in {}", launched.text));
    assert!(
        launched.text.contains("also on tcp 127.0.0.1:"),
        "{}",
        launched.text
    );

    // Part A: deterministic scattering.
    host.ok(
        "object",
        json!({"action": "create", "kind": "plane", "name": "Ground", "options": {"size": 10}}),
    );
    host.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "Road", "options": {"size": 2}}),
    );
    host.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "Prop", "options": {"size": 0.3},
               "location": [20, 0, 0]}),
    );
    let args = json!({"action": "scatter", "objects": ["Prop"], "surface": ["Ground"],
                      "exclude": ["Road"], "count": 15, "seed": 123, "min_spacing": 0.5,
                      "scale_range": [0.8, 1.2]});
    let first = host.ok("object", args.clone());
    let data = &first.data;
    assert_eq!(data["placed"], 15, "{}\n{data}", first.text);
    assert_eq!(data["collection"], "Scatter", "{data}");
    assert_eq!(data["linked"], true, "{data}");
    assert!(data["rejected"]["total"].is_u64(), "{data}");
    let instances = data["instances"].as_array().expect("instances are listed");
    assert_eq!(instances.len(), 15);
    let points: Vec<[f64; 3]> = instances
        .iter()
        .map(|i| {
            let l = i["location"].as_array().unwrap();
            [0, 1, 2].map(|k| l[k].as_f64().unwrap())
        })
        .collect();
    for (i, p) in points.iter().enumerate() {
        assert!(p[2].abs() < 1e-9, "not on Ground: {p:?}");
        assert!(
            p[0].abs() <= 5.0 + 1e-9 && p[1].abs() <= 5.0 + 1e-9,
            "off Ground: {p:?}"
        );
        assert!(
            p[0].abs() >= 1.0 - 1e-9 || p[1].abs() >= 1.0 - 1e-9,
            "inside Road: {p:?}"
        );
        let s = instances[i]["scale"].as_f64().unwrap();
        assert!((0.8..=1.2).contains(&s), "scale {s}");
        for q in &points[i + 1..] {
            let d = ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2)).sqrt();
            assert!(d >= 0.5 - 1e-9, "{p:?} and {q:?} are {d} apart");
        }
    }
    // The copies really are in Blender, sharing one mesh, on the ground.
    let shared = host.ok(
        "exec",
        json!({"code": "objs = D.collections['Scatter'].objects\n(D.objects['Prop'].data.users, len(objs), len({o.data.name for o in objs}), max(abs(o.matrix_world.translation.z) for o in objs) < 1e-5)",
               "read_only": true}),
    );
    assert!(shared.text.contains("(16, 15, 1, True)"), "{}", shared.text);

    // Same seed, same scene: same placement.
    let mut again_args = args.clone();
    again_args["collection"] = json!("Scatter2");
    let again = host.ok("object", again_args);
    let strip = |v: &Value| -> Vec<Value> {
        v["instances"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| json!([i["location"], i["yaw"], i["scale"]]))
            .collect()
    };
    assert_eq!(strip(&first.data), strip(&again.data));
    let mut other_args = args.clone();
    other_args["seed"] = json!(124);
    other_args["collection"] = json!("Scatter3");
    let other = host.ok("object", other_args);
    assert_ne!(strip(&first.data), strip(&other.data));
    let bad = host.call(
        "object",
        json!({"action": "scatter", "objects": ["Prop"], "count": 3}),
    );
    assert!(bad.error && bad.text.contains("surface"), "{}", bad.text);

    // Part B: a second server reaching the same Blender over TCP only.
    let info: Value = serde_json::from_slice(
        &std::fs::read(instance_file(pid)).expect("instance file is readable"),
    )
    .unwrap();
    let tcp = info["tcp"].as_str().expect("tcp address is recorded");
    let token = info["token"].as_str().unwrap();
    assert!(
        tcp.starts_with("127.0.0.1:") && !tcp.ends_with(":0"),
        "{tcp}"
    );

    let mut intruder = Mcp::start_with(&["--connect", tcp, "--token", "not-the-token"]);
    let refused = intruder.call("scene", json!({}));
    assert!(
        refused.error && refused.text.contains("bad token"),
        "{}",
        refused.text
    );
    drop(intruder);

    // A peer that announces a huge frame before authenticating is cut off at
    // once, and the bridge keeps serving the next client.
    {
        use std::io::{Read, Write};
        let mut raw = std::net::TcpStream::connect(tcp).unwrap();
        raw.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        raw.write_all(&0x1FFF_FFFFu32.to_le_bytes()).unwrap();
        match raw.read(&mut [0u8; 16]) {
            Ok(0) => {}
            Err(e)
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) => {}
            other => panic!("the bridge kept an oversized pre-auth frame open: {other:?}"),
        }
    }

    let mut remote = Mcp::start_with(&["--connect", tcp, "--token", token]);
    let seen = remote.ok("scene", json!({}));
    assert!(
        seen.text.contains("Ground") && seen.text.contains("Prop"),
        "{}",
        seen.text
    );
    let made = remote.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "TCP_Cube", "location": [0, 0, 3]}),
    );
    assert!(made.text.contains("TCP_Cube"), "{}", made.text);
    // Background renders and asset imports need a disk shared with Blender.
    let remote_render = remote.call("render", json!({"action": "start"}));
    assert!(
        remote_render.error && remote_render.text.contains("share a disk"),
        "{}",
        remote_render.text
    );
    let listed = remote.ok("session", json!({"action": "list"}));
    assert!(
        listed.text.contains(&format!("pid {pid}")) && listed.text.contains("remote tcp"),
        "{}",
        listed.text
    );
    let launch = remote.call("session", json!({"action": "launch", "headless": true}));
    assert!(
        launch.error && launch.text.contains("remote"),
        "{}",
        launch.text
    );
    let scattered = remote.ok(
        "object",
        json!({"action": "scatter", "objects": ["Prop"], "surface": ["Ground"], "count": 3,
               "collection": "RemoteScatter", "linked": false}),
    );
    assert_eq!(scattered.data["placed"], 3, "{}", scattered.text);
    assert_eq!(scattered.data["linked"], false);
    drop(remote);

    // The local connection is untouched and sees what came over TCP.
    let after = host.ok("scene", json!({}));
    assert!(after.text.contains("TCP_Cube"), "{}", after.text);
    host.ok("session", json!({"action": "close"}));
    assert!(!instance_file(pid).exists());
}

#[test]
#[ignore = "needs Blender installed"]
fn set_geometry_keeps_uvs_assigns_the_material_and_refuses_shape_keys() {
    let mut mcp = Mcp::start_with(&["--factory-startup"]);
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok(
        "exec",
        json!({"code": "for n in ('G_Old', 'G_New'):\n    D.materials.new(n)\n\
bpy.ops.mesh.primitive_cube_add()\nC.object.name = 'G_Mesh'\nC.object.data.materials.append(D.materials['G_Old'])\n\
bpy.ops.mesh.primitive_cube_add()\nC.object.name = 'G_Keys'\nC.object.shape_key_add(name='Basis')"}),
    );
    // The second face repeats the first: validation removes it, and the
    // other faces keep their UVs.
    let quad = json!([[0, 0, 0], [1, 0, 0], [1, 1, 0], [0, 1, 0]]);
    let set = |object: &str| {
        json!({"op": "set_geometry", "objects": [object], "verts": quad,
               "faces": [[0, 1, 2], [1, 2, 0], [0, 2, 3]], "material": "G_New",
               "uvs": [[0, 0], [1, 0], [1, 1], [1, 0], [1, 1], [0, 0], [0, 0], [1, 1], [0, 1]]})
    };
    let out = mcp.ok("mesh_edit", set("G_Mesh"));
    assert!(out.text.contains("2 faces"), "{}", out.text);
    let state = mcp.ok(
        "exec",
        json!({"code": "m = D.objects['G_Mesh'].data\n\
print('STATE', {m.materials[p.material_index].name for p in m.polygons}, [[int(x) for x in u.vector] for u in m.uv_layers.active.uv])",
               "read_only": true}),
    );
    assert!(
        state
            .text
            .contains("STATE {'G_New'} [[0, 0], [1, 0], [1, 1], [0, 0], [1, 1], [0, 1]]"),
        "{}",
        state.text
    );
    let keys = mcp.call("mesh_edit", set("G_Keys"));
    assert!(
        keys.error && keys.text.contains("has shape keys"),
        "{}",
        keys.text
    );
    mcp.ok("session", json!({"action": "close"}));
}

/// A collection kept in the view layer below an excluded one is exported.
#[test]
#[ignore = "needs Blender installed"]
fn export_counts_a_kept_collection_below_an_excluded_one() {
    let mut mcp = Mcp::start_with(&["--factory-startup"]);
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok(
        "exec",
        json!({"code": "for o in list(D.objects):\n    D.objects.remove(o)\n\
p, k = D.collections.new('K_Parent'), D.collections.new('K_Child')\n\
C.scene.collection.children.link(p)\np.children.link(k)\n\
for c, n in ((p, 'K_Out'), (k, 'K_In')):\n    bpy.ops.mesh.primitive_cube_add()\n    o = C.object\n    o.name = n\n    \
for u in list(o.users_collection):\n        u.objects.unlink(o)\n    c.objects.link(o)\n\
lc = C.view_layer.layer_collection.children['K_Parent']\nlc.exclude = True\nlc.children['K_Child'].exclude = False"}),
    );
    let path = std::env::temp_dir().join(format!("bmcp_e2e_kept_{}.obj", std::process::id()));
    let out = mcp.ok(
        "file",
        json!({"action": "export", "path": path.to_string_lossy(), "verify_reimport": true}),
    );
    assert_eq!(out.data["objects"], 1, "{}", out.text);
    assert_eq!(out.data["left_out"][0]["name"], "K_Out", "{}", out.text);
    assert_eq!(out.data["verify"]["parity"], true, "{}", out.text);
    std::fs::remove_file(&path).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn export_reports_the_objects_a_format_leaves_out() {
    let mut mcp = Mcp::start_with(&["--factory-startup"]);
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok(
        "exec",
        json!({"code": "for o in list(D.objects):\n    D.objects.remove(o)\n\
bpy.ops.mesh.primitive_cube_add()\nC.object.name = 'L_Cube'\n\
bpy.ops.mesh.primitive_uv_sphere_add(location=(3, 0, 0))\nC.object.name = 'L_Hidden'\n\
bpy.ops.mesh.primitive_cube_add(location=(6, 0, 0))\nC.object.name = 'L_NoRender'\nC.object.hide_render = True\n\
bpy.ops.mesh.primitive_cube_add(location=(9, 0, 0))\nC.object.name = 'L_Excluded'\n\
o = C.object\nc = D.collections.new('L_Off')\nC.scene.collection.children.link(c)\n\
for u in list(o.users_collection):\n    u.objects.unlink(o)\n\
c.objects.link(o)\nC.view_layer.layer_collection.children['L_Off'].exclude = True"}),
    );
    mcp.ok(
        "object",
        json!({"action": "visibility", "objects": ["L_Hidden"], "options": {"viewport": false}}),
    );
    let dir = std::env::temp_dir();
    let id = std::process::id();
    // (format, objects written, objects left out)
    let cases = [
        ("glb", 4, json!([])),
        (
            "fbx",
            3,
            json!([["L_Excluded", "in an excluded collection"]]),
        ),
        (
            "obj",
            2,
            json!([
                ["L_Hidden", "hidden in the viewport"],
                ["L_Excluded", "in an excluded collection"]
            ]),
        ),
        (
            "stl",
            2,
            json!([
                ["L_NoRender", "hidden from renders"],
                ["L_Excluded", "in an excluded collection"]
            ]),
        ),
    ];
    for (ext, written, left_out) in cases {
        let path = dir.join(format!("bmcp_e2e_left_out_{id}.{ext}"));
        let out = mcp.ok(
            "file",
            json!({"action": "export", "path": path.to_string_lossy(), "verify_reimport": true}),
        );
        assert_eq!(out.data["objects"], written, "{ext}: {}", out.text);
        let reported: Vec<Value> = out.data["left_out"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| json!([o["name"], o["reason"]]))
            .collect();
        assert_eq!(json!(reported), left_out, "{ext}: {}", out.text);
        assert_eq!(out.data["verify"]["parity"], true, "{ext}: {}", out.text);
        if written < 4 {
            assert!(out.text.contains("leaves out"), "{ext}: {}", out.text);
        }
        std::fs::remove_file(&path).unwrap();
    }
    // Only skipped objects asked for: nothing would be written.
    let path = dir.join(format!("bmcp_e2e_left_out_{id}.obj"));
    let none = mcp.call(
        "file",
        json!({"action": "export", "path": path.to_string_lossy(), "objects": ["L_Hidden"]}),
    );
    assert!(
        none.error && none.text.contains("nothing to export") && none.text.contains("L_Hidden"),
        "{}",
        none.text
    );
    assert!(!path.exists());
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn qa_regressions_read_only_exec_slots_parent_animation_and_shared_meshes() {
    let mut mcp = Mcp::start();
    let launched = mcp.ok("session", json!({"action": "launch", "headless": true}));
    let pid = launched.data["pid"].as_u64().expect("pid").to_string();
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "QA_A"}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "QA_B", "location": [4, 0, 0]}),
    );

    // exec's own read_only flag does not make it harmless: a read-only server refuses it.
    let mut read_only = Mcp::start_with(&["--read-only", "--pid", &pid]);
    for flag in [true, false] {
        let denied = read_only.call(
            "exec",
            json!({"code": "D.objects.remove(D.objects['QA_B'])", "read_only": flag}),
        );
        assert!(
            denied.error && denied.text.contains("read-only"),
            "{flag}: {}",
            denied.text
        );
    }
    let still = mcp.ok(
        "exec",
        json!({"code": "'QA_B' in D.objects", "read_only": true}),
    );
    assert!(still.text.contains("True"), "{}", still.text);
    drop(read_only);

    // Parenting without a parent is an error, not a silent unparent.
    mcp.ok(
        "object",
        json!({"action": "parent", "objects": ["QA_B"], "parent": "QA_A"}),
    );
    let forgotten = mcp.call("object", json!({"action": "parent", "objects": ["QA_B"]}));
    assert!(
        forgotten.error && forgotten.text.contains("parent needs parent"),
        "{}",
        forgotten.text
    );
    let still_parented = mcp.ok(
        "exec",
        json!({"code": "D.objects['QA_B'].parent.name", "read_only": true}),
    );
    assert!(
        still_parented.text.contains("QA_A"),
        "{}",
        still_parented.text
    );
    mcp.ok(
        "object",
        json!({"action": "parent", "objects": ["QA_B"], "parent": ""}),
    );

    // A huge material slot index is refused instead of looping.
    mcp.ok(
        "material",
        json!({"action": "set", "name": "QA_M", "objects": ["QA_A"]}),
    );
    let slot = mcp.call(
        "material",
        json!({"action": "assign", "name": "QA_M", "objects": ["QA_A"], "slot": 40000}),
    );
    assert!(
        slot.error && slot.text.contains("out of range"),
        "{}",
        slot.text
    );

    // Clearing animation also removes keys on the object's data.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "light", "name": "QA_Sun"}),
    );
    mcp.ok(
        "exec",
        json!({"code": "L = D.objects['QA_Sun'].data
L.energy = 5
L.keyframe_insert('energy', frame=1)
L.animation_data is not None"}),
    );
    mcp.ok(
        "animate",
        json!({"action": "clear", "target": "object:QA_Sun"}),
    );
    let cleared = mcp.ok(
        "exec",
        json!({"code": "D.objects['QA_Sun'].data.animation_data is None or D.objects['QA_Sun'].data.animation_data.action is None", "read_only": true}),
    );
    assert!(cleared.text.contains("True"), "{}", cleared.text);

    // Objects sharing one mesh are edited once.
    mcp.ok(
        "exec",
        json!({"code": "o = D.objects['QA_A'].copy()
o.name = 'QA_Linked'
C.collection.objects.link(o)
o.data.name"}),
    );
    let uv = mcp.ok(
        "uv",
        json!({"objects": ["QA_A", "QA_Linked"], "method": "transform", "scale": [2, 2]}),
    );
    assert!(uv.text.contains("shares mesh"), "{}", uv.text);
}

/// Black-box sweep: every action of every tool with no arguments, then each
/// tool with wrong or extreme ones. Nothing may crash Blender, hang, or come
/// back as a bridge bug, and the scene must still answer afterwards.
#[test]
#[ignore = "needs Blender installed"]
fn every_action_with_missing_or_hostile_arguments_fails_cleanly() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "Fuzz_Cube"}),
    );

    let listing = mcp.request("tools/list", json!({}));
    let tools = listing["result"]["tools"].as_array().unwrap().clone();

    // Actions that would replace the scene, close the session or start renders.
    let skip = |tool: &str, key: &str, value: &str| match (tool, key, value) {
        ("session", ..) | ("undo", ..) | ("batch", ..) => true,
        ("render", "action", "run" | "start") => true,
        ("file", "action", "new" | "open" | "save_as" | "save_copy" | "save" | "export") => true,
        ("scene", ..) | ("bake", ..) => false,
        _ => false,
    };

    let mut calls: Vec<(String, Value)> = Vec::new();
    for tool in &tools {
        let name = tool["name"].as_str().unwrap().to_string();
        let schema = &tool["inputSchema"];
        let mut payloads = vec![
            json!({}),
            json!({"action": "zzz", "op": "zzz", "method": "zzz"}),
            json!({"objects": [""], "target": "", "path": ""}),
            json!({"objects": 5, "target": 5, "count": "many"}),
            json!({"objects": null, "options": null, "action": null}),
            json!({"count": 18446744073709551615u64, "limit": -3, "segments": 4294967296u64,
                   "slot": 99999999, "size": 1e308, "samples": -1, "levels": 99}),
            json!({"path": "Z:/no/such/dir/\u{0}x.blend", "output": "?:*<>|"}),
        ];
        // Each declared action with nothing else.
        for key in [
            "action",
            "op",
            "method",
            "view_layer_action",
            "viewpoint_action",
        ] {
            let Some(prop) = schema["properties"].get(key) else {
                continue;
            };
            let values: Vec<String> = match prop.get("$ref").and_then(Value::as_str) {
                Some(r) => schema["$defs"][r.trim_start_matches("#/$defs/")]["enum"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
                None => prop["enum"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
            };
            for value in values {
                if !skip(&name, key, &value) {
                    payloads.push(json!({ key: value }));
                }
            }
        }
        if matches!(name.as_str(), "session" | "undo" | "batch") {
            continue;
        }
        for p in payloads {
            calls.push((name.clone(), p));
        }
    }
    assert!(calls.len() > 150, "only {} calls generated", calls.len());

    let mut rejected = 0;
    for (tool, args) in &calls {
        let reply = mcp.request("tools/call", json!({"name": tool, "arguments": args}));
        let text = reply.to_string();
        if reply.get("error").is_some() || reply["result"]["isError"] == true {
            rejected += 1;
        }
        assert!(
            !text.contains("bridge bug") && !text.contains("panicked"),
            "{tool} {args}: {text}"
        );
        // Either a protocol-level rejection or a normal result, never silence.
        assert!(
            reply.get("error").is_some() || reply.get("result").is_some(),
            "{tool} {args}: {text}"
        );
    }

    assert!(
        rejected * 2 > calls.len(),
        "only {rejected} of {} hostile calls were refused",
        calls.len()
    );
    // Still alive, and the scene is as it was.
    let scene = mcp.ok("scene", json!({}));
    assert!(scene.text.contains("Fuzz_Cube"), "{}", scene.text);
    let sum = mcp.ok("exec", json!({"code": "1 + 1", "read_only": true}));
    assert!(sum.text.contains('2'), "{}", sum.text);
}

/// Many calls sent without waiting for answers: each reply carries the id of
/// its own request, nothing is lost or run twice, and they run one at a time
/// in Blender in the order they arrived.
#[test]
#[ignore = "needs Blender installed"]
fn pipelined_requests_are_all_answered_in_order() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    let mut ids = Vec::new();
    for n in 0..40u64 {
        let id = 10_000 + n;
        ids.push(id);
        // Alternate a read and a scene change, each stamping a counter.
        let (tool, args) = if n % 2 == 0 {
            (
                "exec",
                json!({"code": format!("D.scenes[0]['seq'] = D.scenes[0].get('seq', '') + '{n},'\n{n}"), "label": "seq"}),
            )
        } else {
            ("scene", json!({}))
        };
        mcp.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                         "params": {"name": tool, "arguments": args}}));
    }
    let mut seen = std::collections::HashMap::new();
    while seen.len() < ids.len() {
        let reply = mcp
            .replies
            .recv_timeout(Duration::from_secs(120))
            .expect("every pipelined call is answered");
        if let Some(id) = reply["id"].as_u64()
            && ids.contains(&id)
        {
            assert!(reply["result"]["isError"] != true, "{id}: {reply}");
            assert!(seen.insert(id, reply).is_none(), "{id} answered twice");
        }
    }
    let order = mcp.ok(
        "exec",
        json!({"code": "D.scenes[0]['seq']", "read_only": true}),
    );
    // The reply reads `=> '0,2,4,'`: the stamps are the quoted part.
    let stamped: Vec<u32> = order
        .text
        .split('\'')
        .nth(1)
        .expect("a quoted value")
        .split(',')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().expect("a stamp"))
        .collect();
    let expected: Vec<u32> = (0..40).step_by(2).collect();
    assert_eq!(stamped, expected, "{}", order.text);
}

#[test]
#[ignore = "needs Blender installed"]
fn render_settings_and_configure_read_validate_apply_and_roll_back() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    let all = mcp.ok("render", json!({"action": "settings"}));
    let s = &all.data["settings"];
    for group in [
        "engine",
        "device",
        "frame",
        "resolution",
        "region",
        "output",
        "sampling",
        "denoise",
        "light_paths",
        "color",
        "passes",
    ] {
        assert!(s.get(group).is_some(), "{group} missing: {}", all.text);
    }
    assert!(s["engine"]["engines"].as_array().unwrap().len() >= 2);

    let only = mcp.ok(
        "render",
        json!({"action": "settings", "fields": ["sampling"]}),
    );
    assert_eq!(only.data["settings"].as_object().unwrap().len(), 1);
    let bad = mcp.call("render", json!({"action": "settings", "fields": ["nope"]}));
    assert!(bad.error && bad.text.contains("Groups:"), "{}", bad.text);

    let done = mcp.ok(
        "render",
        json!({
            "action": "configure", "engine": "CYCLES", "samples": 24, "denoise": false,
            "adaptive_threshold": 0.02, "time_limit": 30.0, "max_bounces": 6,
            "resolution": [320, 180], "percentage": 50,
            "region": [0.25, 0.25, 0.75, 0.75],
            "view_transform": "Standard", "exposure": 0.5, "frames": [1, 12, 2],
            "film_transparent": true,
            "settings": {"cycles.use_adaptive_sampling": true}
        }),
    );
    let e = &done.data["effective"];
    assert_eq!(e["engine"]["engine"], "CYCLES", "{}", done.text);
    assert_eq!(e["sampling"]["samples"], 24);
    assert_eq!(e["sampling"]["time_limit"], 30.0);
    assert_eq!(e["denoise"]["use_denoising"], false);
    assert_eq!(e["light_paths"]["max_bounces"], 6);
    assert_eq!(e["resolution"]["effective"], json!([160, 90]));
    assert_eq!(e["region"]["enabled"], true);
    assert_eq!(e["region"]["rect"], json!([0.25, 0.25, 0.75, 0.75]));
    assert_eq!(e["color"]["view_transform"], "Standard");
    assert_eq!(e["frame"]["frame_end"], 12);
    assert_eq!(e["frame"]["frame_step"], 2);
    assert_eq!(e["output"]["film_transparent"], true);
    assert!(done.data["changed"].as_u64().unwrap() >= 8, "{}", done.text);
    assert!(done.data["unsupported"].as_array().unwrap().is_empty());

    // Clearing the region, and an option the engine has no equivalent for.
    let cleared = mcp.ok(
        "render",
        json!({"action": "configure", "engine": "workbench", "samples": 8, "region": [0, 0, 1, 1]}),
    );
    assert_eq!(cleared.data["effective"]["region"]["enabled"], false);
    assert_eq!(
        cleared.data["effective"]["engine"]["engine"],
        "BLENDER_WORKBENCH"
    );
    assert_eq!(
        cleared.data["unsupported"].as_array().unwrap().len(),
        1,
        "{}",
        cleared.text
    );

    // A Cycles-only option while another engine is active is kept, with a warning.
    let warned = mcp.ok("render", json!({"action": "configure", "max_bounces": 4}));
    assert!(
        warned.data["warnings"].to_string().contains("no effect"),
        "{}",
        warned.text
    );

    // Bad input is refused with the valid choices, and nothing half-applies.
    let before = mcp.ok("render", json!({"action": "settings"})).data["settings"].clone();
    for args in [
        json!({"action": "configure", "view_transform": "Nonexistent", "exposure": 2.0}),
        json!({"action": "configure", "samples": 0}),
        json!({"action": "configure", "resolution": [2, 2]}),
        json!({"action": "configure", "region": [0.8, 0.2, 0.2, 0.8]}),
        json!({"action": "configure", "camera": "Nope"}),
        json!({"action": "configure", "device": "TOASTER"}),
        json!({"action": "configure", "settings": {"cycles.nope": 1}}),
        json!({"action": "configure"}),
    ] {
        let out = mcp.call("render", args.clone());
        assert!(out.error, "{args} should be refused: {}", out.text);
    }
    let after = mcp.ok("render", json!({"action": "settings"})).data["settings"].clone();
    assert_eq!(before, after, "a refused configure changed something");
    let vt = mcp.call(
        "render",
        json!({"action": "configure", "view_transform": "Nonexistent"}),
    );
    assert!(vt.text.contains("Standard"), "{}", vt.text);

    // One undo step, and usable inside an atomic batch next to scene edits.
    let batch = mcp.ok(
        "batch",
        json!({"steps": [
            {"op": "render", "args": {"action": "configure", "engine": "CYCLES", "samples": 7}},
            {"op": "object", "args": {"action": "create", "kind": "cube", "name": "Cfg_Cube"}},
            {"op": "render", "args": {"action": "settings", "fields": ["sampling"]}}
        ]}),
    );
    assert!(batch.text.contains("committed"), "{}", batch.text);
    let now = mcp.ok(
        "render",
        json!({"action": "settings", "fields": ["sampling"]}),
    );
    assert_eq!(now.data["settings"]["sampling"]["samples"], 7);
    let refused = mcp.call(
        "batch",
        json!({"dry_run": true, "steps": [{"op": "render", "args": {"action": "run"}}]}),
    );
    assert!(
        refused.error && refused.text.contains("settings"),
        "{}",
        refused.text
    );
}

/// The uv audit reports every UV overlap with area, however small the
/// total UV area: between islands and inside one, including exact,
/// mirrored and folded copies. Touching islands are clean. Stacked copies
/// get an advisory note that stacking can be deliberate, never an
/// exemption.
#[test]
#[ignore = "needs Blender installed"]
fn uv_audit_reports_every_overlap_including_stacked_copies() {
    let mut mcp = Mcp::start();
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    // Quad i spans (u0, v0)-(u1, v1) in UV; it shares the previous quad's
    // edge (one island) when i is in `joined`. `at` places its corners in
    // 3D, which decides how Blender splits it into triangles.
    mcp.ok(
        "exec",
        json!({"code": r#"
def obj(name, squares, joined=(), uvs=None, at=None):
    pts, faces, corner_uvs, right = [], [], [], None
    for i, (u0, v0, u1, v1) in enumerate(squares):
        if i in joined:
            a, d = right
        else:
            pts += [(2 * i, 0, 0), (2 * i, 1, 0)]
            a, d = len(pts) - 2, len(pts) - 1
        pts += [(2 * i + 1, 0, 0), (2 * i + 1, 1, 0)]
        b, c = len(pts) - 2, len(pts) - 1
        faces.append((a, b, c, d))
        corner_uvs += [(u0, v0), (u1, v0), (u1, v1), (u0, v1)]
        right = (b, c)
    if at:
        for face, corners in at.items():
            for v, p in zip(faces[face], corners):
                pts[v] = p
    me = D.meshes.new(name)
    me.from_pydata(pts, [], faces)
    me.update()
    layer = me.uv_layers.new(name='UVMap')
    for i, uv in enumerate(uvs or corner_uvs):
        layer.data[i].uv = uv
    C.scene.collection.objects.link(D.objects.new(name, me))
    return layer

# Two small squares sharing a 0.1 x 0.2 strip: 8% of the UV square in all.
obj('E2E_UvPartial', [(0.1, 0.1, 0.3, 0.3), (0.2, 0.1, 0.4, 0.3)])
# Edge to edge, corner to corner, and one edge 1e-7 inside its neighbour.
obj('E2E_UvTouch', [(0.1, 0.1, 0.3, 0.3), (0.3, 0.1, 0.5, 0.3),
                    (0.5, 0.3, 0.7, 0.5), (0.7 - 1e-7, 0.3, 0.9, 0.5)])
# A square and 64 copies of a strip narrower than the edge tolerance.
obj('E2E_UvThin', [(0, 0, 1, 1)] + [(0, 0, 2**-19, 1)] * 64)
# The strip first, inside the square.
obj('E2E_UvThinInside', [(0.5, 0.125, 0.5 + 2**-19, 0.875), (0, 0, 1, 1)])
# Strips as thin as float noise: only the total area can show them.
obj('E2E_UvHairline', [(0, 0, 1, 1)] + [(0, 0, 2**-22, 1)] * 512)
# Controls: one square filling the UV square, and one tiled 2 x 2.
obj('E2E_UvFull', [(0, 0, 1, 1)])
obj('E2E_UvTiled', [(0, 0, 2, 2)])
# Two copies of four texels of a 4K map, alone and beside a face without
# numbers, and a fold beside one.
tiny = (0, 0, 2**-11, 2**-11)
obj('E2E_UvTiny', [tiny, tiny])
for name, squares, joined in [('E2E_UvTinyDirty', [tiny, tiny, tiny], ()),
                              ('E2E_UvFoldDirty', [(0, 0, 0.25, 0.25), (0.25, 0, 0, 0.25), tiny], (1,))]:
    layer = obj(name, squares, joined=joined)
    for c in range(8, 12):
        layer.data[c].uv = (float('nan'), 0)
# Three copies of one square, the second mirrored onto the first.
obj('E2E_UvStacked', [(0.1, 0.1, 0.3, 0.3), (0.3, 0.1, 0.1, 0.3), (0.1, 0.1, 0.3, 0.3)])
# Two copies of a large square: 162% of the UV square in all.
obj('E2E_UvStackedBig', [(0.05, 0.05, 0.95, 0.95), (0.05, 0.05, 0.95, 0.95)])
# Eight copies of one square: 28 overlapping pairs, more than a list shows.
obj('E2E_UvCopies', [(0.1, 0.1, 0.3, 0.3)] * 8)
# Mirrored halves joined along the middle edge, folded onto each other.
obj('E2E_UvFolded', [(0.1, 0.1, 0.3, 0.3), (0.3, 0.1, 0.1, 0.3)], joined=(1,))
# An island folded twice over u 0-0.125, and an island over u 0-0.25.
obj('E2E_UvFoldVsRect', [(0, 0, 0.125, 0.5), (0.125, 0, 0, 0.5), (0, 0, 0.25, 0.5)], joined=(1,))
# Three quads flat, three piled on the third: four layers.
obj('E2E_UvPile', [(0, 0, 0.1, 0.1), (0.1, 0, 0.2, 0.1), (0.2, 0, 0.3, 0.1),
                   (0.3, 0, 0.2, 0.1), (0.2, 0, 0.3, 0.1), (0.3, 0, 0.2, 0.1)],
    joined=(1, 2, 3, 4, 5))
# Three copies, each 0.0004 to the right of the one before.
obj('E2E_UvNear', [(0.1, 0.1, 0.6, 0.6), (0.1004, 0.1, 0.6004, 0.6), (0.1008, 0.1, 0.6008, 0.6)])
# A square and a bow-tie quad on its right edge (one island), and a copy
# of the square. Either diagonal of the bow tie overlaps 1/64.
obj('E2E_UvBowTie', [(0, 0, 0.25, 0.25), (0, 0, 0, 0), (0, 0, 0.25, 0.25)], joined=(1,),
    uvs=[(0, 0), (0.25, 0), (0.25, 0.25), (0, 0.25),
         (0.25, 0), (0.5, 0.25), (0.5, 0), (0.25, 0.25),
         (0, 0), (0.25, 0), (0.25, 0.25), (0, 0.25)])
# Two separate faces with the same concave UV outline (reflex at corner 2).
# In 3D the first is the same dart (split on its valid 0-2 diagonal); the
# second has its reflex corner at 1, so Blender splits it on 1-3, which in
# UV fills the notch and doubles part of the face.
dart = [(0, 0), (0.5, 0), (0.125, 0.125), (0, 0.5)]
obj('E2E_UvConcave', [(0, 0, 0, 0), (0, 0, 0, 0)], uvs=dart + dart,
    at={0: [(x, y, 0) for x, y in dart],
        1: [(x + 2, y, 0) for x, y in dart[3:] + dart[:3]]})
# A copy of the first quad of an island whose second quad has no numbers.
dirty = obj('E2E_UvDirty', [(0.1, 0.1, 0.3, 0.3), (0.3, 0.1, 0.5, 0.3), (0.1, 0.1, 0.3, 0.3)], joined=(1,))
for c in (5, 6):
    dirty.data[c].uv = (float('nan'), 0.1)
# Thousands of triangles on one spot: more overlapping pairs than the check
# holds.
me = D.meshes.new('E2E_UvHeap')
n = 5000
me.from_pydata([(i, j, 0) for i in range(n) for j in range(3)], [],
               [(3 * i, 3 * i + 1, 3 * i + 2) for i in range(n)])
layer = me.uv_layers.new(name='UVMap')
for i in range(n):
    for j, uv in enumerate([(0.1, 0.1), (0.3, 0.1), (0.2, 0.3)]):
        layer.data[3 * i + j].uv = uv
C.scene.collection.objects.link(D.objects.new('E2E_UvHeap', me))
me = D.objects['E2E_UvConcave'].data
me.calc_loop_triangles()
[tuple(t.loops) for t in me.loop_triangles]
"#}),
    );
    let audit = |mcp: &mut Mcp, name: &str| {
        let out = mcp.ok("uv", json!({"objects": [name], "method": "audit"}));
        let entry = out.data["objects"][0].clone();
        assert_eq!(entry["object"], name, "{}", out.text);
        (out.text, entry)
    };
    let issues = |entry: &Value| -> Vec<String> {
        entry["issues"]
            .as_array()
            .unwrap_or_else(|| panic!("issues in {entry}"))
            .iter()
            .map(|i| i.as_str().unwrap().to_string())
            .collect()
    };
    let close = |v: &Value, want: f64| v.as_f64().is_some_and(|x| (x - want).abs() < 1e-6);
    // Island pairs and pairwise areas (to 1e-6) of a list, in order.
    let listed = |v: &Value, key: &str| -> Vec<(Value, f64)> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .map(|p| {
                        let area = p["pairwise_area"].as_f64().unwrap_or(f64::NAN);
                        (p[key].clone(), (area * 1e6).round() / 1e6)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    // Every case is checked before failing, so one run shows them all.
    let mut failed: Vec<String> = Vec::new();
    let mut expect = |ok: bool, what: &str, text: &str| {
        if !ok {
            failed.push(format!("{what}\n{text}"));
        }
    };
    let advisory = "stacked, mirrored or folded copies can be deliberate";

    // A real overlap, though the UVs cover only 8% of the square.
    let (text, e) = audit(&mut mcp, "E2E_UvPartial");
    let o = &e["uv_overlap"];
    expect(close(&e["coverage"], 0.08), "Partial: coverage", &text);
    expect(o["complete"] == true, "Partial: complete", &text);
    expect(o["valid_triangles"] == 4, "Partial: triangles", &text);
    expect(o["overlapping_pairs"] == 1, "Partial: 1 pair", &text);
    expect(
        o["self_overlapping_islands"] == 0,
        "Partial: no self",
        &text,
    );
    expect(
        close(&o["pairwise_overlap_area"], 0.02),
        "Partial: area",
        &text,
    );
    let pairs = listed(&o["pairs"], "islands");
    expect(
        pairs.len() == 1 && pairs[0].0 == json!([0, 1]) && (pairs[0].1 - 0.02).abs() < 1e-6,
        "Partial: pair list",
        &text,
    );
    expect(
        o["pairs_listed"] == 1 && o["pairs_truncated"] == false && o["list_limit"] == 20,
        "Partial: list not truncated",
        &text,
    );
    expect(
        !text.contains("list truncated"),
        "Partial: no truncation note",
        &text,
    );
    expect(
        issues(&e)
            == vec![
                "UV overlaps: 1 island pair(s); their pairwise overlap areas sum to 2% of the UV square"
                    .to_string(),
            ],
        "Partial: issue text",
        &text,
    );

    // Touching edges and corners are clean.
    let (text, e) = audit(&mut mcp, "E2E_UvTouch");
    let o = &e["uv_overlap"];
    expect(e["islands"] == 4, "Touch: islands", &text);
    expect(o["complete"] == true, "Touch: complete", &text);
    expect(o["overlapping_pairs"] == 0, "Touch: no pair", &text);
    expect(o["self_overlapping_islands"] == 0, "Touch: no self", &text);
    expect(o["pairwise_overlap_area"] == 0.0, "Touch: zero area", &text);
    expect(
        o["pairs"] == json!([]) && o["self_overlaps"] == json!([]),
        "Touch: empty lists",
        &text,
    );
    expect(issues(&e).is_empty(), "Touch: no issues", &text);
    expect(
        !text.contains("overlap") && !text.contains(advisory),
        "Touch: clean text",
        &text,
    );

    // Real stacks of faces thinner than the edge tolerance.
    let hint = "UV area above 1: tiling or overlaps".to_string();
    let strip = 2f64.powi(-19);
    let near = |v: &Value, want: f64| v.as_f64().is_some_and(|x| (x - want).abs() < want * 0.01);
    let (text, e) = audit(&mut mcp, "E2E_UvThin");
    let o = &e["uv_overlap"];
    expect(o["complete"] == true, "Thin: complete", &text);
    expect(o["overlapping_pairs"] == 2080, "Thin: every pair", &text);
    expect(
        near(&o["pairwise_overlap_area"], 2080.0 * strip),
        "Thin: area",
        &text,
    );
    expect(
        !issues(&e).contains(&hint),
        "Thin: explained, no area hint",
        &text,
    );
    let (text, e) = audit(&mut mcp, "E2E_UvThinInside");
    let o = &e["uv_overlap"];
    expect(o["overlapping_pairs"] == 1, "ThinInside: pair", &text);
    expect(
        near(&o["pairs"][0]["pairwise_area"], 0.75 * strip),
        "ThinInside: area",
        &text,
    );

    // Area above 1 inside the square that no found overlap explains keeps
    // the area hint; a full square and a tiled one do not get it.
    let (text, e) = audit(&mut mcp, "E2E_UvHairline");
    let o = &e["uv_overlap"];
    expect(o["complete"] == true, "Hairline: complete", &text);
    expect(
        o["overlapping_pairs"] == 0,
        "Hairline: too thin to measure",
        &text,
    );
    expect(
        issues(&e) == vec![hint.clone()],
        "Hairline: area hint",
        &text,
    );
    let (text, e) = audit(&mut mcp, "E2E_UvFull");
    expect(issues(&e).is_empty(), "Full: clean", &text);
    let (text, e) = audit(&mut mcp, "E2E_UvTiled");
    expect(
        issues(&e) == vec!["1 of 1 islands outside 0-1".to_string()],
        "Tiled: outside only",
        &text,
    );

    // Tiny areas stay above zero in the data. An incomplete scan bounds the
    // counts from below and calls the area approximate.
    let texels = 2f64.powi(-22);
    for (name, complete, issue) in [
        (
            "E2E_UvTiny",
            true,
            "UV overlaps: 1 island pair(s); their pairwise overlap areas sum to <0.001% of the UV square",
        ),
        (
            "E2E_UvTinyDirty",
            false,
            "UV overlaps: at least 1 island pair(s); their pairwise overlap areas found so far sum to approximately <0.001% of the UV square",
        ),
    ] {
        let (text, e) = audit(&mut mcp, name);
        let o = &e["uv_overlap"];
        expect(
            o["complete"] == complete,
            &format!("{name}: complete"),
            &text,
        );
        expect(o["overlapping_pairs"] == 1, &format!("{name}: pair"), &text);
        expect(
            near(&o["pairs"][0]["pairwise_area"], texels),
            &format!("{name}: pair area"),
            &text,
        );
        expect(
            near(&o["pairwise_overlap_area"], texels),
            &format!("{name}: total area"),
            &text,
        );
        expect(
            issues(&e).contains(&issue.to_string()),
            &format!("{name}: issue"),
            &text,
        );
    }
    let (text, e) = audit(&mut mcp, "E2E_UvFoldDirty");
    expect(
        issues(&e).contains(
            &"at least 1 UV island(s) overlap themselves; pairwise overlap areas found so far sum to approximately 6.25% of the UV square"
                .to_string(),
        ),
        "FoldDirty: issue",
        &text,
    );

    // Exact and mirrored copies are overlaps: three pairs of 4%, pairwise
    // 12% though they share one 4% square. The advisory says stacking can
    // be meant; it does not exempt them.
    let (text, e) = audit(&mut mcp, "E2E_UvStacked");
    let o = &e["uv_overlap"];
    expect(o["complete"] == true, "Stacked: complete", &text);
    expect(o["overlapping_pairs"] == 3, "Stacked: 3 pairs", &text);
    expect(
        close(&o["pairwise_overlap_area"], 0.12),
        "Stacked: pairwise 12%",
        &text,
    );
    expect(e["flipped_faces"] == 1, "Stacked: mirrored face", &text);
    expect(
        issues(&e).contains(
            &"UV overlaps: 3 island pair(s); their pairwise overlap areas sum to 12% of the UV square"
                .to_string(),
        ),
        "Stacked: issue",
        &text,
    );
    expect(text.contains(advisory), "Stacked: advisory", &text);
    expect(
        e["notes"].as_array().is_some_and(|n| {
            n.iter()
                .any(|s| s.as_str().is_some_and(|s| s.contains(advisory)))
        }),
        "Stacked: advisory in notes",
        &text,
    );

    // More overlaps than a list holds, fully compared: the counts and
    // totals cover all 28, the list shows 20 and says it is cut.
    let (text, e) = audit(&mut mcp, "E2E_UvCopies");
    let o = &e["uv_overlap"];
    expect(o["complete"] == true, "Copies: complete", &text);
    expect(
        o["overlapping_pairs"] == 28,
        "Copies: 28 pairs counted",
        &text,
    );
    expect(
        close(&o["pairwise_overlap_area"], 28.0 * 0.04),
        "Copies: total of all 28",
        &text,
    );
    expect(
        o["pairs"].as_array().map(Vec::len) == Some(20),
        "Copies: 20 listed",
        &text,
    );
    expect(
        o["pairs_listed"] == 20 && o["pairs_truncated"] == true,
        "Copies: truncated flag",
        &text,
    );
    expect(
        o["self_overlaps_truncated"] == false,
        "Copies: self list whole",
        &text,
    );
    expect(
        text.contains(
            "list truncated: shows the 20 largest of 28 overlapping island pairs; all 28 count in the totals"
        ),
        "Copies: truncation note",
        &text,
    );
    expect(
        issues(&e)
            .iter()
            .any(|i| i.starts_with("UV overlaps: 28 island pair(s)"))
            && !issues(&e)
                .iter()
                .any(|i| i.starts_with("UV overlap check incomplete")),
        "Copies: all counted, not incomplete",
        &text,
    );
    expect(
        !text.contains("every overlap above is still listed"),
        "Copies: no claim that the cut list is whole",
        &text,
    );

    // Above unit area and fully compared: the overlap itself is the
    // finding, so the old area-only hint is not added.
    let (text, e) = audit(&mut mcp, "E2E_UvStackedBig");
    let o = &e["uv_overlap"];
    expect(close(&e["coverage"], 1.62), "StackedBig: coverage", &text);
    expect(o["complete"] == true, "StackedBig: complete", &text);
    expect(
        listed(&o["pairs"], "islands") == vec![(json!([0, 1]), 0.81)],
        "StackedBig: pair",
        &text,
    );
    expect(
        !issues(&e).iter().any(|i| i.starts_with("UV area above 1")),
        "StackedBig: no area-only hint",
        &text,
    );

    // Folded mirror halves overlap themselves.
    let (text, e) = audit(&mut mcp, "E2E_UvFolded");
    let o = &e["uv_overlap"];
    expect(e["islands"] == 1, "Folded: 1 island", &text);
    expect(o["overlapping_pairs"] == 0, "Folded: no pair", &text);
    expect(
        listed(&o["self_overlaps"], "island") == vec![(json!(0), 0.04)],
        "Folded: self overlap 4%",
        &text,
    );
    expect(
        issues(&e).contains(
            &"1 UV island(s) overlap themselves; pairwise overlap areas sum to 4% of the UV square"
                .to_string(),
        ),
        "Folded: issue",
        &text,
    );
    expect(text.contains(advisory), "Folded: advisory", &text);

    // Mixed folds, piles, near copies, bow ties and concave faces.
    let (text, e) = audit(&mut mcp, "E2E_UvFoldVsRect");
    let o = &e["uv_overlap"];
    expect(
        listed(&o["pairs"], "islands") == vec![(json!([0, 2]), 0.125)],
        "FoldVsRect: pair 0-2",
        &text,
    );
    expect(
        listed(&o["self_overlaps"], "island") == vec![(json!(0), 0.0625)],
        "FoldVsRect: fold",
        &text,
    );
    let (text, e) = audit(&mut mcp, "E2E_UvPile");
    expect(
        listed(&e["uv_overlap"]["self_overlaps"], "island") == vec![(json!(0), 0.06)],
        "Pile: six layer pairs of 1%",
        &text,
    );
    let (text, e) = audit(&mut mcp, "E2E_UvNear");
    expect(
        e["uv_overlap"]["overlapping_pairs"] == 3,
        "Near: 3 pairs",
        &text,
    );
    let (text, e) = audit(&mut mcp, "E2E_UvBowTie");
    let o = &e["uv_overlap"];
    expect(
        listed(&o["pairs"], "islands") == vec![(json!([0, 2]), 0.0625)],
        "BowTie: copied square",
        &text,
    );
    expect(
        listed(&o["self_overlaps"], "island") == vec![(json!(0), 0.015625)],
        "BowTie: bow tie",
        &text,
    );
    let (text, e) = audit(&mut mcp, "E2E_UvConcave");
    let o = &e["uv_overlap"];
    expect(
        listed(&o["pairs"], "islands") == vec![(json!([0, 1]), 0.0625)],
        "Concave: matched faces",
        &text,
    );
    expect(
        listed(&o["self_overlaps"], "island") == vec![(json!(1), 0.0625)],
        "Concave: bad split",
        &text,
    );

    // Unchecked faces: incomplete, and the copy is still reported.
    let (text, e) = audit(&mut mcp, "E2E_UvDirty");
    let o = &e["uv_overlap"];
    expect(o["complete"] == false, "Dirty: incomplete", &text);
    expect(
        o["unchecked_triangles"] == 1 || o["unchecked_triangles"] == 2,
        "Dirty: unchecked",
        &text,
    );
    expect(
        listed(&o["pairs"], "islands") == vec![(json!([0, 2]), 0.04)],
        "Dirty: copy reported",
        &text,
    );
    expect(
        issues(&e)
            .iter()
            .any(|i| i.starts_with("UV overlaps: at least 1 island pair(s)")),
        "Dirty: at least",
        &text,
    );
    expect(
        issues(&e).iter().any(|i| {
            i.starts_with("UV overlap check incomplete: ")
                && i.ends_with("triangle(s) with non-finite UVs not checked")
        }),
        "Dirty: incomplete issue",
        &text,
    );

    // More overlapping pairs than the check holds: stopped and said so,
    // with what was found kept and marked as a lower bound.
    let (text, e) = audit(&mut mcp, "E2E_UvHeap");
    let o = &e["uv_overlap"];
    expect(o["complete"] == false, "Heap: incomplete", &text);
    expect(
        o["incomplete_reason"] == "stopped at 200000 overlapping island pairs (limit 200000)",
        "Heap: reason",
        &text,
    );
    expect(o["overlapping_pairs"] == 200000, "Heap: pairs kept", &text);
    expect(
        o["pairs"].as_array().map(Vec::len) == Some(20),
        "Heap: list capped",
        &text,
    );
    // Both apply here, and are told apart: a cut list and a stopped scan.
    expect(o["pairs_truncated"] == true, "Heap: truncated flag", &text);
    expect(
        text.contains("shows the 20 largest of 200000 overlapping island pairs"),
        "Heap: truncation note",
        &text,
    );
    let found = issues(&e);
    expect(
        found
            .iter()
            .any(|i| i.starts_with("UV overlaps: at least 200000 island pair(s)")),
        "Heap: at least",
        &text,
    );
    expect(
        found.contains(&"UV area above 1: tiling or overlaps".to_string()),
        "Heap: area hint kept when incomplete",
        &text,
    );
    mcp.ok("session", json!({"action": "close"}));
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n---\n")
    );
}

#[test]
#[ignore = "needs Blender installed"]
fn material_repair_manifest_and_uv_align() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let eval = |mcp: &mut Mcp, code: &str| -> String {
        mcp.ok("exec", json!({"code": code, "read_only": true}))
            .text
    };
    let revision = |mcp: &mut Mcp| -> u64 {
        mcp.ok("file", json!({})).data["revision"]
            .as_u64()
            .expect("file reports the revision")
    };
    let dir = std::env::temp_dir().join(format!("bmcp_e2e_wpf_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Tiny valid 1x1 PNG.
    let png: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2,
        0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 8, 215, 99, 248, 207, 192, 0, 0,
        3, 1, 1, 0, 24, 221, 141, 176, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    for name in [
        "Brick_diffuse",
        "Brick_normal",
        "Brick_gloss",
        "Brick_opacity",
        "Brick_diffuse_v2",
        "Shared_roughness",
        "Plate_Metal",
        "Wall.1001",
        "Wall.1002",
        "Wall.1003",
    ] {
        std::fs::write(dir.join(format!("{name}.png")), png).unwrap();
    }
    let d = dir.to_string_lossy().replace('\\', "/");

    // A textured material, sent through an FBX round trip.
    mcp.ok(
        "exec",
        json!({"code": format!("bpy.ops.mesh.primitive_plane_add(size=2)\no = C.active_object\no.name = 'E2E_Brick'\nm = D.materials.new('Brick')\no.data.materials.append(m)\nt = m.node_tree\nb = t.nodes['Principled BSDF']\ndef tex(n):\n    x = t.nodes.new('ShaderNodeTexImage')\n    x.image = D.images.load('{d}/' + n + '.png')\n    return x\nc = tex('Brick_diffuse')\nt.links.new(c.outputs[0], b.inputs['Base Color'])\nn = tex('Brick_normal')\nnm = t.nodes.new('ShaderNodeNormalMap')\nt.links.new(n.outputs[0], nm.inputs['Color'])\nt.links.new(nm.outputs[0], b.inputs['Normal'])\ng = tex('Brick_gloss')\nt.links.new(g.outputs[0], b.inputs['Roughness'])\nop = tex('Brick_opacity')\nt.links.new(op.outputs[0], b.inputs['Alpha'])")}),
    );
    let fbx = dir.join("brick.fbx");
    mcp.ok(
        "file",
        json!({"action": "export", "path": fbx, "objects": ["E2E_Brick"]}),
    );
    mcp.ok("file", json!({"action": "new", "discard_changes": true}));
    mcp.ok("file", json!({"action": "import", "path": fbx}));
    // What other exporters leave behind: the normal map read as sRGB and
    // wired straight into Normal, the opacity map not connected.
    mcp.ok(
        "exec",
        json!({"code": "t = D.materials['Brick'].node_tree\nb = [n for n in t.nodes if n.bl_idname == 'ShaderNodeBsdfPrincipled'][0]\nimg = lambda k: [n for n in t.nodes if n.bl_idname == 'ShaderNodeTexImage' and k in n.image.name.lower()][0]\nfor n in [n for n in t.nodes if n.bl_idname == 'ShaderNodeNormalMap']:\n    t.nodes.remove(n)\nnrm = img('normal')\nt.links.new(nrm.outputs['Color'], b.inputs['Normal'])\nnrm.image.colorspace_settings.name = 'sRGB'\nop = img('opacity')\nfor l in list(op.outputs['Color'].links):\n    t.links.remove(l)"}),
    );
    let state = "t = D.materials['Brick'].node_tree\nb = [n for n in t.nodes if n.bl_idname == 'ShaderNodeBsdfPrincipled'][0]\nimg = lambda k: [n for n in t.nodes if n.bl_idname == 'ShaderNodeTexImage' and k in n.image.name.lower()][0]\nsrc = lambda s: b.inputs[s].links[0].from_node.bl_idname if b.inputs[s].is_linked else None\n(img('normal').image.colorspace_settings.name, src('Normal'), src('Roughness'), src('Alpha'), len([n for n in t.nodes if n.bl_idname == 'ShaderNodeNormalMap']))";
    let broken = eval(&mut mcp, state);
    assert!(
        broken.contains("('sRGB', 'ShaderNodeTexImage', 'ShaderNodeTexImage', None, 0)"),
        "{broken}"
    );

    // Dry run: every fix reported, nothing changed.
    let before = revision(&mut mcp);
    let preview = mcp.ok("material", json!({"action": "repair", "dry_run": true}));
    assert!(!preview.text.contains("changes:"), "{}", preview.text);
    let fixes = |out: &Outcome| -> Vec<String> {
        out.data["fixes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                format!(
                    "{}:{}",
                    f["role"].as_str().unwrap_or("-"),
                    f["fix"].as_str().unwrap()
                )
            })
            .collect()
    };
    let planned = fixes(&preview);
    for want in [
        "normal:non_color",
        "normal:normal_map_node",
        "gloss:invert_gloss",
        "opacity:link_alpha",
    ] {
        assert!(
            planned.contains(&want.to_string()),
            "{want}: {}",
            preview.text
        );
    }
    assert_eq!(eval(&mut mcp, state), broken);
    assert_eq!(revision(&mut mcp), before);

    let repaired = mcp.ok("material", json!({"action": "repair", "name": "Brick*"}));
    assert_eq!(fixes(&repaired), planned, "{}", repaired.text);
    assert!(repaired.text.contains("Applied"), "{}", repaired.text);
    let fixed = eval(&mut mcp, state);
    assert!(
        fixed.contains(
            "('Non-Color', 'ShaderNodeNormalMap', 'ShaderNodeInvert', 'ShaderNodeTexImage', 1)"
        ),
        "{fixed}"
    );
    assert!(revision(&mut mcp) > before);
    let again = mcp.ok("material", json!({"action": "repair"}));
    assert_eq!(
        again.data["fixes"],
        json!([]),
        "repair is idempotent: {}",
        again.text
    );
    let no_match = mcp.call("material", json!({"action": "repair", "name": "Nope*"}));
    assert!(
        no_match.error && no_match.text.contains("Brick"),
        "{}",
        no_match.text
    );

    // List detail, the objects filter and paging.
    let detail = mcp.ok(
        "material",
        json!({"action": "list", "objects": ["E2E_Brick*"], "detail": true}),
    );
    assert_eq!(detail.data["total"], 1, "{}", detail.text);
    let inputs = detail.data["materials"][0]["inputs"].as_array().unwrap();
    let input = |name: &str| {
        inputs
            .iter()
            .find(|i| i["input"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} missing: {}", detail.text))
    };
    let rough = input("Roughness");
    assert_eq!(rough["via"], json!(["Invert"]), "{rough}");
    assert!(rough["image"].as_str().unwrap().contains("Brick_gloss"));
    assert_eq!(rough["colorspace"], "Non-Color");
    assert_eq!(rough["missing"], false);
    assert!(rough["path"].as_str().unwrap().ends_with("Brick_gloss.png"));
    assert_eq!(input("Normal")["via"], json!(["NormalMap"]));
    assert_eq!(input("Metallic")["linked"], false);
    assert!(input("Metallic")["value"].is_number());
    mcp.ok(
        "exec",
        json!({"code": "for i in range(5):\n    D.materials.new('E2E_Page_%d' % i)"}),
    );
    let page = mcp.ok(
        "material",
        json!({"action": "list", "name": "E2E_Page_*", "limit": 2, "detail": true}),
    );
    assert_eq!(page.data["total"], 5);
    assert_eq!(page.data["materials"].as_array().unwrap().len(), 2);
    assert_eq!(page.data["next_offset"], 2);
    assert_eq!(page.data["materials"][0]["name"], "E2E_Page_0");
    let last = mcp.ok(
        "material",
        json!({"action": "list", "name": "E2E_Page_*", "limit": 2, "offset": 4}),
    );
    assert_eq!(last.data["materials"][0]["name"], "E2E_Page_4");
    assert!(last.data.get("next_offset").is_none(), "{}", last.text);
    let past = mcp.call(
        "material",
        json!({"action": "list", "name": "E2E_Page_*", "offset": 9}),
    );
    assert!(past.error && past.text.contains("0-4"), "{}", past.text);

    // Emission and light colour temperature.
    let lamp = mcp.ok(
        "material",
        json!({"name": "E2E_Lamp", "temperature": 3000, "emission_strength": 5.0}),
    );
    assert_eq!(lamp.data["temperature_k"], 3000.0);
    let warm: Vec<f64> = serde_json::from_value(lamp.data["emission_color"].clone()).unwrap();
    assert!(warm[0] > warm[1] && warm[1] > warm[2], "{warm:?}");
    let both = mcp.call(
        "material",
        json!({"name": "E2E_Lamp", "temperature": 3000, "emission": [1, 1, 1]}),
    );
    assert!(
        both.error && both.text.contains("not both"),
        "{}",
        both.text
    );
    let emissive = mcp.ok("material", json!({"action": "list", "emissive": true}));
    let names: Vec<&str> = emissive.data["materials"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["name"].as_str())
        .collect();
    assert!(
        names.contains(&"E2E_Lamp") && !names.contains(&"Brick"),
        "{}",
        emissive.text
    );
    assert_eq!(emissive.data["materials"][0]["emission"]["strength"], 5.0);
    let light = mcp.ok(
        "object",
        json!({"action": "create", "kind": "area", "name": "E2E_Warm", "temperature": 3000,
               "options": {"energy": 250}}),
    );
    let l = &light.data["light"];
    assert_eq!(l["temperature_k"], 3000.0, "{}", light.text);
    assert_eq!(l["power"], 250.0);
    assert_eq!(l["unit"], "W");
    assert!(
        light.text.contains("250 W") && light.text.contains("3000 K"),
        "{}",
        light.text
    );
    // The black body of the material matches Blender's own light colour.
    let native: Vec<f64> = serde_json::from_value(l["temperature_color"].clone()).unwrap();
    for (a, b) in warm.iter().zip(&native) {
        assert!((a - b).abs() < 0.03, "{warm:?} vs {native:?}");
    }
    assert!(
        eval(
            &mut mcp,
            "l = D.objects['E2E_Warm'].data\n(l.use_temperature, round(l.temperature))"
        )
        .contains("(True, 3000)")
    );
    let sun = mcp.ok(
        "object",
        json!({"action": "create", "kind": "sun", "options": {"energy": 3}}),
    );
    assert_eq!(sun.data["light"]["unit"], "W/m²");
    assert_eq!(sun.data["light"]["use_temperature"], false);
    let cube = mcp.call(
        "object",
        json!({"action": "create", "kind": "cube", "temperature": 3000}),
    );
    assert!(
        cube.error && cube.text.contains("point, sun, spot, area"),
        "{}",
        cube.text
    );
    let cold = mcp.call(
        "object",
        json!({"action": "create", "kind": "point", "temperature": 100}),
    );
    assert!(
        cold.error && cold.text.contains("800-20000"),
        "{}",
        cold.text
    );

    // Manifest: returned, then written, without touching the scene.
    let shown = mcp.ok("material", json!({"action": "manifest", "name": "Brick"}));
    assert_eq!(
        shown.data["manifest"]["materials"][0]["name"], "Brick",
        "{}",
        shown.text
    );
    let before = revision(&mut mcp);
    let path = dir.join("manifest").join("materials.json");
    let written = mcp.ok(
        "material",
        json!({"action": "manifest", "objects": ["E2E_Brick"], "path": path}),
    );
    assert!(!written.text.contains("changes:"), "{}", written.text);
    assert_eq!(revision(&mut mcp), before);
    assert_eq!(written.data["materials"], 1);
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(manifest["version"], 1);
    assert!(
        manifest["blender"]
            .as_str()
            .unwrap()
            .starts_with(|c: char| c.is_ascii_digit()),
        "{}",
        manifest["blender"]
    );
    let brick = &manifest["materials"][0];
    assert_eq!(brick["name"], "Brick");
    assert_eq!(brick["shader"], "ShaderNodeBsdfPrincipled");
    assert_eq!(brick["users"], json!(["E2E_Brick"]));
    assert!(brick["values"]["Metallic"].is_number(), "{brick}");
    let maps = brick["maps"].as_array().unwrap();
    assert_eq!(maps.len(), 4, "{brick}");
    let normal = maps
        .iter()
        .find(|m| m["input"] == "Normal")
        .unwrap_or_else(|| panic!("no normal map: {brick}"));
    assert_eq!(normal["via"], json!(["NormalMap"]));
    assert_eq!(normal["role"], "normal");
    assert_eq!(normal["colorspace"], "Non-Color");
    assert_eq!(normal["missing"], false);
    let abs = normal["path"].as_str().unwrap();
    assert!(
        std::path::Path::new(abs).is_absolute() && abs.ends_with("Brick_normal.png"),
        "{abs}"
    );
    assert_eq!(normal["mapping"]["coordinates"], "UV");
    assert_eq!(normal["mapping"]["extension"], "REPEAT");
    let base = maps.iter().find(|m| m["input"] == "Base Color").unwrap();
    assert_eq!(base["colorspace"], "sRGB");

    // Repoint one image to a new file, keeping the wiring and colour space.
    let diffuse = base["image"].as_str().unwrap().to_string();
    let v2 = dir.join("Brick_diffuse_v2.png");
    let swapped = mcp.ok(
        "material",
        json!({"action": "textures", "mode": "replace", "images": [diffuse], "path": v2}),
    );
    assert_eq!(swapped.data["replaced"]["colorspace"], "sRGB");
    assert!(
        swapped.data["replaced"]["new"]
            .as_str()
            .unwrap()
            .ends_with("Brick_diffuse_v2.png")
    );
    let rewired = eval(
        &mut mcp,
        "b = [n for n in D.materials['Brick'].node_tree.nodes if n.bl_idname == 'ShaderNodeBsdfPrincipled'][0]\ni = b.inputs['Base Color'].links[0].from_node.image\n(i.filepath.endswith('Brick_diffuse_v2.png'), i.colorspace_settings.name)",
    );
    assert!(rewired.contains("(True, 'sRGB')"), "{rewired}");
    let many = mcp.call(
        "material",
        json!({"action": "textures", "mode": "replace", "images": ["Brick_*"], "path": v2}),
    );
    assert!(
        many.error && many.text.contains("one image"),
        "{}",
        many.text
    );
    let nofile = mcp.call(
        "material",
        json!({"action": "textures", "mode": "replace", "images": [diffuse], "path": dir.join("nope.png")}),
    );
    assert!(
        nofile.error && nofile.text.contains("no file at"),
        "{}",
        nofile.text
    );
    // A file that is not an image is refused and the image stays as it was.
    std::fs::write(dir.join("corrupt.png"), b"this is not an image").unwrap();
    let corrupt = mcp.call(
        "material",
        json!({"action": "textures", "mode": "replace", "images": [diffuse], "path": dir.join("corrupt.png")}),
    );
    assert!(
        corrupt.error && corrupt.text.contains("did not load"),
        "{}",
        corrupt.text
    );
    let kept = eval(
        &mut mcp,
        "b = [n for n in D.materials['Brick'].node_tree.nodes if n.bl_idname == 'ShaderNodeBsdfPrincipled'][0]\ni = b.inputs['Base Color'].links[0].from_node.image\n(i.filepath.endswith('Brick_diffuse_v2.png'), i.colorspace_settings.name)",
    );
    assert!(kept.contains("(True, 'sRGB')"), "{kept}");
    let reloaded = mcp.ok(
        "material",
        json!({"action": "textures", "mode": "reload", "images": ["Brick_*"]}),
    );
    assert_eq!(
        reloaded.data["changed"].as_array().unwrap().len(),
        4,
        "{}",
        reloaded.text
    );
    // An image with unsaved edits is skipped unless told to discard them.
    let dirty = eval(
        &mut mcp,
        "i = [x for x in D.images if x.name.startswith('Brick_opacity')][0]\ni.pixels[0] = 0.5\ni.is_dirty",
    );
    assert!(dirty.contains("True"), "{dirty}");
    let guarded = mcp.ok(
        "material",
        json!({"action": "textures", "mode": "reload", "images": ["Brick_*"]}),
    );
    assert_eq!(guarded.data["changed"].as_array().unwrap().len(), 3);
    assert_eq!(guarded.data["skipped"].as_array().unwrap().len(), 1);
    assert!(guarded.text.contains("discard_changes"), "{}", guarded.text);
    let forced = mcp.ok(
        "material",
        json!({"action": "textures", "mode": "reload", "images": ["Brick_*"], "discard_changes": true}),
    );
    assert_eq!(forced.data["changed"].as_array().unwrap().len(), 4);
    assert_eq!(forced.data["skipped"], json!([]));

    // UDIM sets are checked tile by tile.
    mcp.ok(
        "exec",
        json!({"code": format!("img = D.images.load('{d}/Wall.1001.png')\nimg.name = 'E2E_Wall'\nimg.source = 'TILED'\n[t.number for t in img.tiles]")}),
    );
    std::fs::remove_file(dir.join("Wall.1003.png")).unwrap();
    std::fs::write(dir.join("Wall.1004.png"), png).unwrap();
    let tiles = mcp.ok(
        "material",
        json!({"action": "textures", "images": ["E2E_Wall"]}),
    );
    let wall = &tiles.data["images"][0];
    assert_eq!(wall["udim"]["tiles"], json!([1001, 1002, 1003]), "{wall}");
    assert_eq!(wall["udim"]["missing_tiles"], json!([1003]));
    assert_eq!(wall["udim"]["unloaded_tiles"], json!([1004]));
    assert_eq!(wall["missing"], true);
    // Sizes of images that are not loaded are read only on request.
    let sized = mcp.ok(
        "material",
        json!({"action": "textures", "images": ["E2E_Wall"], "detail": true}),
    );
    assert!(sized.data["images"][0]["size"].is_array(), "{}", sized.text);
    // A UDIM set made in Blender has no file to be missing.
    mcp.ok(
        "exec",
        json!({"code": "img = D.images.new('E2E_GenTiled', 64, 64, tiled=True)\nimg.source"}),
    );
    let generated = mcp.ok(
        "material",
        json!({"action": "textures", "images": ["E2E_GenTiled"]}),
    );
    assert_eq!(generated.data["images"][0]["missing"], false);
    assert_eq!(generated.data["images"][0]["udim"]["generated"], true);

    // UV direction: a plane turned 30 degrees about Z keeps its UVs.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "plane", "name": "E2E_Deck", "rotation": [0, 0, 30],
               "options": {"size": 2}}),
    );
    let audit = mcp.ok(
        "uv",
        json!({"objects": ["E2E_Deck"], "method": "audit", "direction": [1, 0, 0]}),
    );
    let deck = &audit.data["objects"][0];
    let off = deck["orientation"]["max_deg"].as_f64().unwrap();
    assert!((off - 30.0).abs() < 0.01, "{}", audit.text);
    assert_eq!(deck["orientation"]["islands_over_tolerance"], 1);
    assert!((deck["texel_density"]["median"].as_f64().unwrap() - 2.0).abs() < 1e-4);
    assert!(audit.text.contains("m per UV unit"), "{}", audit.text);
    // Texel density takes a face's area from Blender's triangles of it. An
    // L-shaped floor of 3 m2 reads 1 m per UV unit from whichever corner the
    // face starts at, and a warped quad, which Blender cuts along its second
    // diagonal into sqrt(11) m2, reads the root of that on a unit UV square.
    mcp.ok(
        "exec",
        json!({"code": r#"
def face(name, pts, uvs):
    me = D.meshes.new(name)
    me.from_pydata(pts, [], [tuple(range(len(pts)))])
    me.update()
    layer = me.uv_layers.new(name='UVMap')
    for i, uv in enumerate(uvs):
        layer.data[i].uv = uv
    C.scene.collection.objects.link(D.objects.new(name, me))
l = [(0, 0), (2, 0), (2, 1), (1, 1), (1, 2), (0, 2)]
for first in range(len(l)):
    ring = l[first:] + l[:first]
    face('E2E_L%d' % first, [(x, y, 0) for x, y in ring], ring)
face('E2E_Warped', [(0, 0, 0), (1, 0, 3), (1, 1, 0), (0, 1, 1)], [(0, 0), (1, 0), (1, 1), (0, 1)])
"#}),
    );
    let faces = [
        ("E2E_L0", 1.0),
        ("E2E_L1", 1.0),
        ("E2E_L2", 1.0),
        ("E2E_L3", 1.0),
        ("E2E_L4", 1.0),
        ("E2E_L5", 1.0),
        ("E2E_Warped", 11f64.sqrt().sqrt()),
    ];
    for (name, expected) in faces {
        let audit = mcp.ok("uv", json!({"objects": [name], "method": "audit"}));
        let density = audit.data["objects"][0]["texel_density"]["median"]
            .as_f64()
            .unwrap();
        assert!((density - expected).abs() < 1e-4, "{name}: {}", audit.text);
    }
    let aligned = mcp.ok(
        "uv",
        json!({"objects": ["E2E_Deck"], "method": "align", "direction": [1, 0, 0]}),
    );
    let res = &aligned.data["objects"][0];
    assert_eq!(res["rotated"], 1, "{}", aligned.text);
    assert!(
        res["residual_deg"].as_f64().unwrap() < 0.5,
        "{}",
        aligned.text
    );
    assert_eq!(res["within_tolerance"], true);
    let audit = mcp.ok(
        "uv",
        json!({"objects": ["E2E_Deck"], "method": "audit", "direction": [1, 0, 0]}),
    );
    assert!(
        audit.data["objects"][0]["orientation"]["max_deg"]
            .as_f64()
            .unwrap()
            < 0.5,
        "{}",
        audit.text
    );
    // By an edge of the mesh, after turning the UVs away again.
    mcp.ok(
        "uv",
        json!({"objects": ["E2E_Deck"], "method": "transform", "rotation": 50}),
    );
    let by_edge = mcp.ok(
        "uv",
        json!({"objects": ["E2E_Deck"], "method": "align", "edge": [0, 1]}),
    );
    assert!(
        by_edge.data["objects"][0]["residual_deg"].as_f64().unwrap() < 0.5,
        "{}",
        by_edge.text
    );
    let edge_dir = eval(
        &mut mcp,
        "o = D.objects['E2E_Deck']\nv = o.data.vertices\nd = o.matrix_world.to_3x3() @ (v[1].co - v[0].co)\nd.normalized().to_tuple(3)",
    );
    let audit = mcp.ok(
        "uv",
        json!({"objects": ["E2E_Deck"], "method": "audit", "edge": [0, 1]}),
    );
    assert!(
        audit.data["objects"][0]["orientation"]["max_deg"]
            .as_f64()
            .unwrap()
            < 0.5,
        "{edge_dir}: {}",
        audit.text
    );
    let up = mcp.ok(
        "uv",
        json!({"objects": ["E2E_Deck"], "method": "align", "direction": [0, 0, 1]}),
    );
    assert_eq!(up.data["objects"][0]["rotated"], 0, "{}", up.text);
    assert!(up.text.contains("perpendicular"), "{}", up.text);
    let bad_edge = mcp.call(
        "uv",
        json!({"objects": ["E2E_Deck"], "method": "align", "edge": [0, 9]}),
    );
    assert!(
        bad_edge.error && bad_edge.text.contains("0-3"),
        "{}",
        bad_edge.text
    );
    let many_edge = mcp.call(
        "uv",
        json!({"objects": ["E2E_Deck", "E2E_Brick"], "method": "audit", "edge": [0, 1]}),
    );
    assert!(
        many_edge.error && many_edge.text.contains("one mesh"),
        "{}",
        many_edge.text
    );
    // A linked copy shares the mesh and its UVs: it is aligned once.
    mcp.ok(
        "object",
        json!({"action": "duplicate", "objects": ["E2E_Deck"], "linked": true}),
    );
    let shared = mcp.ok(
        "uv",
        json!({"objects": ["E2E_Deck*"], "method": "align", "direction": [1, 0, 0]}),
    );
    assert!(shared.text.contains("shares mesh"), "{}", shared.text);
    assert_eq!(
        shared.data["objects"].as_array().map(Vec::len),
        Some(1),
        "{}",
        shared.text
    );
    let neither = mcp.call("uv", json!({"objects": ["E2E_Deck"], "method": "align"}));
    assert!(
        neither.error && neither.text.contains("direction"),
        "{}",
        neither.text
    );

    // An image another material uses as colour keeps its colour space, even
    // when only the material that reads it as data is repaired.
    mcp.ok(
        "exec",
        json!({"code": format!("img = D.images.load('{d}/Shared_roughness.png')\nfor name, sock in (('E2E_ShareA', 'Roughness'), ('E2E_ShareB', 'Base Color')):\n    m = D.materials.new(name)\n    m.use_nodes = True\n    t = m.node_tree\n    p = [n for n in t.nodes if n.bl_idname == 'ShaderNodeBsdfPrincipled'][0]\n    x = t.nodes.new('ShaderNodeTexImage')\n    x.image = img\n    t.links.new(x.outputs[0], p.inputs[sock])\nimg.colorspace_settings.name = 'sRGB'\nimg.colorspace_settings.name")}),
    );
    let shared_repair = mcp.ok(
        "material",
        json!({"action": "repair", "name": "E2E_ShareA"}),
    );
    assert!(
        !fixes(&shared_repair)
            .iter()
            .any(|f| f.ends_with("non_color")),
        "{}",
        shared_repair.text
    );
    assert!(
        shared_repair.text.contains("also used as colour"),
        "{}",
        shared_repair.text
    );
    let still = eval(
        &mut mcp,
        "D.images['Shared_roughness.png'].colorspace_settings.name",
    );
    assert!(still.contains("sRGB"), "{still}");
    // A colour map named like a data map, behind a node, is left alone.
    mcp.ok(
        "exec",
        json!({"code": format!("img = D.images.load('{d}/Plate_Metal.png')\nm = D.materials.new('E2E_Mixed')\nm.use_nodes = True\nt = m.node_tree\np = [n for n in t.nodes if n.bl_idname == 'ShaderNodeBsdfPrincipled'][0]\nx = t.nodes.new('ShaderNodeTexImage')\nx.image = img\nh = t.nodes.new('ShaderNodeHueSaturation')\nt.links.new(x.outputs[0], h.inputs['Color'])\nt.links.new(h.outputs[0], p.inputs['Base Color'])\nimg.colorspace_settings.name")}),
    );
    let mixed = mcp.ok("material", json!({"action": "repair", "name": "E2E_Mixed"}));
    assert_eq!(mixed.data["fixes"], json!([]), "{}", mixed.text);
    assert!(mixed.text.contains("other nodes"), "{}", mixed.text);
    let space = eval(
        &mut mcp,
        "D.images['Plate_Metal.png'].colorspace_settings.name",
    );
    assert!(space.contains("sRGB"), "{space}");

    // Swapping a Bump node for a Normal Map node keeps its strength; one
    // with a Distance has no Normal Map equivalent and stays.
    mcp.ok(
        "exec",
        json!({"code": format!("for name, key, val in (('E2E_BumpKeep', 'Strength', 0.3), ('E2E_BumpDist', 'Distance', 0.5)):
    img = D.images.load('{d}/Brick_normal.png', check_existing=False)
    m = D.materials.new(name)
    m.use_nodes = True
    t = m.node_tree
    p = [n for n in t.nodes if n.bl_idname == 'ShaderNodeBsdfPrincipled'][0]
    x = t.nodes.new('ShaderNodeTexImage')
    x.image = img
    b = t.nodes.new('ShaderNodeBump')
    b.inputs[key].default_value = val
    t.links.new(x.outputs[0], b.inputs['Height'])
    t.links.new(b.outputs[0], p.inputs['Normal'])
len(D.images)")}),
    );
    let kept = mcp.ok(
        "material",
        json!({"action": "repair", "name": "E2E_BumpKeep"}),
    );
    assert!(
        fixes(&kept).iter().any(|f| f == "normal:normal_map_node"),
        "{}",
        kept.text
    );
    let strength = eval(
        &mut mcp,
        "t = D.materials['E2E_BumpKeep'].node_tree
k = lambda i: [n for n in t.nodes if n.bl_idname == i]
(round(k('ShaderNodeNormalMap')[0].inputs['Strength'].default_value, 2), len(k('ShaderNodeBump')))",
    );
    assert!(strength.contains("(0.3, 0)"), "{strength}");
    let distance = mcp.ok(
        "material",
        json!({"action": "repair", "name": "E2E_BumpDist"}),
    );
    assert!(
        !fixes(&distance)
            .iter()
            .any(|f| f.ends_with("normal_map_node")),
        "{}",
        distance.text
    );
    assert!(
        distance.text.contains("Distance or Invert"),
        "{}",
        distance.text
    );
    let bump = eval(
        &mut mcp,
        "t = D.materials['E2E_BumpDist'].node_tree
len([n for n in t.nodes if n.bl_idname == 'ShaderNodeBump'])",
    );
    assert!(bump.contains('1'), "{bump}");

    // The new actions run as batch steps.
    let batch = mcp.ok(
        "batch",
        json!({"steps": [
            {"op": "material", "args": {"action": "repair", "dry_run": true}},
            {"op": "uv", "args": {"objects": ["E2E_Deck"], "method": "align", "direction": [0, 1, 0]}},
            {"op": "material", "args": {"action": "list", "emissive": true}},
        ]}),
    );
    assert!(!batch.error, "{}", batch.text);

    // A manifest too large to return goes to a file.
    mcp.ok(
        "exec",
        json!({"code": "for i in range(1500):\n    D.materials.new('E2E_Many_%d' % i)"}),
    );
    let big = mcp.call(
        "material",
        json!({"action": "manifest", "name": "E2E_Many_*"}),
    );
    assert!(big.error && big.text.contains("give path"), "{}", big.text);
    let some = mcp.ok(
        "material",
        json!({"action": "manifest", "name": "E2E_Many_1?"}),
    );
    assert_eq!(
        some.data["manifest"]["materials"].as_array().unwrap().len(),
        10
    );

    let _ = std::fs::remove_dir_all(&dir);
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn scene_inventory_heaviness_and_dedupe() {
    let mut mcp = Mcp::start();
    let launched = mcp.ok("session", json!({"action": "launch", "headless": true}));
    let pid = launched.data["pid"].as_u64().expect("pid").to_string();
    let read = |mcp: &mut Mcp, code: &str| -> String {
        mcp.ok("exec", json!({"code": code, "read_only": true}))
            .text
    };

    // Five unshared copies of one mesh, one of them through a numbered copy
    // of the material that is identical to the original.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "Box", "options": {"size": 0.5},
               "location": [-2.0, 0.0, 0.25]}),
    );
    mcp.ok(
        "exec",
        json!({"code": "m = D.materials.new('Paint')\nm.diffuse_color = (0.8, 0.2, 0.1, 1)\n\
                        D.objects['Box'].data.materials.append(m)\nm.copy().name"}),
    );
    for i in 1..5 {
        mcp.ok(
            "object",
            json!({"action": "duplicate", "objects": ["Box"], "location": [i as f64 - 2.0, 0.0, 0.25]}),
        );
    }
    mcp.ok(
        "exec",
        json!({"code": "D.objects['Box.003'].data.materials[0] = D.materials['Paint.001']"}),
    );
    let meshes = read(
        &mut mcp,
        "sorted((o.name, o.data.name, o.data.materials[0].name) for o in D.objects if o.name.startswith('Box'))",
    );
    assert!(
        meshes.contains("Box.004") && meshes.contains("Paint.001"),
        "{meshes}"
    );

    // A subdivided object hidden in the viewport that still renders, and a
    // linked copy sitting exactly on its original.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "ico_sphere", "name": "Hidden", "location": [0, 3, 1]}),
    );
    mcp.ok(
        "modifier",
        json!({"objects": ["Hidden"], "type": "SUBSURF", "props": {"levels": 1, "render_levels": 4}}),
    );
    mcp.ok(
        "object",
        json!({"action": "visibility", "objects": ["Hidden"], "options": {"viewport": false, "render": true}}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cone", "name": "Cone", "location": [3, 3, 0]}),
    );
    mcp.ok(
        "object",
        json!({"action": "duplicate", "objects": ["Cone"], "linked": true, "name": "Cone_twin"}),
    );

    let heavy = mcp.ok(
        "measure",
        json!({"action": "check", "profile": "heavy", "max_tris": 1000, "max_subdiv": 2, "top": 50}),
    );
    let h = &heavy.data;
    let dups = h["duplicate_meshes"].as_array().expect("duplicate meshes");
    assert_eq!(dups.len(), 1, "{}", heavy.text);
    assert_eq!(dups[0]["keep"], "Box", "{}", heavy.text);
    assert_eq!(dups[0]["duplicates"].as_array().unwrap().len(), 4);
    assert_eq!(dups[0]["users"], 5);
    assert!(h["totals"]["recoverable_bytes"].as_u64().unwrap() > 0);
    assert_eq!(
        h["duplicate_materials"][0]["keep"], "Paint",
        "{}",
        heavy.text
    );
    let coincident = h["coincident"].as_array().unwrap();
    assert!(
        coincident
            .iter()
            .any(|g| g == &json!(["Cone", "Cone_twin"])),
        "{}",
        heavy.text
    );
    assert_eq!(h["subdivision"][0]["object"], "Hidden", "{}", heavy.text);
    assert_eq!(h["subdivision"][0]["render_levels"], 4);
    let hidden = &h["hidden_rendered"][0];
    assert_eq!(hidden["object"], "Hidden", "{}", heavy.text);
    // 80 base triangles, four render levels: 80 * 4^4.
    assert_eq!(hidden["tris"], 80 * 256, "{}", heavy.text);
    assert_eq!(hidden["estimated"], true);
    let top: Vec<&str> = h["top"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["name"].as_str())
        .collect();
    assert!(
        top.contains(&"Box.002") && top.contains(&"Cone_twin"),
        "{top:?}"
    );
    assert!(h["totals"]["viewport_tris"].as_u64().unwrap() > 5 * 12);
    assert!(h["totals"]["render_ram_bytes_estimate"].as_u64().unwrap() > 0);
    assert!(heavy.text.contains("file action=dedupe"), "{}", heavy.text);

    // A render to compare against after merging.
    let dir = std::env::temp_dir().join(format!("bmcp_e2e_dedupe_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let before = dir.join("before.png");
    let after = dir.join("after.png");
    let render = |mcp: &mut Mcp, path: &std::path::Path| {
        mcp.ok(
            "render",
            json!({"engine": "BLENDER_WORKBENCH", "resolution": [160, 90], "output": path,
                   "preview_size": 64}),
        );
        assert!(path.is_file(), "render wrote {}", path.display());
    };
    render(&mut mcp, &before);

    // Two image datablocks reading the same file.
    let p = before.to_str().unwrap().replace('\\', "/");
    mcp.ok(
        "exec",
        json!({"code": format!(
            "a = D.images.load('{p}')\nb = D.images.load('{p}', check_existing=False)\n\
             m = D.materials['Paint']\nt = m.node_tree\nn1 = t.nodes.new('ShaderNodeTexImage'); n1.image = a\n\
             m2 = D.materials['Paint.001']\nn2 = m2.node_tree.nodes.new('ShaderNodeTexImage'); n2.image = b\n\
             n2.name = n1.name; n2.location = n1.location\n(a.name, b.name)"
        )}),
    );

    let state = "(len(D.meshes), len(D.materials), len(D.images))";
    let counts_before = read(&mut mcp, state);
    let revision = |mcp: &mut Mcp| -> String {
        let info = mcp.ok("file", json!({})).text;
        info.lines()
            .find(|l| l.contains("revision"))
            .unwrap_or_default()
            .to_string()
    };
    let rev_before = revision(&mut mcp);
    let plan = mcp.ok("file", json!({"action": "dedupe", "dry_run": true}));
    let d = &plan.data;
    assert_eq!(d["dry_run"], true);
    assert_eq!(d["merged"]["meshes"], 4, "{}", plan.text);
    assert_eq!(d["merged"]["images"], 1, "{}", plan.text);
    assert_eq!(d["merged"]["materials"], 1, "{}", plan.text);
    assert_eq!(d["meshes"][0]["users"], 5);
    assert!(d["bytes_saved"].as_u64().unwrap() > 0, "{}", plan.text);
    assert_eq!(read(&mut mcp, state), counts_before, "dry run changed data");
    assert_eq!(
        revision(&mut mcp),
        rev_before,
        "dry run bumped the revision"
    );
    let bad = mcp.call("file", json!({"action": "dedupe", "kinds": ["textures"]}));
    assert!(
        bad.error && bad.text.contains("meshes, images, materials"),
        "{}",
        bad.text
    );

    let merged = mcp.ok("file", json!({"action": "dedupe"}));
    assert_eq!(merged.data["merged"]["meshes"], 4, "{}", merged.text);
    assert_ne!(revision(&mut mcp), rev_before, "dedupe bumps the revision");
    let shared = read(
        &mut mcp,
        "boxes = [o for o in D.objects if o.name.startswith('Box')]\n\
         (len({o.data.name for o in boxes}), boxes[0].data.users, \
          sorted({o.data.materials[0].name for o in boxes}), 'Paint.001' in D.materials, \
          len({n.image.name for m in D.materials for n in m.node_tree.nodes if n.type == 'TEX_IMAGE'}))",
    );
    assert!(shared.contains("(1, 5, ['Paint'], False, 1)"), "{shared}");
    render(&mut mcp, &after);
    let cmp = mcp.ok(
        "look",
        json!({"view": "compare", "targets": [before, after]}),
    );
    // Same picture: at most anti-aliasing noise of 1/255 on a few pixels.
    let c = &cmp.data["compare"];
    assert!(c["mae"].as_f64().unwrap() < 1e-3, "{}", cmp.text);
    assert_eq!(c["changed_pixels"], json!(0), "{}", cmp.text);
    let again = mcp.ok("file", json!({"action": "dedupe", "dry_run": true}));
    assert!(again.text.contains("Nothing to merge"), "{}", again.text);
    // One undo step brings the copies back.
    mcp.ok("undo", json!({}));
    let undone = read(
        &mut mcp,
        "len({o.data.name for o in D.objects if o.name.startswith('Box')})",
    );
    assert!(undone.contains('5'), "{undone}");
    mcp.ok("undo", json!({"redo": true}));

    // Attributes, sharp edges and custom normals are part of a mesh's
    // fingerprint: only the copy that matches in all of them merges.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "grid", "name": "Tile", "location": [0, 8, 0],
               "options": {"x_subdivisions": 3, "y_subdivisions": 3}}),
    );
    mcp.ok(
        "exec",
        json!({"code": "me = D.objects['Tile'].data\n\
                        t = me.attributes.new('tint', 'FLOAT_COLOR', 'POINT')\n\
                        for i, d in enumerate(t.data): d.color = (i * 0.05, 0.5, 0.25, 1)\n\
                        s = me.attributes.get('sharp_edge') or me.attributes.new('sharp_edge', 'BOOLEAN', 'EDGE')\n\
                        s.data[0].value = True\n\
                        me.normals_split_custom_set_from_vertices([(0, 0.6, 0.8)] * len(me.vertices))"}),
    );
    for i in 1..4 {
        mcp.ok(
            "object",
            json!({"action": "duplicate", "objects": ["Tile"], "location": [2.0 * i as f64, 8.0, 0.0]}),
        );
    }
    mcp.ok(
        "exec",
        json!({"code": "D.objects['Tile.002'].data.attributes['tint'].data[0].color = (1, 0, 0, 1)\n\
                        me = D.objects['Tile.003'].data\n\
                        me.normals_split_custom_set_from_vertices([(0, 0, 1)] * len(me.vertices))"}),
    );
    let tiles = mcp.ok(
        "file",
        json!({"action": "dedupe", "dry_run": true, "kinds": ["meshes"]}),
    );
    let tile_mesh = |mcp: &mut Mcp, o: &str| -> String {
        read(mcp, &format!("D.objects['{o}'].data.name"))
            .trim()
            .trim_start_matches("=> ")
            .trim_matches('\'')
            .to_string()
    };
    let keep = tile_mesh(&mut mcp, "Tile");
    let twin = tile_mesh(&mut mcp, "Tile.001");
    assert_eq!(tiles.data["merged"]["meshes"], 1, "{}", tiles.text);
    assert_eq!(
        tiles.data["meshes"],
        json!([{"keep": keep, "merged": [twin], "users": 2,
                "bytes": tiles.data["meshes"][0]["bytes"], "mb": tiles.data["meshes"][0]["mb"]}]),
        "{}",
        tiles.text
    );

    // What dedupe must never merge: vertex-only meshes with other coordinates,
    // a face attribute on permuted faces, material copies that differ only in
    // a color ramp, curve points, keyframes or a custom property, and an image
    // with unsaved changes. Their exact twins do merge.
    mcp.ok(
        "exec",
        json!({"code": r#"
def link(name, me):
    o = D.objects.new(name, me)
    C.scene.collection.objects.link(o)
def pts(name, coords):
    me = D.meshes.new(name)
    me.from_pydata(coords, [], [])
    me.update()
    link(name, me)
pts('PtsA', [(0, 0, 0), (1, 0, 0), (2, 0, 0)])
pts('PtsB', [(5, 5, 5), (9, 9, 9), (-3, 0, 1)])
pts('PtsC', [(0, 0, 0), (1, 0, 0), (2, 0, 0)])
corners = [(0, 0, 0), (1, 0, 0), (0, 1, 0), (0, 0, 1), (1, 0, 1), (0, 1, 1)]
def tri(name, faces):
    me = D.meshes.new(name)
    me.from_pydata(corners, [], faces)
    me.update()
    me.attributes.new('tag', 'INT', 'FACE').data.foreach_set('value', [0, 1])
    link(name, me)
tri('TriA', [(0, 1, 2), (3, 4, 5)])
tri('TriB', [(3, 4, 5), (0, 1, 2)])
tri('TriC', [(0, 1, 2), (3, 4, 5)])
def stone(name, edit=None):
    m = D.materials.new(name)
    if m.node_tree is None:
        m.use_nodes = True
    m.use_fake_user = True
    r = m.node_tree.nodes.new('ShaderNodeValToRGB'); r.name = 'Ramp'
    c = m.node_tree.nodes.new('ShaderNodeRGBCurve'); c.name = 'Curve'
    if edit:
        edit(m, r, c)
stone('Stone')
stone('Stone.001')
stone('Stone.002', lambda m, r, c: setattr(r.color_ramp.elements[0], 'color', (1, 0, 0, 1)))
stone('Stone.003', lambda m, r, c: c.mapping.curves[3].points.new(0.5, 0.8))
stone('Stone.004', lambda m, r, c: m.node_tree.nodes['Principled BSDF'].inputs['Roughness'].keyframe_insert('default_value', frame=1))
def set_lod(m, r, c):
    m['lod'] = 2
stone('Stone.005', set_lod)
"#}),
    );
    let tex = before.to_str().unwrap().replace('\\', "/");
    mcp.ok(
        "exec",
        json!({"code": format!(
            "for n in ('CleanA', 'CleanB', 'DirtyCopy'):\n    i = D.images.load('{tex}', check_existing=False)\n    i.name = n\n    i.use_fake_user = True\n\
             D.images['DirtyCopy'].pixels[0] = 0.5\nD.images['DirtyCopy'].is_dirty"
        )}),
    );
    let guard = mcp.ok("file", json!({"action": "dedupe", "dry_run": true}));
    // Every member of the group a datablock is in, sorted; None when alone.
    let members = |kind: &str, name: &str| -> Option<Vec<String>> {
        guard.data[kind].as_array().unwrap().iter().find_map(|g| {
            let mut all: Vec<String> = g["merged"]
                .as_array()
                .unwrap()
                .iter()
                .chain(std::iter::once(&g["keep"]))
                .map(|n| n.as_str().unwrap().to_string())
                .collect();
            all.sort();
            all.iter().any(|n| n == name).then_some(all)
        })
    };
    let pair = |a: &str, b: &str| Some(vec![a.to_string(), b.to_string()]);
    assert_eq!(
        members("meshes", "PtsA"),
        pair("PtsA", "PtsC"),
        "{}",
        guard.text
    );
    assert_eq!(members("meshes", "PtsB"), None, "{}", guard.text);
    assert_eq!(
        members("meshes", "TriA"),
        pair("TriA", "TriC"),
        "{}",
        guard.text
    );
    assert_eq!(members("meshes", "TriB"), None, "{}", guard.text);
    assert_eq!(
        members("materials", "Stone"),
        pair("Stone", "Stone.001"),
        "{}",
        guard.text
    );
    for other in ["Stone.002", "Stone.003", "Stone.004", "Stone.005"] {
        assert_eq!(members("materials", other), None, "{other}: {}", guard.text);
    }
    assert_eq!(members("images", "DirtyCopy"), None, "{}", guard.text);
    let clean = members("images", "CleanA").expect("clean copies merge");
    assert!(clean.iter().any(|n| n == "CleanB"), "{clean:?}");
    assert!(!clean.iter().any(|n| n == "DirtyCopy"), "{clean:?}");
    let skipped = |why: &str| guard.data["skipped"][why].as_u64().unwrap_or(0);
    assert!(
        skipped("materials: has an animated node tree") >= 1,
        "{}",
        guard.text
    );
    assert!(
        skipped("images: has unsaved changes") >= 1,
        "{}",
        guard.text
    );
    assert!(guard.text.contains("left alone:"), "{}", guard.text);
    mcp.ok("file", json!({"action": "dedupe"}));
    let after = read(
        &mut mcp,
        "o = D.objects\n\
         (o['PtsC'].data is o['PtsA'].data, o['PtsB'].data is o['PtsA'].data, \
          [tuple(v.co) for v in o['PtsB'].data.vertices], \
          o['TriC'].data is o['TriA'].data, o['TriB'].data is o['TriA'].data, \
          [tuple(p.vertices) for p in o['TriB'].data.polygons], \
          [d.value for d in o['TriB'].data.attributes['tag'].data], \
          sorted(m.name for m in D.materials if m.name.startswith('Stone')), \
          round(D.images['DirtyCopy'].pixels[0], 2), D.images['DirtyCopy'].is_dirty, \
          [i.use_fake_user for i in D.images if i.filepath.endswith('before.png') and not i.is_dirty])",
    );
    assert!(
        after.contains("(True, False, [(5.0, 5.0, 5.0), (9.0, 9.0, 9.0), (-3.0, 0.0, 1.0)], True, False, [(3, 4, 5), (0, 1, 2)], [0, 1], ['Stone', 'Stone.002', 'Stone.003', 'Stone.004', 'Stone.005'], 0.5, True, [True])"),
        "{after}"
    );

    // Delete: a dry run lists the modifier that uses the cutter.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "Wall", "options": {"size": 3},
               "location": [0, -6, 1.5]}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "Cutter", "location": [0, -6, 1.5]}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "empty", "name": "CutterPivot", "parent": "Cutter"}),
    );
    mcp.ok(
        "modifier",
        json!({"objects": ["Wall"], "type": "BOOLEAN", "props": {"object": "Cutter"}}),
    );
    let rev = revision(&mut mcp);
    let dry = mcp.ok(
        "object",
        json!({"action": "delete", "objects": ["Cutter"], "dry_run": true}),
    );
    let refs = dry.data["references"].as_array().unwrap();
    assert!(
        refs.iter()
            .any(|r| r["kind"] == "modifier" && r["by"] == "Wall" && r["object"] == "Cutter"),
        "{}",
        dry.text
    );
    assert!(
        refs.iter()
            .any(|r| r["kind"] == "child" && r["by"] == "CutterPivot"),
        "{}",
        dry.text
    );
    assert_eq!(dry.data["data_removed"], json!(["Cutter"]), "{}", dry.text);
    assert!(read(&mut mcp, "'Cutter' in D.objects").contains("True"));
    assert_eq!(revision(&mut mcp), rev, "a dry run changes nothing");
    let with_children = mcp.ok(
        "object",
        json!({"action": "delete", "objects": ["Cutter"], "dry_run": true, "include_children": true}),
    );
    let names: Vec<&str> = with_children.data["objects"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|o| o["name"].as_str())
        .collect();
    assert_eq!(names, ["Cutter", "CutterPivot"], "{}", with_children.text);
    let unlinked = mcp.ok(
        "object",
        json!({"action": "delete", "objects": ["Cutter"], "mode": "unlink", "include_children": true}),
    );
    assert!(unlinked.text.contains("still point"), "{}", unlinked.text);
    let kept = read(
        &mut mcp,
        "(D.objects['Wall'].modifiers[0].object.name, len(D.objects['Cutter'].users_collection), 'CutterPivot' in C.scene.objects)",
    );
    assert!(kept.contains("('Cutter', 0, False)"), "{kept}");
    let bad = mcp.call(
        "object",
        json!({"action": "delete", "objects": ["Wall"], "mode": "erase"}),
    );
    assert!(
        bad.error && bad.text.contains("delete_data, unlink"),
        "{}",
        bad.text
    );

    // Collections: nested create, rename, reparent and flags.
    mcp.ok(
        "object",
        json!({"action": "collection", "collection": "Lot_A", "options": {"mode": "create"}}),
    );
    let made = mcp.ok(
        "object",
        json!({"action": "collection", "collection": "Lot_A_Furn", "parent": "Lot_A",
               "objects": ["Cone", "Cone_twin"], "options": {"mode": "create", "hide_select": true}}),
    );
    assert_eq!(
        made.data["path"],
        json!(["Scene Collection", "Lot_A", "Lot_A_Furn"]),
        "{}",
        made.text
    );
    let renamed = mcp.ok(
        "object",
        json!({"action": "collection", "collection": "Lot_A_Furn", "name": "Furniture",
               "options": {"mode": "rename"}}),
    );
    assert_eq!(
        renamed.data["path"],
        json!(["Scene Collection", "Lot_A", "Furniture"]),
        "{}",
        renamed.text
    );
    assert_eq!(renamed.data["flags"]["hide_select"], true);
    let dup = mcp.call(
        "object",
        json!({"action": "collection", "collection": "Lot_A", "options": {"mode": "create"}}),
    );
    assert!(dup.error && dup.text.contains("reparent"), "{}", dup.text);
    let cycle = mcp.call(
        "object",
        json!({"action": "collection", "collection": "Lot_A", "parent": "Furniture",
               "options": {"mode": "reparent"}}),
    );
    assert!(
        cycle.error && cycle.text.contains("children"),
        "{}",
        cycle.text
    );
    mcp.ok(
        "object",
        json!({"action": "collection", "collection": "Furniture",
               "options": {"mode": "reparent", "hide_render": true}}),
    );
    let tree = read(
        &mut mcp,
        "c = D.collections['Furniture']\n(c.name in C.scene.collection.children, c.name in D.collections['Lot_A'].children, \
         c.hide_render, c.hide_select, sorted(o.name for o in c.objects))",
    );
    assert!(
        tree.contains("(True, False, True, True, ['Cone', 'Cone_twin'])"),
        "{tree}"
    );

    // Proxies change the viewport only, and clear restores them.
    mcp.ok(
        "object",
        json!({"action": "proxy", "objects": ["Box", "Box.001"], "options": {"display": "wire"}}),
    );
    mcp.ok(
        "object",
        json!({"action": "proxy", "objects": ["Hidden"], "options": {"decimate": 0.25}}),
    );
    // The heavy report counts a proxied object unproxied, and says so.
    mcp.ok(
        "object",
        json!({"action": "proxy", "objects": ["Box.002"], "options": {"decimate": 0.5}}),
    );
    let proxied_heavy = mcp.ok(
        "measure",
        json!({"action": "check", "profile": "heavy", "top": 100}),
    );
    let row = proxied_heavy.data["top"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "Box.002")
        .cloned()
        .expect("Box.002 in the report");
    assert_eq!(row["proxy_ratio"], 0.5, "{}", proxied_heavy.text);
    assert_eq!(
        row["render_tris"].as_u64().unwrap(),
        row["tris"].as_u64().unwrap() * 2,
        "{}",
        proxied_heavy.text
    );
    assert!(
        proxied_heavy.text.contains("viewport proxy decimate 0.5"),
        "{}",
        proxied_heavy.text
    );
    let proxied = read(
        &mut mcp,
        "m = D.objects['Hidden'].modifiers['Proxy Decimate']\n\
         (D.objects['Box'].display_type, m.ratio, m.show_viewport, m.show_render)",
    );
    assert!(proxied.contains("('WIRE', 0.25, True, False)"), "{proxied}");
    let bad = mcp.call(
        "object",
        json!({"action": "proxy", "objects": ["Lot_A"], "options": {"decimate": 2}}),
    );
    assert!(bad.error, "{}", bad.text);
    let bad = mcp.call(
        "object",
        json!({"action": "proxy", "objects": ["Box"], "options": {"display": "boxes"}}),
    );
    assert!(
        bad.error && bad.text.contains("bounds, wire"),
        "{}",
        bad.text
    );
    mcp.ok(
        "object",
        json!({"action": "proxy", "objects": ["Box", "Box.001", "Box.002", "Hidden"], "options": {"clear": true}}),
    );
    let cleared = read(
        &mut mcp,
        "(D.objects['Box'].display_type, D.objects['Box.001'].display_type, len(D.objects['Hidden'].modifiers), \
         '_bmcp_proxy_display' in D.objects['Box'])",
    );
    assert!(
        cleared.contains("('TEXTURED', 'TEXTURED', 1, False)"),
        "{cleared}"
    );

    // Instances of a collection on a grid, paged.
    mcp.ok(
        "object",
        json!({"action": "collection", "collection": "Proto", "options": {"mode": "create"}}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "ProtoBox", "options": {"size": 0.3},
               "collection": "Proto"}),
    );
    mcp.ok(
        "object",
        json!({"action": "collection", "collection": "Proto", "options": {"mode": "exclude", "exclude": true}}),
    );
    let steps: Vec<Value> = (0..6)
        .map(|i| {
            json!({"op": "object", "args": {"action": "create", "kind": "instance",
                   "name": format!("Grid_{i}"), "options": {"collection": "Proto"},
                   "location": [10.0 + 2.0 * (i % 3) as f64, 2.0 * (i / 3) as f64, 0.0]}})
        })
        .collect();
    mcp.ok("batch", json!({"steps": steps}));
    let page = mcp.ok(
        "scene",
        json!({"instances": true, "name": "Grid_*", "limit": 4}),
    );
    let p = &page.data;
    assert_eq!(p["total"], 6, "{}", page.text);
    let rows = p["instances"].as_array().unwrap();
    assert_eq!(rows.len(), 4, "{}", page.text);
    assert_eq!(rows[0]["prototype"], "ProtoBox");
    assert_eq!(rows[0]["collection"], "Proto");
    assert_eq!(rows[0]["type"], "collection");
    assert!(page.text.contains("offset=4"), "{}", page.text);
    let rest = mcp.ok(
        "scene",
        json!({"instances": true, "name": "Grid_*", "limit": 4, "offset": 4}),
    );
    let rest_rows = rest.data["instances"].as_array().unwrap();
    assert_eq!(rest_rows.len(), 2, "{}", rest.text);
    let mut seen: Vec<(String, f64, f64)> = rows
        .iter()
        .chain(rest_rows)
        .map(|r| {
            (
                r["instancer"].as_str().unwrap().to_string(),
                r["matrix"][0][3].as_f64().unwrap(),
                r["matrix"][1][3].as_f64().unwrap(),
            )
        })
        .collect();
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    for (i, (name, x, y)) in seen.iter().enumerate() {
        assert_eq!(name, &format!("Grid_{i}"));
        assert!((x - (10.0 + 2.0 * (i % 3) as f64)).abs() < 1e-6, "{seen:?}");
        assert!((y - 2.0 * (i / 3) as f64).abs() < 1e-6, "{seen:?}");
    }
    let inst = mcp.ok(
        "scene",
        json!({"name": "Grid_1", "fields": ["inst", "tris", "matrix"]}),
    );
    let row = &inst.data["objects"][0];
    assert_eq!(row["inst"]["type"], "collection", "{}", inst.text);
    assert_eq!(row["inst"]["count"], 1);
    assert_eq!(row["inst"]["tris"], 12);
    assert_eq!(row["matrix"][0][3], 12.0);

    // Light and camera columns.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "area", "name": "Softbox", "options": {"energy": 250}}),
    );
    mcp.ok(
        "set",
        json!({"target": "object:Softbox", "values": {"data.shape": "RECTANGLE", "data.size": 2.0,
               "data.size_y": 0.5, "data.use_temperature": true, "data.temperature": 4500.0}}),
    );
    mcp.ok(
        "set",
        json!({"target": "object:Camera", "values": {"data.lens": 35.0, "data.shift_x": 0.125,
               "data.clip_end": 250.0}}),
    );
    let cols = mcp.ok(
        "scene",
        json!({"types": ["LIGHT", "CAMERA"], "fields": ["light", "cam", "props"]}),
    );
    let rows = cols.data["objects"].as_array().unwrap();
    let find = |name: &str| rows.iter().find(|r| r["name"] == name).unwrap().clone();
    let light = find("Softbox")["light"].clone();
    assert_eq!(light["type"], "AREA", "{}", cols.text);
    assert_eq!(light["power"], 250.0);
    assert_eq!(light["unit"], "W");
    assert_eq!(light["temperature"], 4500.0);
    assert_eq!(light["shape"], "RECTANGLE");
    assert_eq!(light["size"], json!([2.0, 0.5]));
    let cam = find("Camera")["cam"].clone();
    assert_eq!(cam["type"], "PERSP", "{}", cols.text);
    assert_eq!(cam["lens"], 35.0);
    assert_eq!(cam["shift"], json!([0.125, 0.0]));
    assert_eq!(cam["clip"][1], 250.0);
    assert!(cam["fov_deg"].as_f64().unwrap() > 50.0);
    assert!(
        cols.text.contains("light AREA 250 W") && cols.text.contains("cam PERSP 35 mm"),
        "{}",
        cols.text
    );
    let plain = mcp.ok("scene", json!({}));
    assert!(plain.data.is_null(), "the plain overview stays text only");

    // An action without a dry run refuses one instead of running; an
    // instance page never exceeds 1000 rows.
    let count = |mcp: &mut Mcp| read(mcp, "len(D.objects)");
    let objects_before = count(&mut mcp);
    let refused = mcp.call(
        "object",
        json!({"action": "create", "kind": "cube", "name": "NoDry", "dry_run": true}),
    );
    assert!(
        refused.error && refused.text.contains("dry_run is only for delete"),
        "{}",
        refused.text
    );
    assert_eq!(
        count(&mut mcp),
        objects_before,
        "create ran despite dry_run"
    );
    let capped = mcp.ok("scene", json!({"instances": true, "limit": 100000}));
    assert_eq!(capped.data["limit"], 1000, "{}", capped.text);
    assert!(capped.text.contains("limit capped"), "{}", capped.text);

    // A read-only server takes the dry runs and the reports, in a batch too,
    // and refuses the real ones; nothing changes.
    let state = "(len(D.meshes), len(D.materials), len(D.images), len(D.objects))";
    let (rev_ro, state_ro) = (revision(&mut mcp), read(&mut mcp, state));
    let mut ro = Mcp::start_with(&["--read-only", "--pid", &pid]);
    let plan = ro.ok("file", json!({"action": "dedupe", "dry_run": true}));
    assert_eq!(plan.data["dry_run"], true, "{}", plan.text);
    let look = ro.ok(
        "object",
        json!({"action": "delete", "objects": ["Wall"], "dry_run": true}),
    );
    assert!(look.text.contains("Dry run"), "{}", look.text);
    ro.ok("measure", json!({"action": "check", "profile": "heavy"}));
    ro.ok("scene", json!({"instances": true, "limit": 2}));
    let reads = ro.ok(
        "batch",
        json!({"steps": [
            {"op": "file", "args": {"action": "dedupe", "dry_run": true}},
            {"op": "object", "args": {"action": "delete", "objects": ["Wall"], "dry_run": true}}]}),
    );
    assert!(reads.text.contains("only read"), "{}", reads.text);
    for (tool, args) in [
        ("file", json!({"action": "dedupe"})),
        ("object", json!({"action": "delete", "objects": ["Wall"]})),
        (
            "object",
            json!({"action": "proxy", "objects": ["Wall"], "options": {"display": "wire"}}),
        ),
        (
            "object",
            json!({"action": "collection", "collection": "Nope", "options": {"mode": "create"}}),
        ),
    ] {
        let denied = ro.call(tool, args.clone());
        assert!(
            denied.error && denied.text.contains("read-only"),
            "{tool} {args}: {}",
            denied.text
        );
    }
    for step in [
        json!({"op": "file", "args": {"action": "dedupe"}}),
        json!({"op": "object", "args": {"action": "delete", "objects": ["Wall"]}}),
    ] {
        let denied = ro.call("batch", json!({"steps": [step]}));
        assert!(
            denied.error && denied.text.contains("read-only"),
            "{}",
            denied.text
        );
    }
    drop(ro);
    assert_eq!(
        read(&mut mcp, state),
        state_ro,
        "a read-only server changed the scene"
    );
    assert_eq!(revision(&mut mcp), rev_ro);

    let _ = std::fs::remove_dir_all(&dir);
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn review_sheets_overlay_and_camera_paths() {
    fn revision(mcp: &mut Mcp) -> u64 {
        let info = mcp.ok("file", json!({}));
        info.data["revision"]
            .as_u64()
            .unwrap_or_else(|| panic!("no revision in {}", info.data))
    }
    fn png(path: &std::path::Path, w: u32, h: u32, rgb: [u8; 3]) {
        image::RgbImage::from_pixel(w, h, image::Rgb(rgb))
            .save(path)
            .unwrap();
    }
    // What look must leave exactly as it found it.
    let state = json!({"read_only": true, "code": "\
(C.scene.camera.name, len(D.objects), len(D.cameras), len(D.images), C.scene.frame_current, \
C.scene.render.resolution_x, C.scene.view_settings.view_transform, \
tuple(round(v, 5) for v in C.scene.camera.matrix_world.translation), C.scene.camera.data.lens)"});

    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let tmp = std::env::temp_dir().join(format!("bmcp_e2e_review_{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();

    // Three saved viewpoints, with different lenses and aspect ratios.
    mcp.ok(
        "stage",
        json!({"camera": "front", "lens": 35, "targets": ["Cube"]}),
    );
    mcp.ok(
        "stage",
        json!({"viewpoint_action": "save", "viewpoint": "A_Front"}),
    );
    mcp.ok(
        "stage",
        json!({"camera": "iso", "lens": 50, "targets": ["Cube"], "resolution": [800, 800]}),
    );
    mcp.ok(
        "stage",
        json!({"viewpoint_action": "save", "viewpoint": "B_Iso"}),
    );
    mcp.ok(
        "stage",
        json!({"camera": "right", "lens": 85, "shift": [0.1, 0.0], "targets": ["Cube"], "resolution": [1280, 720]}),
    );
    mcp.ok(
        "stage",
        json!({"viewpoint_action": "save", "viewpoint": "C_Right"}),
    );
    let before_state = mcp.ok("exec", state.clone()).text;
    let rev = revision(&mut mcp);

    // One sheet with the three viewpoints, at one revision.
    let sheet = mcp.ok("look", json!({"view": "viewpoints", "size": 256}));
    assert_eq!(sheet.images, 1, "{}", sheet.text);
    let views = sheet.data["views"].as_array().unwrap();
    let labels: Vec<&str> = views.iter().filter_map(|v| v["label"].as_str()).collect();
    assert_eq!(labels, ["A_Front", "B_Iso", "C_Right"], "{}", sheet.text);
    let lenses: Vec<f64> = views
        .iter()
        .map(|v| v["camera"]["lens"].as_f64().unwrap())
        .collect();
    assert_eq!(lenses, [35.0, 50.0, 85.0]);
    assert_eq!(views[2]["camera"]["shift"], json!([0.1, 0.0]));
    assert_eq!(views[1]["resolution"], json!([800, 800]));
    assert_eq!(
        views[0]["camera"]["matrix_world"].as_array().unwrap().len(),
        4
    );
    assert_eq!(views[0]["camera"]["name"], "Stage_Camera");
    assert_eq!(
        sheet.data["revision"], rev,
        "look leaves the revision alone"
    );
    assert_eq!(revision(&mut mcp), rev);
    assert_eq!(mcp.ok("exec", state.clone()).text, before_state);
    let one = mcp.ok(
        "look",
        json!({"view": "viewpoints", "targets": ["B_Iso"], "size": 128, "labels": true}),
    );
    assert_eq!(one.data["views"].as_array().unwrap().len(), 1);
    let missing = mcp.call("look", json!({"view": "viewpoints", "targets": ["Nope"]}));
    assert!(
        missing.error && missing.text.contains("A_Front"),
        "{}",
        missing.text
    );

    // Every camera on a sheet; the scene camera comes back.
    let cams = mcp.ok("look", json!({"view": "cameras", "size": 128}));
    let names: Vec<&str> = cams.data["views"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["label"].as_str())
        .collect();
    assert_eq!(names, ["Camera", "Stage_Camera"], "{}", cams.text);
    assert_eq!(mcp.ok("exec", state.clone()).text, before_state);
    let cam = mcp.ok("look", json!({"view": "camera", "size": 128}));
    assert_eq!(cam.data["camera"]["name"], "Stage_Camera");
    assert_eq!(cam.data["camera"]["lens"], 85.0);
    assert_eq!(cam.data["camera"]["shift"], json!([0.1, 0.0]));

    // A free pose touches no camera.
    let pose = mcp.ok(
        "look",
        json!({"pose": {"eye": [6, -6, 4], "target": [0, 0, 0]}, "size": 128, "labels": true}),
    );
    assert_eq!(pose.images, 1, "{}", pose.text);
    assert_eq!(pose.data["pose"]["lens"], 35.0);
    let m = &pose.data["camera"]["matrix_world"];
    assert_eq!(
        [&m[0][3], &m[1][3], &m[2][3]],
        [&json!(6.0), &json!(-6.0), &json!(4.0)]
    );
    assert!(
        pose.data["labels"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["object"] == "Cube" && l["in_view"] == true),
        "{}",
        pose.data
    );
    assert_eq!(mcp.ok("exec", state.clone()).text, before_state);
    let same = mcp.call(
        "look",
        json!({"pose": {"eye": [1, 1, 1], "target": [1, 1, 1]}}),
    );
    assert!(
        same.error && same.text.contains("different points"),
        "{}",
        same.text
    );

    // A plan cut through the cube at its middle.
    let plan = mcp.ok(
        "look",
        json!({"section": {"point": [0, 0, 0], "normal": [0, 0, 1]}, "targets": ["Cube"], "size": 128}),
    );
    assert_eq!(plan.data["camera"]["type"], "ORTHO", "{}", plan.text);
    assert!((plan.data["section"]["width"].as_f64().unwrap() - 2.0).abs() < 1e-3);
    assert!((plan.data["section"]["depth"].as_f64().unwrap() - 1.0).abs() < 1e-3);
    let empty = mcp.call(
        "look",
        json!({"section": {"point": [0, 0, -5], "normal": [0, 0, 1]}, "targets": ["Cube"]}),
    );
    assert!(
        empty.error && empty.text.contains("flip the normal"),
        "{}",
        empty.text
    );
    assert_eq!(mcp.ok("exec", state.clone()).text, before_state);

    // The camera view over a generated photo: same aspect, then a square one.
    let photo = tmp.join("photo.png");
    png(&photo, 320, 180, [30, 160, 40]);
    let over = mcp.ok(
        "look",
        json!({"view": "camera", "overlay": photo, "overlay_opacity": 0.4, "size": 256}),
    );
    assert_eq!(over.images, 1, "{}", over.text);
    assert_eq!(
        over.data["overlay"]["aspect_mismatch"], false,
        "{}",
        over.text
    );
    assert_eq!(over.data["overlay"]["photo_size"], json!([320, 180]));
    assert!(over.text.contains("40% over the photo"), "{}", over.text);
    let square = tmp.join("square.png");
    png(&square, 100, 100, [200, 200, 200]);
    let edges = mcp.ok(
        "look",
        json!({"view": "camera", "overlay": square, "overlay_mode": "edges", "size": 256}),
    );
    assert_eq!(edges.data["overlay"]["aspect_mismatch"], true);
    assert!(edges.text.contains("WARNING"), "{}", edges.text);
    let not_here = mcp.call("look", json!({"view": "angles", "overlay": photo}));
    assert!(not_here.error && not_here.text.contains("view=camera or pose"));
    assert_eq!(mcp.ok("exec", state.clone()).text, before_state);

    // Statistics of a black image.
    let black = tmp.join("black.png");
    png(&black, 64, 48, [0, 0, 0]);
    let stats = mcp.ok(
        "look",
        json!({"view": "image", "targets": [black], "stats": true}),
    );
    let s = &stats.data["stats"][0];
    assert_eq!(s["near_black_pct"], 100.0, "{}", stats.text);
    assert_eq!(s["clipped_pct"], 0.0);
    assert_eq!(s["mean_luminance"], 0.0);
    assert_eq!(s["histogram_pct"].as_array().unwrap().len(), 16);
    assert_eq!(s["histogram_pct"][0], 100.0);
    assert_eq!(s["size"], json!([64, 48]));
    assert!(stats.text.contains("very dark"), "{}", stats.text);
    let bad = mcp.call("look", json!({"view": "camera", "stats": true}));
    assert!(bad.error && bad.text.contains("view=image"), "{}", bad.text);
    // Transparent pixels are left out: a texture whose right half is clear is
    // measured on its opaque white left half only.
    let clear = tmp.join("half_clear.png");
    image::RgbaImage::from_fn(64, 48, |x, _| {
        if x < 32 {
            image::Rgba([255, 255, 255, 255])
        } else {
            image::Rgba([0, 0, 0, 0])
        }
    })
    .save(&clear)
    .unwrap();
    let half = mcp.ok(
        "look",
        json!({"view": "image", "targets": [clear], "stats": true}),
    );
    let h = &half.data["stats"][0];
    assert_eq!(h["pixels"], 32 * 48, "{}", half.text);
    assert_eq!(h["near_black_pct"], 0.0, "{}", half.text);
    assert!(
        h["mean_luminance"].as_f64().unwrap() > 0.99,
        "{}",
        half.text
    );
    assert_eq!(h["verdict"], "overexposed", "{}", half.text);

    // A 48-frame orbit around the cube on its own camera.
    let orbit = mcp.ok(
        "animate",
        json!({"action": "camera_path", "mode": "orbit", "targets": ["Cube"], "frames": 48}),
    );
    assert_eq!(orbit.data["camera"], "PathCamera", "{}", orbit.text);
    assert_eq!(orbit.data["created"], true);
    assert_eq!(orbit.data["keys"], 48);
    assert_eq!(orbit.data["loops"], true);
    assert_eq!(orbit.data["previous_camera"], "Stage_Camera");
    assert!(orbit.data["revision"].as_u64().unwrap() > rev);
    let timing = mcp.ok(
        "exec",
        json!({"read_only": true, "code": "(C.scene.frame_start, C.scene.frame_end, C.scene.camera.name)"}),
    );
    assert!(
        timing.text.contains("(1, 48, 'PathCamera')"),
        "{}",
        timing.text
    );
    let keys = mcp.ok("animate", json!({"target": "object:PathCamera"}));
    assert!(
        keys.text.contains("location[0]: 48 key(s)")
            && keys.text.contains("rotation_euler[2]: 48 key(s)"),
        "{}",
        keys.text
    );
    let frames = mcp.ok(
        "look",
        json!({"view": "frames", "frames": [1, 13], "size": 128}),
    );
    let f = frames.data["frames"].as_array().unwrap();
    assert_eq!(f.len(), 2, "{}", frames.text);
    assert_eq!(f[0]["camera"]["name"], "PathCamera");
    assert_ne!(
        f[0]["camera"]["matrix_world"],
        f[1]["camera"]["matrix_world"]
    );
    // Again: the path is replaced, not added to.
    let again = mcp.ok(
        "animate",
        json!({"action": "camera_path", "targets": ["Cube"], "frames": 24, "degrees": 90, "radius": 5, "height": 2}),
    );
    assert_eq!(again.data["created"], false);
    assert_eq!(again.data["ease"], "ease_in_out");
    assert!(again.text.contains("Replaced"), "{}", again.text);
    let keys = mcp.ok("animate", json!({"target": "object:PathCamera"}));
    assert!(
        keys.text.contains("location[0]: 24 key(s)"),
        "{}",
        keys.text
    );
    // Only whole turns loop: 540 degrees ends on its end angle (450 = +Y
    // from the centre) and eases by default; 720 loops and stays linear.
    let turns = mcp.ok(
        "animate",
        json!({"action": "camera_path", "targets": ["Cube"], "frames": 24, "degrees": 540, "radius": 5, "height": 2}),
    );
    assert_eq!(turns.data["loops"], false, "{}", turns.text);
    assert_eq!(turns.data["ease"], "ease_in_out");
    assert!(!turns.text.contains("so it loops"), "{}", turns.text);
    let (cx, cy) = (
        turns.data["center"][0].as_f64().unwrap(),
        turns.data["center"][1].as_f64().unwrap(),
    );
    let at_end = mcp.ok(
        "exec",
        json!({"read_only": true, "code": format!("C.scene.frame_set(C.scene.frame_end)\n\
c = D.objects['PathCamera'].location\n\
abs(c.x - {cx}) < 1e-3 and abs(c.y - ({cy} + 5)) < 1e-3 and abs(c.z - 2) < 1e-3")}),
    );
    assert!(at_end.text.contains("True"), "{}", at_end.text);
    let linear = mcp.ok(
        "animate",
        json!({"action": "camera_path", "targets": ["Cube"], "frames": 24, "degrees": 540, "ease": "linear"}),
    );
    assert_eq!(linear.data["loops"], false, "{}", linear.text);
    let twice = mcp.ok(
        "animate",
        json!({"action": "camera_path", "targets": ["Cube"], "frames": 24, "degrees": 720}),
    );
    assert_eq!(twice.data["loops"], true, "{}", twice.text);
    assert_eq!(twice.data["ease"], "linear");
    let wrong = mcp.call(
        "animate",
        json!({"action": "camera_path", "mode": "orbit", "curve": "X"}),
    );
    assert!(
        wrong.error && wrong.text.contains("mode=curve"),
        "{}",
        wrong.text
    );

    // Through the saved viewpoints, keying lens too.
    let fly = mcp.ok(
        "animate",
        json!({"action": "camera_path", "mode": "viewpoints", "key_frames": [1, 30, 60]}),
    );
    assert_eq!(
        fly.data["viewpoints"],
        json!(["A_Front", "B_Iso", "C_Right"]),
        "{}",
        fly.text
    );
    assert_eq!(fly.data["frame_end"], 60);
    let lens = mcp.ok(
        "exec",
        json!({"read_only": true, "code": "cam = D.objects['PathCamera']\n\
[ (C.scene.frame_set(f), round(cam.data.lens, 3), round(cam.data.shift_x, 3))[1:] for f in (1, 30, 60) ]"}),
    );
    assert!(
        lens.text
            .contains("[(35.0, 0.0), (50.0, 0.0), (85.0, 0.1)]"),
        "{}",
        lens.text
    );

    // Curves with several splines, their lengths, a profile and a rebuild.
    let path = mcp.ok(
        "object",
        json!({"action": "create", "kind": "curve", "name": "QA_Path", "location": [0, 0, 0],
        "options": {"splines": [
            {"points": [[0, 0, 0], [3, 0, 0], [3, 4, 0]]},
            {"points": [[0, 0, 1], [2, 0, 1]], "type": "BEZIER",
             "handles_left": [[-0.5, 0, 1], [1.5, 0, 1]],
             "handles_right": [[0.5, 0, 1], [2.5, 0, 1]], "radius": [1, 0.5], "tilt": 30}
        ]}}),
    );
    let splines = path.data["splines"].as_array().unwrap();
    assert_eq!(splines.len(), 2, "{}", path.text);
    assert!((splines[0]["length"].as_f64().unwrap() - 7.0).abs() < 1e-4);
    assert!((splines[1]["length"].as_f64().unwrap() - 2.0).abs() < 1e-3);
    assert!((path.data["total_length"].as_f64().unwrap() - 9.0).abs() < 1e-3);
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "curve", "name": "QA_Profile",
               "options": {"points": [[-0.05, 0, 0], [0.05, 0, 0], [0.05, 0.1, 0], [-0.05, 0.1, 0]],
                           "closed": true}}),
    );
    let rail = mcp.ok(
        "object",
        json!({"action": "create", "kind": "curve", "name": "QA_Rail",
               "options": {"points": [[0, -2, 0], [4, -2, 0]], "profile": "QA_Profile"}}),
    );
    assert!(rail.text.contains("Profile: 'QA_Profile'"), "{}", rail.text);
    let rail_mode = mcp.ok(
        "exec",
        json!({"read_only": true, "code": "c = D.objects['QA_Rail'].data\n(c.bevel_mode, c.bevel_object.name)"}),
    );
    assert!(
        rail_mode.text.contains("('OBJECT', 'QA_Profile')"),
        "{}",
        rail_mode.text
    );
    let bad_profile = mcp.call(
        "object",
        json!({"action": "create", "kind": "curve", "name": "QA_Bad",
               "options": {"points": [[0, 0, 0], [1, 0, 0]], "profile": "Cube"}}),
    );
    assert!(
        bad_profile.error && bad_profile.text.contains("QA_Profile"),
        "{}",
        bad_profile.text
    );
    let rebuilt = mcp.ok(
        "object",
        json!({"action": "create", "kind": "curve", "name": "QA_Path",
               "options": {"replace": true, "splines": [{"points": [[0, 0, 0], [0, 10, 0]]}]}}),
    );
    assert_eq!(rebuilt.data["replaced"], true, "{}", rebuilt.text);
    assert_eq!(rebuilt.data["object"], "QA_Path");
    assert!((rebuilt.data["total_length"].as_f64().unwrap() - 10.0).abs() < 1e-4);
    let handles = mcp.call(
        "object",
        json!({"action": "create", "kind": "curve",
               "options": {"splines": [{"points": [[0, 0, 0], [1, 0, 0]], "type": "BEZIER",
                                        "handles_left": [[0, 0, 0]]}]}}),
    );
    assert!(
        handles.error && handles.text.contains("one per point"),
        "{}",
        handles.text
    );

    // Along the curve with Follow Path and Track To.
    let along = mcp.ok(
        "animate",
        json!({"action": "camera_path", "mode": "curve", "curve": "QA_Path", "targets": ["Cube"],
               "frames": 30}),
    );
    assert_eq!(along.data["curve_length"], 10.0, "{}", along.text);
    let rig = mcp.ok(
        "exec",
        json!({"read_only": true, "code": "cam = D.objects['PathCamera']\n\
([c.type for c in cam.constraints], cam.constraints['PathTrack'].target.name, C.scene.frame_end)"}),
    );
    assert!(
        rig.text
            .contains("(['FOLLOW_PATH', 'TRACK_TO'], 'PathCamera_Target', 30)"),
        "{}",
        rig.text
    );
    let keys = mcp.ok("animate", json!({"target": "object:PathCamera"}));
    assert!(keys.text.contains("offset_factor"), "{}", keys.text);
    assert!(!keys.text.contains("location"), "{}", keys.text);

    // A checkpoint, one object moved, and the diff names exactly that one.
    let checkpoint = tmp.join("checkpoint.blend");
    mcp.ok("file", json!({"action": "save_copy", "path": checkpoint}));
    let clean = mcp.ok("file", json!({"action": "diff", "path": checkpoint}));
    assert_eq!(clean.data["modified"], json!([]), "{}", clean.text);
    assert_eq!(clean.data["added"], json!([]));
    mcp.ok(
        "object",
        json!({"action": "transform", "objects": ["Cube"], "location": [1.5, 0, 0], "relative": true}),
    );
    let rev = revision(&mut mcp);
    let diff = mcp.ok("file", json!({"action": "diff", "path": checkpoint}));
    let modified = diff.data["modified"].as_array().unwrap();
    assert_eq!(modified.len(), 1, "{}", diff.text);
    assert_eq!(modified[0]["object"], "Cube");
    assert_eq!(modified[0]["changed"], json!(["transform"]));
    assert!(diff.text.contains("moved by (1.5, 0, 0)"), "{}", diff.text);
    assert_eq!(diff.data["added"], json!([]));
    assert_eq!(diff.data["removed"], json!([]));
    assert!(diff.data["unchanged"].as_u64().unwrap() >= 5);
    assert_eq!(revision(&mut mcp), rev, "diff only reads");
    mcp.ok(
        "object",
        json!({"action": "delete", "objects": ["QA_Rail"]}),
    );
    let gone = mcp.ok("file", json!({"action": "diff", "path": checkpoint}));
    assert_eq!(gone.data["removed"], json!(["QA_Rail"]), "{}", gone.text);
    let no_file = mcp.call(
        "file",
        json!({"action": "diff", "path": tmp.join("none.blend")}),
    );
    assert!(
        no_file.error && no_file.text.contains("not found"),
        "{}",
        no_file.text
    );

    // Degenerate or extreme values for the new fields: refused cleanly, never
    // a bridge bug, and the scene keeps answering at the same revision.
    let not_blend = tmp.join("notes.txt");
    std::fs::write(&not_blend, "not a blend file").unwrap();
    let rev = revision(&mut mcp);
    let hostile = [
        ("look", json!({"view": "pose"})),
        ("look", json!({"view": "section"})),
        (
            "look",
            json!({"section": {"point": [0, 0, 0], "normal": [0, 0, 0]}}),
        ),
        (
            "look",
            json!({"pose": {"eye": [0, 0, 1e308], "target": [0, 0, 0]}}),
        ),
        (
            "look",
            json!({"pose": {"eye": [5, 5, 5], "target": [0, 0, 0], "lens": -5}}),
        ),
        ("look", json!({"view": "camera", "overlay": not_blend})),
        ("look", json!({"view": "camera", "overlay": ""})),
        (
            "look",
            json!({"view": "image", "targets": [not_blend], "stats": true}),
        ),
        ("animate", json!({"action": "camera_path", "frames": 0})),
        (
            "animate",
            json!({"action": "camera_path", "frames": 4294967296u64}),
        ),
        ("animate", json!({"action": "camera_path", "radius": -1})),
        (
            "animate",
            json!({"action": "camera_path", "degrees": 1e308}),
        ),
        (
            "animate",
            json!({"action": "camera_path", "targets": ["Nope*"]}),
        ),
        (
            "animate",
            json!({"action": "camera_path", "mode": "viewpoints", "viewpoints": ["A_Front"], "key_frames": [1, 2, 3]}),
        ),
        (
            "animate",
            json!({"action": "camera_path", "mode": "curve", "curve": "Cube"}),
        ),
        (
            "object",
            json!({"action": "create", "kind": "curve", "name": "QA_Hostile", "options": {"splines": []}}),
        ),
        (
            "object",
            json!({"action": "create", "kind": "curve", "name": "QA_Hostile", "options": {"splines": [{"type": "NURBS", "points": [[0, 0, 0]]}]}}),
        ),
        (
            "object",
            json!({"action": "create", "kind": "curve", "name": "QA_Hostile", "options": {"splines": [{"type": "SPIRAL", "points": [[0, 0, 0], [1, 0, 0]]}]}}),
        ),
        (
            "object",
            json!({"action": "create", "kind": "curve", "name": "Cube", "options": {"replace": true, "splines": [{"points": [[0, 0, 0], [1, 0, 0]]}]}}),
        ),
        // Frames Blender cannot play, or would clamp without a word.
        (
            "animate",
            json!({"action": "camera_path", "frame_start": -5, "frames": 24}),
        ),
        (
            "animate",
            json!({"action": "camera_path", "frame_start": 2000000000, "frames": 24}),
        ),
        (
            "animate",
            json!({"action": "camera_path", "frame_start": 1048570, "frames": 24}),
        ),
        (
            "animate",
            json!({"action": "camera_path", "frame_end": 2000000000}),
        ),
        ("animate", json!({"action": "camera_path", "frames": 20001})),
        (
            "animate",
            json!({"action": "camera_path", "mode": "viewpoints", "key_frames": [1, 30, 2000000]}),
        ),
        (
            "animate",
            json!({"action": "camera_path", "mode": "viewpoints", "key_frames": [-3, 4, 9]}),
        ),
        // Fields that clash or belong to other actions are not ignored.
        (
            "animate",
            json!({"action": "camera_path", "mode": "viewpoints", "key_frames": [1, 30, 60], "frames": 60}),
        ),
        (
            "animate",
            json!({"action": "camera_path", "frames": 24, "frame_end": 30}),
        ),
        (
            "animate",
            json!({"action": "camera_path", "target": "object:Cube"}),
        ),
        ("animate", json!({"action": "camera_path", "fps": 24})),
        // Curve numbers beyond what Blender stores.
        (
            "object",
            json!({"action": "create", "kind": "curve", "name": "QA_Hostile",
                   "options": {"points": [[0, 0, 1e300], [1, 0, 0]]}}),
        ),
        (
            "object",
            json!({"action": "create", "kind": "curve", "name": "QA_Hostile",
                   "options": {"splines": [{"type": "BEZIER", "points": [[0, 0, 0], [1, 0, 0]],
                                            "handles_left": [[0, 0, 0], [1e300, 0, 0]]}]}}),
        ),
        (
            "object",
            json!({"action": "create", "kind": "curve", "name": "QA_Hostile",
                   "options": {"splines": [{"type": "BEZIER", "points": [[0, 0, 0], [1, 0, 0]],
                                            "handles_right": [[0, 0, 0], [0, -1e12, 0]]}]}}),
        ),
        (
            "object",
            json!({"action": "create", "kind": "curve", "name": "QA_Hostile",
                   "options": {"splines": [{"points": [[0, 0, 0], [1, 0, 0]], "radius": 1e300}]}}),
        ),
        (
            "object",
            json!({"action": "create", "kind": "curve", "name": "QA_Hostile",
                   "options": {"splines": [{"points": [[0, 0, 0], [1, 0, 0]], "tilt": [0, 1e300]}]}}),
        ),
        (
            "object",
            json!({"action": "create", "kind": "curve", "name": "QA_Hostile",
                   "options": {"points": [[0, 0, 0], [1, 0, 0]], "profile": 1e300}}),
        ),
        ("file", json!({"action": "diff"})),
        ("file", json!({"action": "diff", "path": not_blend})),
    ];
    for (tool, args) in &hostile {
        let reply = mcp.request("tools/call", json!({"name": tool, "arguments": args}));
        let text = reply.to_string();
        assert!(
            reply.get("error").is_some() || reply["result"]["isError"] == true,
            "{tool} {args} was accepted: {text}"
        );
        assert!(
            !text.contains("bridge bug") && !text.contains("panicked"),
            "{tool} {args}: {text}"
        );
    }
    assert_eq!(
        revision(&mut mcp),
        rev,
        "refused calls leave nothing behind"
    );
    let alive = mcp.ok("exec", json!({"code": "len(D.objects)", "read_only": true}));
    assert!(!alive.text.is_empty());

    mcp.ok("session", json!({"action": "close"}));
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Channel names of every part of an OpenEXR file.
fn exr_channels(bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let multipart = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) & 0x1000 != 0;
    let mut i = 8;
    let cstr = |i: &mut usize| {
        let end = *i + bytes[*i..].iter().position(|&b| b == 0).unwrap();
        let s = String::from_utf8_lossy(&bytes[*i..end]).into_owned();
        *i = end + 1;
        s
    };
    loop {
        let name = cstr(&mut i);
        if name.is_empty() {
            // End of one header; an empty name right after ends the list.
            if !multipart || bytes[i] == 0 {
                break;
            }
            continue;
        }
        let _kind = cstr(&mut i);
        let size = i32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
        i += 4;
        if name == "channels" {
            let mut j = i;
            while bytes[j] != 0 {
                out.push(cstr(&mut j));
                j += 16;
            }
        }
        i += size;
    }
    out
}

fn mean_luminance(path: &std::path::Path) -> f64 {
    let img = image::open(path).unwrap().to_rgb8();
    let sum: f64 = img
        .pixels()
        .map(|p| 0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64)
        .sum();
    sum / (img.width() * img.height()) as f64
}

fn distinct_colors(path: &std::path::Path) -> usize {
    let img = image::open(path).unwrap().to_rgb8();
    img.pixels()
        .map(|p| p.0)
        .collect::<std::collections::HashSet<_>>()
        .len()
}

fn wait_for_job(mcp: &mut Mcp, job_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let st = mcp.ok("render", json!({"action": "status", "job_id": job_id}));
        if st.data["state"] != "running" || Instant::now() > deadline {
            return st.data;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
#[ignore = "needs Blender installed"]
fn render_passes_multi_camera_and_settings() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok(
        "exec",
        json!({"code": "\
for o in list(D.objects): D.objects.remove(o)
for i, x in enumerate((-1.6, 0.0, 1.6)):
    me = bpy.data.meshes.new(f'E2EP_Box{i}')
    import bmesh
    bm = bmesh.new(); bmesh.ops.create_cube(bm, size=1.0); bm.to_mesh(me); bm.free()
    o = D.objects.new(f'E2EP_Box{i}', me); o.location = (x, 0, 0.5)
    m = D.materials.new(f'E2EP_Mat{i}'); m.diffuse_color = (0.3 * i + 0.1, 0.4, 0.6, 1); me.materials.append(m)
    C.scene.collection.objects.link(o)
for name, loc, rot in (('E2EP_CamA', (0, -7, 1.5), (1.45, 0, 0)), ('E2EP_CamB', (6, -5, 3), (1.2, 0, 0.87))):
    cam = D.objects.new(name, D.cameras.new(name)); cam.location = loc; cam.rotation_euler = rot
    C.scene.collection.objects.link(cam)
light = D.objects.new('E2EP_Sun', D.lights.new('E2EP_Sun', 'SUN')); light.rotation_euler = (0.6, 0.2, 0.4)
C.scene.collection.objects.link(light)
C.scene.camera = D.objects['E2EP_CamA']
len(D.objects)"}),
    );
    let dir = std::env::temp_dir().join(format!("bmcp_e2e_passes_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let revision = |mcp: &mut Mcp| mcp.ok("scene", json!({})).data["revision"].clone();
    let r0 = revision(&mut mcp);

    // Every temporary setting below is put back: settings reads the same after.
    let before = mcp.ok("render", json!({"action": "settings"})).data["settings"].clone();
    assert!(before["region"].is_object() && before["passes"].is_array());

    // Bad names come back with the valid ones.
    let bad = mcp.call("render", json!({"engine": "CYCLES", "passes": ["zdepth"]}));
    assert!(
        bad.error
            && bad.text.contains("unknown pass 'zdepth'")
            && bad.text.contains("cryptomatte_object"),
        "{}",
        bad.text
    );
    let bad = mcp.call(
        "render",
        json!({"engine": "BLENDER_EEVEE", "passes": ["object_index"]}),
    );
    assert!(
        bad.error && bad.text.contains("not available in BLENDER_EEVEE"),
        "{}",
        bad.text
    );
    let bad = mcp.call("render", json!({"cameras": ["Nope*"]}));
    assert!(bad.error && bad.text.contains("E2EP_CamA"), "{}", bad.text);
    let bad = mcp.call("render", json!({"engine": "CYCLES", "file_format": "mp4"}));
    assert!(bad.error && bad.text.contains("frames"), "{}", bad.text);

    // Two cameras, PNG passes, automatic indices and light groups, blocking.
    let run_dir = dir.join("run");
    let run = mcp.ok(
        "render",
        json!({"engine": "CYCLES", "samples": 1, "resolution": [32, 32],
               "cameras": ["E2EP_Cam*"], "passes": ["z", "normal", "object_index", "cryptomatte_object"],
               "pass_format": "png", "index_passes": "auto", "light_groups": "per_light",
               "output": run_dir, "preview_size": 64}),
    );
    assert_eq!(run.images, 1, "{}", run.text);
    let cells = run.data["cells"].as_array().unwrap();
    assert_eq!(cells.len(), 2, "{}", run.text);
    let legend = run.data["legend"]["object_index"].as_object().unwrap();
    assert_eq!(legend.len(), 3, "{legend:?}");
    for i in 0..3 {
        assert!(
            legend.values().any(|v| v == &json!(format!("E2EP_Box{i}"))),
            "{legend:?}"
        );
    }
    assert_eq!(run.data["light_groups"], json!(["E2EP_Sun", "world"]));
    for (cell, cam) in cells.iter().zip(["E2EP_CamA", "E2EP_CamB"]) {
        assert_eq!(cell["camera"], cam);
        assert_eq!(cell["state"], "succeeded", "{cell}");
        assert_eq!(cell["sha256"].as_str().unwrap().len(), 64);
        let out = std::path::Path::new(cell["output"].as_str().unwrap());
        assert_eq!(out, run_dir.join(format!("{cam}.png")));
        assert!(out.is_file());
        for pass in [
            "z",
            "normal",
            "object_index",
            "cryptomatte_object",
            "lg_E2EP_Sun",
            "lg_world",
        ] {
            let file = run_dir.join(format!("{cam}_{pass}.png"));
            assert!(file.is_file(), "{}", file.display());
        }
        let files = cell["files"].as_array().unwrap();
        let z = files.iter().find(|f| f["pass"] == "z").unwrap();
        assert!(
            z["near"].as_f64().unwrap() > 0.0 && z["far"].as_f64() > z["near"].as_f64(),
            "{z}"
        );
        assert_eq!(z["bit_depth"], 16);
        let index = files.iter().find(|f| f["pass"] == "object_index").unwrap();
        assert!(index["ids"].as_object().unwrap().len() >= 3, "{index}");
    }
    let colors = distinct_colors(&run_dir.join("E2EP_CamA_object_index.png"));
    assert!(colors >= 3, "{colors} ID colours");
    // Every temporary setting is back.
    let restored = mcp.ok(
        "exec",
        json!({"code": "vl = C.view_layer\n(sorted(o.pass_index for o in D.objects), len(vl.lightgroups), vl.use_pass_z, vl.use_pass_object_index, vl.use_pass_cryptomatte_object, D.objects['E2EP_Sun'].lightgroup, C.scene.camera.name, C.scene.render.resolution_x)",
               "read_only": true}),
    );
    assert!(
        restored
            .text
            .contains("([0, 0, 0, 0, 0, 0], 0, False, False, False, '', 'E2EP_CamA', 1920)"),
        "{}",
        restored.text
    );
    assert_eq!(revision(&mut mcp), r0, "a render changes nothing");

    // Exposure variants from one render.
    let shot = dir.join("ev").join("shot.png");
    std::fs::create_dir_all(shot.parent().unwrap()).unwrap();
    let ev = mcp.ok(
        "render",
        json!({"engine": "CYCLES", "samples": 1, "resolution": [32, 32], "output": shot,
               "exposures": [-1, 1], "preview_size": 0}),
    );
    let (dark, bright) = (
        dir.join("ev").join("shot_ev-1.png"),
        dir.join("ev").join("shot_ev+1.png"),
    );
    assert!(dark.is_file() && bright.is_file(), "{}", ev.text);
    let (ld, lb) = (mean_luminance(&dark), mean_luminance(&bright));
    assert!(lb > ld + 1.0, "ev+1 {lb} vs ev-1 {ld}");
    assert_eq!(ev.data["cells"][0]["files"].as_array().unwrap().len(), 2);

    // Light groups per collection, as PNGs next to a PNG beauty.
    let lg = mcp.ok(
        "render",
        json!({"engine": "CYCLES", "samples": 1, "resolution": [32, 32],
               "output": dir.join("lg").join("shot.png"), "light_groups": "per_collection",
               "pass_format": "png", "preview_size": 0}),
    );
    assert_eq!(
        lg.data["light_groups"],
        json!(["Scene_Collection", "world"]),
        "{}",
        lg.text
    );
    assert!(
        dir.join("lg")
            .join("shot_lg_Scene_Collection.png")
            .is_file()
    );
    // An explicit PNG output keeps its format; the passes EXR goes beside it.
    let beside = mcp.ok(
        "render",
        json!({"engine": "CYCLES", "samples": 1, "resolution": [32, 32],
               "output": dir.join("lg").join("beside.png"), "passes": ["z"], "preview_size": 0}),
    );
    assert!(
        dir.join("lg").join("beside.png").is_file(),
        "{}",
        beside.text
    );
    let passes_exr = std::fs::read(dir.join("lg").join("beside_passes.exr")).unwrap();
    assert!(
        exr_channels(&passes_exr)
            .iter()
            .any(|c| c.contains("Depth"))
    );

    // A region cropped out of the canvas, top-left origin.
    let region = mcp.ok(
        "render",
        json!({"engine": "CYCLES", "samples": 1, "resolution": [32, 32], "file_format": "png",
               "output": dir.join("region.png"), "region": [0.0, 0.0, 0.5, 0.25],
               "crop_to_region": true, "denoise": false, "time_limit": 30, "device": "CPU",
               "preview_size": 0}),
    );
    assert_eq!(
        region.data["region"]["top_left"],
        json!([0.0, 0.0, 0.5, 0.25])
    );
    let png = std::fs::read(dir.join("region.png")).unwrap();
    assert_eq!(&png[16..24], &[0, 0, 0, 16, 0, 0, 0, 8], "16x8 pixels");

    // An animation as an mp4, per camera, with the frame range put back.
    let movie_dir = dir.join("movie");
    let movie = mcp.ok(
        "render",
        json!({"engine": "CYCLES", "samples": 1, "resolution": [32, 32], "file_format": "mp4",
               "frames": [1, 3, 1], "cameras": ["E2EP_CamB"], "output": movie_dir, "preview_size": 0}),
    );
    let mp4 = std::fs::read(movie_dir.join("E2EP_CamB.mp4")).unwrap();
    assert_eq!(&mp4[4..8], b"ftyp", "{}", movie.text);
    assert_eq!(movie.data["cells"][0]["sha256"].as_str().unwrap().len(), 64);
    let restored = mcp.ok(
        "exec",
        json!({"code": "(C.scene.frame_start, C.scene.frame_end, C.scene.render.image_settings.file_format, C.scene.cycles.device, C.scene.render.use_border)", "read_only": true}),
    );
    assert!(
        restored.text.contains("(1, 250, 'PNG', 'CPU', False)"),
        "{}",
        restored.text
    );
    let after = mcp.ok("render", json!({"action": "settings"})).data["settings"].clone();
    assert_eq!(after, before, "the scene's render settings are unchanged");

    // A saved viewpoint renders as a cell into a multilayer EXR, and the
    // camera it moves is put back.
    mcp.ok(
        "stage",
        json!({"viewpoint_action": "save", "viewpoint": "e2e_front"}),
    );
    mcp.ok(
        "object",
        json!({"action": "transform", "objects": ["E2EP_CamA"], "location": [0, -9, 2]}),
    );
    // An euler past 360 degrees must come back as stored, not re-derived.
    mcp.ok(
        "exec",
        json!({"code": "D.objects['E2EP_CamA'].rotation_euler.z = 7.85398"}),
    );
    let r1 = revision(&mut mcp);
    let exr_dir = dir.join("exr");
    let exr = mcp.ok(
        "render",
        json!({"engine": "CYCLES", "samples": 1, "resolution": [32, 32], "viewpoints": ["e2e_*"],
               "passes": ["z", "cryptomatte_object"], "output": exr_dir, "preview_size": 0}),
    );
    assert_eq!(exr.data["pass_format"], "exr_multilayer");
    let cell = &exr.data["cells"][0];
    assert_eq!(
        (cell["camera"].as_str(), cell["viewpoint"].as_str()),
        (Some("e2e_front"), Some("e2e_front"))
    );
    let file = exr_dir.join("e2e_front.exr");
    let bytes = std::fs::read(&file).unwrap();
    assert_eq!(&bytes[..4], &[0x76, 0x2f, 0x31, 0x01], "OpenEXR magic");
    let channels = exr_channels(&bytes);
    assert!(channels.iter().any(|c| c.contains("Depth")), "{channels:?}");
    assert!(
        channels.iter().any(|c| c.contains("CryptoObject00")),
        "{channels:?}"
    );
    let cam = mcp.ok(
        "exec",
        json!({"code": "tuple(round(v, 3) for v in (*D.objects['E2EP_CamA'].location, D.objects['E2EP_CamA'].rotation_euler.z))", "read_only": true}),
    );
    assert!(cam.text.contains("(0.0, -9.0, 2.0, 7.854)"), "{}", cam.text);
    assert_eq!(revision(&mut mcp), r1);

    // Background job over both cameras, then a resume that skips them.
    let job_dir = dir.join("job");
    let job_args = json!({"action": "start", "engine": "CYCLES", "samples": 1, "resolution": [32, 32],
                          "cameras": ["E2EP_CamA", "E2EP_CamB"], "passes": ["z"], "pass_format": "png",
                          "output": job_dir});
    let started = mcp.ok("render", job_args.clone());
    assert_eq!(
        started.data["cells"].as_array().unwrap().len(),
        2,
        "{}",
        started.text
    );
    let job_id = started.data["job_id"].as_str().unwrap().to_string();
    let status = wait_for_job(&mut mcp, &job_id);
    assert_eq!(status["state"], "succeeded", "{status}");
    assert_eq!(status["progress"]["done"], 2);
    for cell in status["cells"].as_array().unwrap() {
        assert_eq!(cell["state"], "succeeded", "{cell}");
        assert_eq!(cell["sha256"].as_str().unwrap().len(), 64, "{cell}");
        assert!(cell["bytes"].as_u64().unwrap() > 0);
        assert!(cell["elapsed_s"].as_f64().is_some());
    }
    let img = mcp.ok(
        "render",
        json!({"action": "image", "job_id": job_id, "camera": "E2EP_CamB", "pass": "z",
               "crop": [0.0, 0.0, 0.5, 0.5], "preview_size": 64}),
    );
    assert_eq!(img.images, 1, "{}", img.text);
    assert_eq!(img.data["full_resolution"], json!([32, 32]));
    assert_eq!(img.data["crop_rect"], json!([0, 0, 16, 16]));
    assert_eq!(img.data["sha256"].as_str().unwrap().len(), 64);
    let beauty = mcp.ok(
        "render",
        json!({"action": "image", "job_id": job_id, "camera": "E2EP_CamA"}),
    );
    assert_eq!(beauty.data["sha256"], status["cells"][0]["sha256"]);
    let which = mcp.call("render", json!({"action": "image", "job_id": job_id}));
    assert!(
        which.error && which.text.contains("E2EP_CamB"),
        "{}",
        which.text
    );
    let missing = mcp.call(
        "render",
        json!({"action": "image", "job_id": job_id, "camera": "E2EP_CamA", "pass": "normal"}),
    );
    assert!(
        missing.error && missing.text.contains("available: z"),
        "{}",
        missing.text
    );

    let mut resume = job_args.clone();
    resume["skip_existing"] = json!(true);
    let again = mcp.ok("render", resume);
    let status = wait_for_job(&mut mcp, again.data["job_id"].as_str().unwrap());
    assert_eq!(status["state"], "succeeded", "{status}");
    let states: Vec<&str> = status["cells"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["skipped", "skipped"], "{status}");
    assert_eq!(status["cells"][1]["sha256"].as_str().unwrap().len(), 64);
    mcp.ok("session", json!({"action": "close"}));

    // Admission: a start needs free space where the outputs go.
    let mut strict = Mcp::start_env(&[], &[("BMCP_MIN_FREE_GB", "1000000000")]);
    strict.ok("session", json!({"action": "launch", "headless": true}));
    let refused = strict.call(
        "render",
        json!({"action": "start", "output": dir.join("refused.png")}),
    );
    assert!(
        refused.error && refused.text.contains("Refusing to start"),
        "{}",
        refused.text
    );
    strict.ok("session", json!({"action": "close"}));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "needs Blender installed"]
fn look_material_shows_principled_base_color() {
    use base64::Engine;

    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    // Set only the node colour, as a script or a node edit does; the
    // material's viewport colour stays the default grey.
    let colours = json!({"read_only": true, "code": "\
m = D.objects['Cube'].material_slots[0].material\n\
(tuple(round(c, 4) for c in m.diffuse_color), \
tuple(round(c, 4) for c in m.node_tree.nodes['Principled BSDF'].inputs['Base Color'].default_value))"});
    mcp.ok(
        "exec",
        json!({"code": "D.objects['Cube'].material_slots[0].material.node_tree.nodes['Principled BSDF'].inputs['Base Color'].default_value = (0.8, 0.05, 0.02, 1)"}),
    );
    let before = mcp.ok("exec", colours.clone()).text;
    assert!(before.contains("(0.8, 0.8, 0.8, 1.0)"), "{before}");

    for shading in ["material", "solid"] {
        let reply = mcp.request(
            "tools/call",
            json!({"name": "look", "arguments": {"view": "camera", "shading": shading, "size": 128}, "_meta": {}}),
        );
        let content = reply["result"]["content"].as_array().cloned().unwrap();
        let image = content.iter().find(|c| c["type"] == "image").unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(image["data"].as_str().unwrap())
            .unwrap();
        let img = image::load_from_memory(&bytes).unwrap().to_rgb8();
        let [r, g, b] = img.get_pixel(img.width() / 2, img.height() / 2).0;
        assert!(
            r > 60 && u32::from(r) > 3 * u32::from(g) && u32::from(r) > 3 * u32::from(b),
            "{shading}: the cube shows its red Base Color, got {:?}",
            [r, g, b]
        );
    }
    assert_eq!(
        mcp.ok("exec", colours).text,
        before,
        "look left the viewport colour changed"
    );

    // A Base Color fed by other nodes cannot be shown, and look says so.
    mcp.ok(
        "exec",
        json!({"code": "t = D.objects['Cube'].material_slots[0].material.node_tree\nn = t.nodes.new('ShaderNodeRGB')\nt.links.new(n.outputs[0], t.nodes['Principled BSDF'].inputs['Base Color'])"}),
    );
    let o = mcp.ok(
        "look",
        json!({"view": "camera", "shading": "material", "size": 64}),
    );
    assert!(
        o.text.contains("viewport colour") && o.text.contains("Material"),
        "{}",
        o.text
    );
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn check_game_collapsed_uvs_on_plain_colour_material() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    // The startup cube's material is a plain Principled BSDF.
    mcp.ok(
        "exec",
        json!({"code": "for l in D.objects['Cube'].data.uv_layers.active.data: l.uv = (0.5, 0.5)"}),
    );
    let check = json!({"action": "check", "objects": ["Cube"], "profile": "game"});
    let plain = mcp.ok("measure", check.clone());
    assert!(
        plain
            .text
            .contains("6 faces have no area in UV space (no material here")
            && plain.text.contains("0 warning(s)"),
        "{}",
        plain.text
    );

    // Once the material samples an image, collapsed UVs are a warning again.
    mcp.ok(
        "exec",
        json!({"code": "t = D.objects['Cube'].material_slots[0].material.node_tree\nn = t.nodes.new('ShaderNodeTexImage')\nn.image = D.images.new('E2E_Tex', 8, 8)\nt.links.new(n.outputs[0], t.nodes['Principled BSDF'].inputs['Base Color'])"}),
    );
    let textured = mcp.ok("measure", check);
    assert!(
        textured
            .text
            .contains("WARN  6 faces have no area in UV space")
            && textured.text.contains("1 warning(s)"),
        "{}",
        textured.text
    );
    mcp.ok("session", json!({"action": "close"}));
}

/// Two agents on one server: instance sends a call to the instance it names,
/// and an instance that is not the active one stays alive.
#[test]
#[ignore = "needs Blender installed"]
fn instance_argument_routes_a_call_whatever_is_active() {
    let mut mcp = Mcp::start();
    let launch = json!({"action": "launch", "headless": true, "factory_startup": true});
    let first = mcp.ok("session", launch.clone()).data["pid"]
        .as_u64()
        .unwrap();
    let second = mcp.ok("session", launch).data["pid"].as_u64().unwrap();
    // An instance without a connection exits after 2 s.
    std::thread::sleep(std::time::Duration::from_secs(4));

    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_First", "instance": first}),
    );
    let on_first = mcp.ok("scene", json!({"instance": first}));
    assert!(on_first.text.contains("E2E_First"), "{}", on_first.text);
    // The second instance is still the active one, and did not get the cube.
    let on_second = mcp.ok("scene", json!({}));
    assert!(!on_second.text.contains("E2E_First"), "{}", on_second.text);
    let listed = mcp.ok("session", json!({"action": "list"}));
    assert_eq!(listed.data["active_pid"].as_u64(), Some(second));

    let bad = mcp.call("scene", json!({"instance": "first"}));
    assert!(bad.error && bad.text.contains("pid"), "{}", bad.text);
    let gone = mcp.call("scene", json!({"instance": 1}));
    assert!(
        gone.error && gone.text.contains("no instance"),
        "{}",
        gone.text
    );

    // Every tool advertises it.
    let tools = mcp.request("tools/list", json!({}));
    for tool in tools["result"]["tools"].as_array().unwrap() {
        assert!(
            tool["inputSchema"]["properties"]["instance"]
                .to_string()
                .contains("integer"),
            "{} has no instance argument",
            tool["name"]
        );
    }

    // A batch goes to the instance named on it, and no step may name another.
    mcp.ok(
        "batch",
        json!({"instance": first, "steps": [
            {"op": "object", "args": {"action": "create", "kind": "cube", "name": "E2E_Batch"}}
        ]}),
    );
    let batched = mcp.ok("scene", json!({"instance": first}));
    assert!(batched.text.contains("E2E_Batch"), "{}", batched.text);
    let step = mcp.call(
        "batch",
        json!({"steps": [
            {"op": "object", "args": {"action": "delete", "objects": ["Cube"], "instance": first}}
        ]}),
    );
    assert!(
        step.error && step.text.contains("not on a step"),
        "{}",
        step.text
    );
    let untouched = mcp.ok("scene", json!({"instance": second}));
    assert!(untouched.text.contains("Cube"), "{}", untouched.text);

    // A render job belongs to the instance it was started from.
    let job = mcp.ok(
        "render",
        json!({"action": "start", "engine": "CYCLES", "samples": 1, "resolution": [32, 32], "instance": first}),
    );
    let job_id = job.data["job_id"].as_str().unwrap().to_string();
    let foreign = mcp.call(
        "render",
        json!({"action": "status", "job_id": job_id, "instance": second}),
    );
    assert!(
        foreign.error && foreign.text.contains("belongs to instance"),
        "{}",
        foreign.text
    );
    let none = mcp.ok("render", json!({"action": "status", "instance": second}));
    assert_eq!(none.data["jobs"], json!([]));
    mcp.ok(
        "render",
        json!({"action": "cancel", "job_id": job_id, "instance": first}),
    );

    // A pid that contradicts the named instance closes nothing.
    let mixed = mcp.call(
        "session",
        json!({"action": "close", "pid": second, "instance": first}),
    );
    assert!(
        mixed.error && mixed.text.contains("is not the instance"),
        "{}",
        mixed.text
    );
    mcp.ok("scene", json!({"instance": second}));

    // Closing the named one leaves the active one running.
    mcp.ok("session", json!({"action": "close", "instance": first}));
    let closed = mcp.call("scene", json!({"instance": first}));
    assert!(closed.error, "{}", closed.text);
    mcp.ok("scene", json!({"instance": second}));
    mcp.ok("session", json!({"action": "close"}));
}

fn grey_png(path: &std::path::Path, w: u32, h: u32, sixteen: bool, f: impl Fn(u32, u32) -> f32) {
    if sixteen {
        image::ImageBuffer::from_fn(w, h, |x, y| {
            image::Luma([(f(x, y).clamp(0.0, 1.0) * 65535.0).round() as u16])
        })
        .save(path)
        .unwrap();
    } else {
        image::ImageBuffer::from_fn(w, h, |x, y| {
            image::Luma([(f(x, y).clamp(0.0, 1.0) * 255.0).round() as u8])
        })
        .save(path)
        .unwrap();
    }
}

/// A headless look renders, which leaves a Render Result image behind. The
/// next undo has to undo the agent's own edit, not that image (issue 33).
#[test]
#[ignore = "needs Blender installed"]
fn undo_after_look_undoes_the_edit() {
    let mut mcp = Mcp::start();
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    mcp.ok(
        "object",
        json!({"action": "transform", "objects": ["Cube"], "location": [3, 0, 0]}),
    );
    mcp.ok(
        "look",
        json!({"view": "angles", "targets": ["Cube"], "shading": "material", "size": 128, "angles": ["front", "iso"]}),
    );
    let undone = mcp.ok("undo", json!({}));
    assert!(
        undone.text.contains("Cube: location"),
        "undo spent itself on the look: {}",
        undone.text
    );
    assert!(undone.text.contains("Undid 1 of 1"), "{}", undone.text);
    mcp.ok("session", json!({"action": "close"}));
}

/// Issue 33 with the scene it was reported in: no Render Result yet. The
/// headless look must not add one, and undo must revert the edit, also after
/// `stage` and a rendered look.
#[test]
#[ignore = "needs Blender installed"]
fn headless_look_leaves_no_render_result_for_undo() {
    let mut mcp = Mcp::start();
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    mcp.ok(
        "exec",
        json!({"code": "rr = D.images.get('Render Result')\nif rr: D.images.remove(rr)"}),
    );
    for (x, shading) in [(3, "material"), (5, "rendered")] {
        mcp.ok(
            "object",
            json!({"action": "transform", "objects": ["Cube"], "location": [x, 0, 0]}),
        );
        mcp.ok(
            "look",
            json!({"view": "angles", "targets": ["Cube"], "shading": shading, "size": 128, "angles": ["front", "iso"]}),
        );
        let left = mcp.ok(
            "exec",
            json!({"code": "'Render Result' in D.images", "read_only": true}),
        );
        assert!(left.text.contains("False"), "{shading}: {}", left.text);
        let undone = mcp.ok("undo", json!({}));
        assert!(
            undone.text.contains("Cube: location") && !undone.text.contains("Render Result"),
            "{shading}: {}",
            undone.text
        );
    }
    mcp.ok("session", json!({"action": "close"}));
}

/// Bugs found in the 0.5.6 sweep, one scene after another.
#[test]
#[ignore = "needs Blender installed"]
fn sweep_bake_look_and_export_leave_the_users_data_alone() {
    let mut mcp = Mcp::start();
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );

    // verify_reimport with a single object in the scene, and the timing kept.
    mcp.ok(
        "exec",
        json!({"code": "for n in ('Camera', 'Light'):\n    D.objects.remove(D.objects[n])\nsc = C.scene\nsc.frame_start, sc.frame_end = 5, 200\nsc.frame_set(10)"}),
    );
    let dir = std::env::temp_dir().join(format!("bmcp_sweep_{}", std::process::id()));
    for ext in ["glb", "usdc"] {
        let path = dir.join(format!("one.{ext}"));
        let out = mcp.ok(
            "file",
            json!({"action": "export", "path": path, "verify_reimport": true}),
        );
        assert!(!out.text.contains("AttributeError"), "{}", out.text);
    }
    let timing = mcp.ok(
        "exec",
        json!({"code": "(C.scene.frame_start, C.scene.frame_end, C.scene.frame_current)", "read_only": true}),
    );
    assert!(timing.text.contains("(5, 200, 10)"), "{}", timing.text);

    // look puts the output format and the colour look back.
    mcp.ok(
        "exec",
        json!({"code": "s = C.scene.render.image_settings\ns.file_format = 'PNG'\ns.color_mode = 'RGBA'\ns.color_depth = '16'\nC.scene.view_settings.view_transform = 'AgX'\nC.scene.view_settings.look = 'AgX - Punchy'"}),
    );
    for shading in ["material", "material_id"] {
        mcp.ok(
            "look",
            json!({"view": "angles", "targets": ["Cube"], "shading": shading, "size": 128, "angles": ["front"]}),
        );
        let kept = mcp.ok(
            "exec",
            json!({"code": "s = C.scene.render.image_settings\n(s.file_format, s.color_mode, s.color_depth, C.scene.view_settings.look)", "read_only": true}),
        );
        assert!(
            kept.text.contains("('PNG', 'RGBA', '16', 'AgX - Punchy')"),
            "{shading}: {}",
            kept.text
        );
    }

    // A bake does not replace an image another object's material shows.
    mcp.ok(
        "object",
        json!({"action": "duplicate", "objects": ["Cube"], "name": "Other"}),
    );
    mcp.ok(
        "exec",
        json!({"code": "o = D.objects['Other']\no.data.materials[0] = D.materials.new('OtherMat')"}),
    );
    let bake = json!({"object": "Cube", "kind": "ao", "size": 32, "samples": 1, "image": "atlas"});
    mcp.ok("bake", bake.clone());
    mcp.ok("bake", bake);
    let refused = mcp.call(
        "bake",
        json!({"object": "Other", "kind": "ao", "size": 32, "samples": 1, "image": "atlas"}),
    );
    assert!(
        refused.error && refused.text.contains("in use"),
        "{}",
        refused.text
    );

    mcp.ok("session", json!({"action": "close"}));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "needs Blender installed"]
fn sweep_object_measure_and_mesh_edit_results_are_right() {
    let mut mcp = Mcp::start();
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    mcp.ok(
        "exec",
        json!({"code": r#"
import bmesh
for o in list(D.objects):
    if o.type != 'CAMERA':
        D.objects.remove(o)
def cube(name, loc, scale=(1, 1, 1), size=1.0):
    me = D.meshes.new(name)
    bm = bmesh.new()
    bmesh.ops.create_cube(bm, size=size)
    bm.to_mesh(me)
    bm.free()
    o = D.objects.new(name, me)
    o.location, o.scale = loc, scale
    C.scene.collection.objects.link(o)
    return o
cube('BarA', (20, 0, 0), (2, 0.1, 0.1))
cube('BarB', (20, 0, 0.3), (0.1, 2, 0.1))
cube('Upper', (40, 0, 8))
cube('Lower', (40, 0, 4))
root = D.objects.new('Root', None)
C.scene.collection.objects.link(root)
root.location = (60, 0, 3)
part = cube('Part', (60, 0, 5))
C.view_layer.update()
part.parent = root
part.matrix_parent_inverse = root.matrix_world.inverted()
"#}),
    );

    let apart = mcp.ok(
        "measure",
        json!({"action": "distance", "objects": ["BarA", "BarB"]}),
    );
    assert!(apart.text.contains("surfaces: 0.2 apart"), "{}", apart.text);

    mcp.ok(
        "object",
        json!({"action": "drop", "objects": ["Upper", "Lower", "Root"]}),
    );
    let heights = mcp.ok(
        "exec",
        json!({"code": "C.view_layer.update()\n[round(D.objects[n].matrix_world.translation.z, 2) for n in ('Lower', 'Upper', 'Part')]", "read_only": true}),
    );
    assert!(heights.text.contains("[0.5, 1.5, 0.5]"), "{}", heights.text);

    // Moving into a collection keeps the object in the physics world.
    mcp.ok(
        "exec",
        json!({"code": "C.view_layer.objects.active = D.objects['Lower']\nD.objects['Lower'].select_set(True)\nbpy.ops.rigidbody.object_add()"}),
    );
    mcp.ok(
        "object",
        json!({"action": "collection", "objects": ["Lower"], "collection": "Physics"}),
    );
    let physics = mcp.ok(
        "exec",
        json!({"code": "([o.name for o in C.scene.rigidbody_world.collection.objects], [c.name for c in D.objects['Lower'].users_collection])", "read_only": true}),
    );
    assert!(
        physics.text.contains("['Lower']") && physics.text.contains("'Physics'"),
        "{}",
        physics.text
    );
    let typo = mcp.call(
        "object",
        json!({"action": "collection", "objects": ["Lower"], "collection": "Phisics", "options": {"mode": "unlink"}}),
    );
    assert!(
        typo.error && typo.text.contains("no collection named"),
        "{}",
        typo.text
    );

    // camera_pick looks through what the render does not show.
    mcp.ok(
        "exec",
        json!({"code": r#"
import bmesh, mathutils
cam = C.scene.camera
ahead = cam.matrix_world.to_3x3() @ mathutils.Vector((0, 0, -1))
for name, far in (('Hidden', 3.0), ('Seen', 6.0)):
    me = D.meshes.new(name)
    bm = bmesh.new()
    bmesh.ops.create_cube(bm, size=1.0)
    bm.to_mesh(me)
    bm.free()
    o = D.objects.new(name, me)
    o.location = cam.location + ahead * far
    o.hide_render = name == 'Hidden'
    C.scene.collection.objects.link(o)
"#}),
    );
    let picked = mcp.ok(
        "measure",
        json!({"action": "camera_pick", "pixels": [[0.5, 0.5]]}),
    );
    assert!(picked.text.contains("Hit Seen"), "{}", picked.text);

    // fill_holes leaves normals that point inward on purpose, and the face it
    // adds agrees with them; duplicate and delete_loose see what is there.
    mcp.ok(
        "exec",
        json!({"code": r#"
import bmesh
def mesh(name, open_face):
    me = D.meshes.new(name)
    bm = bmesh.new()
    bmesh.ops.create_cube(bm, size=2.0)
    for f in bm.faces:
        f.normal_flip()
    if open_face:
        bm.faces.ensure_lookup_table()
        bmesh.ops.delete(bm, geom=[bm.faces[0]], context='FACES_ONLY')
    bm.to_mesh(me)
    bm.free()
    C.scene.collection.objects.link(D.objects.new(name, me))
mesh('Room', False)
mesh('OpenRoom', True)
me = D.meshes.new('Loose')
me.from_pydata([(0, 0, 0), (1, 0, 0), (0, 1, 0), (5, 0, 0), (6, 0, 0)], [(3, 4)], [(0, 1, 2)])
C.scene.collection.objects.link(D.objects.new('Loose', me))
"#}),
    );
    mcp.ok(
        "mesh_edit",
        json!({"objects": ["Room", "OpenRoom"], "op": "fill_holes"}),
    );
    let inward = mcp.ok(
        "exec",
        json!({"code": "[(len(D.meshes[n].polygons), all(p.normal.dot(p.center) < 0 for p in D.meshes[n].polygons)) for n in ('Room', 'OpenRoom')]", "read_only": true}),
    );
    assert!(
        inward.text.contains("[(6, True), (6, True)]"),
        "{}",
        inward.text
    );
    mcp.ok(
        "mesh_edit",
        json!({"objects": ["Loose"], "op": "delete_loose", "select": {"bounds": [[4, -1, -1], [7, 1, 1]]}}),
    );
    let left = mcp.ok(
        "exec",
        json!({"code": "(len(D.meshes['Loose'].vertices), len(D.meshes['Loose'].polygons))", "read_only": true}),
    );
    assert!(left.text.contains("(3, 1)"), "{}", left.text);

    mcp.ok(
        "exec",
        json!({"code": "import bmesh\no = D.objects['Room']\nC.view_layer.objects.active = o\nbpy.ops.object.mode_set(mode='EDIT')\nbm = bmesh.from_edit_mesh(o.data)\nbm.verts.ensure_lookup_table()\nbm.verts[0].co.x = 9.0\nbmesh.update_edit_mesh(o.data)"}),
    );
    mcp.ok(
        "object",
        json!({"action": "duplicate", "objects": ["Room"], "name": "RoomCopy"}),
    );
    let copied = mcp.ok(
        "exec",
        json!({"code": "max(v.co.x for v in D.objects['RoomCopy'].data.vertices)", "read_only": true}),
    );
    assert!(copied.text.contains("9.0"), "{}", copied.text);

    mcp.ok("session", json!({"action": "close"}));
}

/// Calls must not move to another Blender when the active one dies, and a
/// render refuses the settings it would ignore.
#[test]
#[ignore = "needs Blender installed"]
fn sweep_a_dead_instance_is_not_silently_replaced() {
    let mut mcp = Mcp::start();
    let pid = |text: &str| -> u32 {
        text.split_once("pid ")
            .and_then(|(_, rest)| {
                rest.split(|c: char| !c.is_ascii_digit())
                    .next()?
                    .parse()
                    .ok()
            })
            .unwrap_or_else(|| panic!("no pid in {text}"))
    };
    let launch = json!({"action": "launch", "headless": true, "factory_startup": true});
    let first = pid(&mcp.ok("session", launch.clone()).text);
    let second = pid(&mcp.ok("session", launch).text);

    let ignored = mcp.call("render", json!({"percentage": 10, "exposure": 1.0}));
    assert!(
        ignored.error && ignored.text.contains("percentage, exposure only apply"),
        "{}",
        ignored.text
    );

    let killed = if cfg!(windows) {
        std::process::Command::new("taskkill")
            .args(["/F", "/PID", &second.to_string()])
            .output()
    } else {
        std::process::Command::new("kill")
            .args(["-9", &second.to_string()])
            .output()
    };
    assert!(killed.unwrap().status.success());
    std::thread::sleep(std::time::Duration::from_millis(500));

    // The first call may still hit the dying connection.
    let _ = mcp.call("scene", json!({}));
    let after = mcp.call("scene", json!({}));
    assert!(
        after.error && after.text.contains("is gone"),
        "{}",
        after.text
    );
    mcp.ok("session", json!({"action": "use", "pid": first}));
    mcp.ok("scene", json!({}));
    mcp.ok("session", json!({"action": "close"}));
}

/// A synthetic heavy scene: 25,000 objects sharing one triangle, spread over
/// 150 collections nested 15 deep, some in two collections, some in the scene
/// collection, some also in a collection outside the scene.
const HEAVY_SCENE: &str = r#"
sc = C.scene
for o in list(D.objects):
    D.objects.remove(o, do_unlink=True)
for c in list(D.collections):
    D.collections.remove(c)
me = D.meshes.new('HeavyTri')
me.from_pydata([(0, 0, 0), (0.1, 0, 0), (0, 0.1, 0)], [], [(0, 1, 2)])
cols = []
for t in range(10):
    parent = sc.collection
    for d in range(15):
        c = D.collections.new(f'HC{t:02d}_{d:02d}')
        parent.children.link(c)
        parent = c
        cols.append(c)
outside = D.collections.new('HOutside')
n = len(cols)
for i in range(25000):
    o = D.objects.new(f'H{i:05d}', me)
    o.location = (i % 160 * 0.2, i // 160 * 0.2, 0)
    cols[i % n].objects.link(o)
    if i % 7 == 0:
        cols[(i % n + 1 + i % 5) % n].objects.link(o)
    if i % 11 == 0:
        sc.collection.objects.link(o)
    if i % 97 == 0:
        outside.objects.link(o)
(len(sc.objects), len(D.collections))
"#;

/// "name -> collections" of every object, built in Python from the
/// collections' own object lists (bpy.data order, then scene collections),
/// and the true users_collection of every 50th object.
const HEAVY_REFERENCE: &str = r#"
held = {}
for c in list(D.collections) + [s.collection for s in D.scenes]:
    for o in c.objects:
        held.setdefault(o.name, []).append(c.name)
truth = {o.name: [c.name for c in o.users_collection] for o in sorted(C.scene.objects, key=lambda o: o.name)[::50]}
'\n'.join(f'{k}={"|".join(v)}' for k, v in held.items()) + '\n#\n' + '\n'.join(f'{k}={"|".join(v)}' for k, v in truth.items())
"#;

fn name_lists(block: &str) -> std::collections::HashMap<String, Vec<String>> {
    block
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.split('|').map(String::from).collect()))
        .collect()
}

#[test]
#[ignore = "needs Blender installed"]
fn heavy_scene_reads_are_fast_and_bounded() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let began = Instant::now();
    let built = mcp.ok("exec", json!({"code": HEAVY_SCENE, "read_only": true}));
    assert!(built.text.contains("(25000, 151)"), "{}", built.text);
    eprintln!(
        "heavy scene built in {:.2} s",
        began.elapsed().as_secs_f64()
    );

    // Every column, no practical limit: the reply stops at the byte budget.
    let all = [
        "loc", "rot", "scale", "dims", "geo", "mats", "mods", "parent", "coll", "vis", "data",
        "anim", "matrix", "props", "light", "cam", "tris", "inst",
    ];
    let began = Instant::now();
    let page = mcp.ok("scene", json!({"fields": all, "limit": 1_000_000}));
    let secs = began.elapsed().as_secs_f64();
    let bytes = page.text.len() + page.data.to_string().len();
    eprintln!("scene, every field, no limit: {secs:.2} s, {bytes} bytes");
    // Generous on purpose: shared CI runners take several times longer than a workstation
    // (about 8 s on macOS). The byte budget below is the strict check; this only catches a
    // return to building every row.
    assert!(secs < 30.0, "scene took {secs:.2} s");
    assert!(bytes < 115_000, "scene replied {bytes} bytes");
    let shown = page.data["objects"].as_array().map_or(0, Vec::len);
    assert!(shown > 10, "{}", page.text);
    assert!(
        page.text.contains(&format!("objects 1-{shown} of 25000:"))
            && page.text.contains(&format!(
                "{} more: {shown} of 25000 shown (the reply reached its 100 KB limit); next offset={shown}",
                25000 - shown
            )),
        "{}",
        &page.text[page.text.len().saturating_sub(400)..]
    );
    assert_eq!(page.data["total"], 25000);
    assert_eq!(page.data["next_offset"], shown);
    // A smaller limit still wins.
    let small = mcp.ok("scene", json!({"fields": all, "limit": 5}));
    assert!(
        small.text.contains("objects 1-5 of 25000:")
            && small
                .text
                .contains("24995 more: 5 of 25000 shown; next offset=5"),
        "{}",
        small.text
    );

    // Every row's collections, paged by next offset, match the reference.
    let reference = mcp.ok(
        "exec",
        json!({"code": HEAVY_REFERENCE, "read_only": true, "max_output": 4_000_000}),
    );
    let body = reference
        .text
        .trim_start_matches("=> ")
        .trim_matches(|c| c == '\'' || c == '\n');
    let body = body.replace("\\n", "\n");
    let (held, truth) = body.split_once("\n#\n").expect("reference has two parts");
    let (held, truth) = (name_lists(held), name_lists(truth));
    assert!(
        truth.len() == 500 && held.len() == 25000,
        "{} {}",
        truth.len(),
        held.len()
    );
    for (name, colls) in &truth {
        assert_eq!(
            &held[name], colls,
            "the reference map differs from users_collection"
        );
    }
    let mut rows = std::collections::HashMap::new();
    let mut offset = 0;
    let mut pages = 0;
    let began = Instant::now();
    loop {
        let page = mcp.ok(
            "scene",
            json!({"fields": ["coll"], "limit": 1_000_000, "offset": offset}),
        );
        pages += 1;
        for line in page.text.lines() {
            if let Some((name, rest)) = line.split_once("  MESH  in [") {
                let colls = rest.trim_end_matches(']');
                rows.insert(
                    name.to_string(),
                    colls.split(", ").map(String::from).collect::<Vec<_>>(),
                );
            }
        }
        match page.text.split_once("next offset=") {
            Some((_, n)) => offset = n.trim().parse().expect("next offset is a number"),
            None => break,
        }
        assert!(pages < 100, "paging does not end");
    }
    eprintln!(
        "scene coll column, every row in {pages} pages: {:.2} s",
        began.elapsed().as_secs_f64()
    );
    let odd: Vec<_> = rows.keys().filter(|k| !held.contains_key(*k)).collect();
    assert!(odd.is_empty(), "rows not in the reference: {odd:?}");
    assert_eq!(rows.len(), 25000);
    for (name, colls) in &held {
        assert_eq!(rows.get(name), Some(colls), "collections of {name:?}");
    }

    // measure bounds of every visible object: budgeted and paged too.
    let began = Instant::now();
    let b = mcp.ok("measure", json!({"action": "bounds", "limit": 1_000_000}));
    eprintln!(
        "measure bounds, no object list: {:.2} s, {} bytes",
        began.elapsed().as_secs_f64(),
        b.text.len()
    );
    assert!(b.text.len() < 105_000, "{}", b.text.len());
    let next: usize = b
        .text
        .split_once("(the reply reached its 100 KB limit); next offset=")
        .and_then(|(_, n)| n.lines().next()?.trim().parse().ok())
        .unwrap_or_else(|| panic!("no next offset: {}", &b.text[b.text.len() - 400..]));
    assert!(
        b.text.contains("all 25000: min"),
        "{}",
        &b.text[b.text.len() - 400..]
    );
    let b2 = mcp.ok(
        "measure",
        json!({"action": "bounds", "offset": next, "limit": 2}),
    );
    assert!(
        b2.text
            .contains(&format!("2 of 25000 shown; next offset={}", next + 2)),
        "{}",
        b2.text
    );

    // File checks: distinct paths once each, off the main thread, timed.
    let dir = std::env::temp_dir().join(format!("bmcp_e2e_heavy_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let present = dir.join("present.png");
    std::fs::write(&present, b"not really a png").unwrap();
    let missing = dir.join("missing.png");
    mcp.ok(
        "exec",
        json!({"code": format!(
            "for n, p in (('ImgA', {present:?}), ('ImgB', {present:?}), ('ImgC', {missing:?})):\n    i = D.images.new(n, 1, 1)\n    i.source = 'FILE'\n    i.filepath = p\n"
        )}),
    );
    let deps = mcp.ok("file", json!({"action": "deps"}));
    assert!(
        deps.text.starts_with(
            "Dependencies: 1 missing, 0 packed, 2 ok external.
"
        ),
        "{}",
        deps.text
    );
    let audit = mcp.ok("measure", json!({"action": "check", "profile": "scene"}));
    assert!(
        audit.text.starts_with("Scene audit (") && audit.text.contains("missing image 'ImgC'"),
        "{}",
        audit.text
    );

    // A read-write exec that changes nothing says the file is marked changed.
    let rw = mcp.ok("exec", json!({"code": "1 + 1"}));
    assert!(
        rw.text.contains(
            "changes: none detected (file marked as changed; use read_only=true for queries)"
        ),
        "{}",
        rw.text
    );

    // inspect of a mesh datablock with a million vertices reads only what it shows.
    mcp.ok(
        "exec",
        json!({"code": "bpy.ops.mesh.primitive_grid_add(x_subdivisions=1000, y_subdivisions=1000, size=10)\nD.objects['Grid'].data.name = 'BigGrid'"}),
    );
    let began = Instant::now();
    let big = mcp.ok("inspect", json!({"target": "mesh:BigGrid"}));
    let secs = began.elapsed().as_secs_f64();
    eprintln!("inspect of a 1M-vertex mesh datablock: {secs:.2} s");
    assert!(
        big.text.contains("vertices: [1002001]") && big.text.contains("loops: [4000000]"),
        "{}",
        big.text
    );
    assert!(secs < 2.0, "inspect took {secs:.2} s");

    let _ = std::fs::remove_dir_all(&dir);
    mcp.ok("session", json!({"action": "close"}));
}

/// Objects whose custom properties alone outweigh a whole reply.
const HUGE_PROPS: &str = r#"
for o in list(D.objects):
    D.objects.remove(o, do_unlink=True)
me = D.meshes.new('PropTri')
me.from_pydata([(0, 0, 0), (1, 0, 0), (0, 1, 0)], [], [(0, 1, 2)])
for name in ('A_Small', 'B_Big', 'C_Dict', 'D_Small'):
    o = D.objects.new(name, me)
    C.scene.collection.objects.link(o)
D.objects['A_Small']['note'] = 'first'
D.objects['B_Big']['blob'] = 'x' * 300000
D.objects['C_Dict']['meta'] = {f'k{i:05d}': i for i in range(20000)}
D.objects['D_Small']['note'] = 'last'
len(C.scene.objects)
"#;

#[test]
#[ignore = "needs Blender installed"]
fn scene_rows_too_big_for_one_reply_are_left_out() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let built = mcp.ok("exec", json!({"code": HUGE_PROPS}));
    assert!(built.text.contains("4"), "{}", built.text);

    // Two rows of 300 KB and more: each comes back as a short record, and
    // the page stays under the budget and still reaches the last row.
    let page = mcp.ok("scene", json!({"fields": ["props"]}));
    let bytes = page.text.len() + page.data.to_string().len();
    assert!(bytes < 110_000, "scene replied {bytes} bytes");
    assert!(page.text.contains("objects 1-4 of 4:"), "{}", page.text);
    assert!(!page.text.contains("next offset"), "{}", page.text);
    for name in ["B_Big", "C_Dict"] {
        let line = page
            .text
            .lines()
            .find(|l| l.starts_with(name))
            .unwrap_or_else(|| panic!("no row of {name}: {}", page.text));
        assert!(
            line.contains("(row left out: ")
                && line.contains("over the 100 KB reply limit")
                && line.contains(&format!("inspect target=\"object:{name}\"")),
            "{line}"
        );
    }
    let rows = page.data["objects"].as_array().unwrap();
    let names: Vec<&str> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["A_Small", "B_Big", "C_Dict", "D_Small"]);
    assert_eq!(rows[0]["props"], json!({"note": "first"}));
    assert_eq!(rows[3]["props"], json!({"note": "last"}));
    for row in &rows[1..3] {
        assert!(row.get("props").is_none(), "{row}");
        assert_eq!(row["type"], "MESH");
        assert!(row["omitted_bytes"].as_u64().unwrap() > 100_000, "{row}");
    }

    // Paged onto the big row, a one-row page still moves on.
    let one = mcp.ok(
        "scene",
        json!({"fields": ["props"], "offset": 1, "limit": 1}),
    );
    assert!(
        one.text.contains("objects 2-2 of 4:")
            && one.text.contains("B_Big  MESH  (row left out: ")
            && one.text.contains("next offset=2"),
        "{}",
        one.text
    );
    assert_eq!(one.data["next_offset"], 2);
    assert!(one.text.len() + one.data.to_string().len() < 2_000);

    // The default columns are unaffected.
    let plain = mcp.ok("scene", json!({}));
    assert!(
        plain.text.contains("objects 1-4 of 4:") && !plain.text.contains("left out"),
        "{}",
        plain.text
    );
    mcp.ok("session", json!({"action": "close"}));
}

/// The library: collections "Dup" (objects LibObj and Twin) and "LibOnly"
/// (LibSolo).
const MAP_LIBRARY: &str = r#"
for o in list(D.objects):
    D.objects.remove(o, do_unlink=True)
for c in list(D.collections):
    D.collections.remove(c)
me = D.meshes.new('LibTri')
me.from_pydata([(0, 0, 0), (1, 0, 0), (0, 1, 0)], [], [(0, 1, 2)])
for cname, onames in (('Dup', ('LibObj', 'Twin')), ('LibOnly', ('LibSolo',))):
    c = D.collections.new(cname)
    C.scene.collection.children.link(c)
    for n in onames:
        c.objects.link(D.objects.new(n, me))
len(D.objects)
"#;

/// Links the library's collections into a fresh file next to a local "Dup"
/// and a local "Twin" of the same names, an excluded nested collection and a
/// second scene whose master collection shares objects with the first.
const MAP_SCENE: &str = r#"
sc = C.scene
for o in list(D.objects):
    D.objects.remove(o, do_unlink=True)
for c in list(D.collections):
    D.collections.remove(c)
with D.libraries.load(LIB, link=True) as (src, dst):
    dst.collections = ['Dup', 'LibOnly']
lib_dup, lib_only = dst.collections
dup = D.collections.new('Dup')
outer = D.collections.new('Outer')
excl = D.collections.new('ExclChild')
outer.children.link(excl)
for c in (dup, outer, lib_dup, lib_only):
    sc.collection.children.link(c)
s2 = D.scenes.new('Second')
s2.collection.children.link(dup)
C.view_layer.layer_collection.children['Outer'].children['ExclChild'].exclude = True
me = D.meshes.new('MapTri')
me.from_pydata([(0, 0, 0), (1, 0, 0), (0, 1, 0)], [], [(0, 1, 2)])
def local(name, *colls):
    o = D.objects.new(name, me)
    for c in colls:
        c.objects.link(o)
    return o
for name in ('Shared', 'Mover', 'Unlinker', 'Dupe'):
    local(name, s2.collection, excl, dup, sc.collection)
local('Twin', excl, s2.collection)
local('OnlySecond', s2.collection)
lib_obj = lib_dup.objects['LibObj']
for c in (s2.collection, excl, dup):
    c.objects.link(lib_obj)
(dup.name, lib_dup.name, lib_dup.library is not None, len(sc.objects), len(D.objects))
"#;

/// Every object of the current scene, sorted like the scene listing: its
/// name, true users_collection names and their name_full.
const MAP_TRUTH: &str = r#"
import json
rows = [[o.name, o.name_full, [c.name for c in o.users_collection], [c.name_full for c in o.users_collection]]
        for o in sorted(C.scene.objects, key=lambda o: o.name)]
print(json.dumps(rows))
"#;

fn printed_json(out: &Outcome) -> Value {
    let line = out
        .text
        .lines()
        .find(|l| l.starts_with('[') || l.starts_with('{'))
        .unwrap_or_else(|| panic!("no JSON printed: {}", out.text));
    serde_json::from_str(line).unwrap()
}

fn holders_of(truth: &Value, name_full: &str) -> Vec<String> {
    truth
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r[1] == name_full)
        .map(|r| {
            r[3].as_array()
                .unwrap()
                .iter()
                .map(|c| c.as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
#[ignore = "needs Blender installed"]
fn collection_map_matches_users_collection_across_scenes_and_libraries() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let dir = std::env::temp_dir().join(format!("bmcp_e2e_collmap_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let lib = dir.join("lib.blend");
    mcp.ok("exec", json!({"code": MAP_LIBRARY}));
    mcp.ok("file", json!({"action": "save_as", "path": lib}));
    mcp.ok("file", json!({"action": "new", "discard_changes": true}));
    let built = mcp.ok(
        "exec",
        json!({"code": format!("LIB = {:?}\n{MAP_SCENE}", lib.to_string_lossy())}),
    );
    // Local and linked collections share the name "Dup"; objects "Twin" too.
    assert!(
        built.text.contains("('Dup', 'Dup', True, 8, 9)"),
        "{}",
        built.text
    );

    // The scene's collection column, row by row and in order, is exactly
    // users_collection: local before linked, every scene's master collection,
    // excluded collections included.
    let truth = printed_json(&mcp.ok("exec", json!({"code": MAP_TRUTH, "read_only": true})));
    let page = mcp.ok("scene", json!({"fields": ["coll"]}));
    let listed: Vec<(String, Vec<String>)> = page
        .text
        .lines()
        .filter_map(|l| l.split_once("  MESH  in ["))
        .map(|(name, rest)| {
            let colls = rest.trim_end_matches(']');
            (
                name.to_string(),
                if colls.is_empty() {
                    Vec::new()
                } else {
                    colls.split(", ").map(String::from).collect()
                },
            )
        })
        .collect();
    let expected: Vec<(String, Vec<String>)> = truth
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r[0].as_str().unwrap().to_string(),
                serde_json::from_value(r[2].clone()).unwrap(),
            )
        })
        .collect();
    assert_eq!(listed, expected, "{}", page.text);
    // The fixture really has the edge cases in it.
    let shared = holders_of(&truth, "Shared");
    assert_eq!(shared.len(), 4, "{shared:?}");
    assert!(
        shared.iter().filter(|c| *c == "Scene Collection").count() == 2
            && shared.contains(&"ExclChild".to_string())
            && shared.contains(&"Dup".to_string()),
        "{shared:?}"
    );
    let lib_obj = truth
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r[0] == "LibObj")
        .unwrap();
    let lib_holders: Vec<&str> = lib_obj[3]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    assert_eq!(lib_holders.len(), 4, "{lib_holders:?}");
    assert!(
        lib_holders.contains(&"Dup")
            && lib_holders
                .iter()
                .any(|c| c.starts_with("Dup [") && c.contains("lib.blend")),
        "a local and a linked Dup: {lib_holders:?}"
    );

    // Duplicate: the copy lands in the very collections of the original.
    mcp.ok(
        "object",
        json!({"action": "duplicate", "objects": ["Dupe"]}),
    );
    let after = printed_json(&mcp.ok("exec", json!({"code": MAP_TRUTH, "read_only": true})));
    assert_eq!(
        holders_of(&after, "Dupe.001"),
        holders_of(&truth, "Dupe"),
        "duplicate"
    );

    // Move: out of every holder (the second scene's and the excluded one
    // too) into the target only; nothing else moves.
    mcp.ok(
        "object",
        json!({"action": "collection", "objects": ["Mover"], "collection": "Target", "options": {"mode": "move"}}),
    );
    // Unlink: out of every collection, kept as data.
    mcp.ok(
        "object",
        json!({"action": "delete", "objects": ["Unlinker"], "mode": "unlink"}),
    );
    let after = printed_json(&mcp.ok("exec", json!({"code": MAP_TRUTH, "read_only": true})));
    assert_eq!(holders_of(&after, "Mover"), ["Target"]);
    assert!(
        after.as_array().unwrap().iter().all(|r| r[0] != "Unlinker"),
        "Unlinker is in no scene any more"
    );
    for name in ["Shared", "Dupe", "Twin", "LibObj", "LibSolo"] {
        let full = truth
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r[0] == name)
            .map(|r| r[1].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        for f in full {
            assert_eq!(holders_of(&after, &f), holders_of(&truth, &f), "{f}");
        }
    }
    let left = mcp.ok(
        "exec",
        json!({"code": "o = D.objects['Unlinker']\n(len(o.users_collection), o.users, len(D.scenes['Second'].collection.objects))", "read_only": true}),
    );
    // Second's master collection kept Shared, Dupe and its copy, Twin,
    // OnlySecond and LibObj.
    assert!(left.text.contains("=> (0, 0, 6)"), "{}", left.text);

    // The scene listing agrees again after the edits.
    let truth = printed_json(&mcp.ok("exec", json!({"code": MAP_TRUTH, "read_only": true})));
    let page = mcp.ok("scene", json!({"fields": ["coll"]}));
    for r in truth.as_array().unwrap() {
        let colls: Vec<String> = serde_json::from_value(r[2].clone()).unwrap();
        let row = format!(
            "{}  MESH  in [{}]",
            r[0].as_str().unwrap(),
            colls.join(", ")
        );
        assert!(page.text.contains(&row), "{row}\n{}", page.text);
    }

    let _ = std::fs::remove_dir_all(&dir);
    mcp.ok("session", json!({"action": "close"}));
}

/// Pixel [r, g, b] of a 16-bit PNG, scaled to 0..1.
fn rgb16(img: &image::ImageBuffer<image::Rgba<u16>, Vec<u16>>, x: u32, y: u32) -> [f64; 3] {
    let p = img.get_pixel(x, y).0;
    [0, 1, 2].map(|c| f64::from(p[c]) / 65535.0)
}

/// Mean [r, g, b] of a square of 16-bit PNG pixels around (x, y).
fn mean16(
    img: &image::ImageBuffer<image::Rgba<u16>, Vec<u16>>,
    x: u32,
    y: u32,
    r: u32,
) -> [f64; 3] {
    let mut sum = [0.0; 3];
    let mut n = 0.0;
    for yy in y.saturating_sub(r)..(y + r + 1).min(img.height()) {
        for xx in x.saturating_sub(r)..(x + r + 1).min(img.width()) {
            let p = rgb16(img, xx, yy);
            for c in 0..3 {
                sum[c] += p[c];
            }
            n += 1.0;
        }
    }
    sum.map(|s| s / n)
}

fn sha256_hex(path: &std::path::Path) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(std::fs::read(path).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// texture_set runs in the server: no Blender session exists yet.
fn texture_sets_without_blender(mcp: &mut Mcp, dir: &std::path::Path) {
    let p = |n: &str| dir.join(n).to_string_lossy().to_string();
    grey_png(&dir.join("ao.png"), 64, 64, false, |_, _| 0.75);
    grey_png(&dir.join("rough.png"), 64, 64, false, |x, _| {
        x as f32 / 63.0
    });
    grey_png(&dir.join("metal.png"), 64, 64, true, |_, y| {
        if y < 32 { 1.0 } else { 0.0 }
    });
    grey_png(&dir.join("small.png"), 32, 32, false, |_, _| 0.5);
    let packed = mcp.ok(
        "material",
        json!({"action": "texture_set", "mode": "pack", "output": p("orm.png"),
               "channels": {"r": p("ao.png"), "g": p("rough.png"),
                            "b": {"path": p("metal.png"), "channel": "luma"}}}),
    );
    let out = &packed.data["output"];
    assert_eq!(
        (out["width"].as_u64(), out["height"].as_u64()),
        (Some(64), Some(64))
    );
    assert_eq!(out["bits"], 16, "a 16-bit input makes a 16-bit pack");
    assert_eq!(out["channels"], 3);
    assert_eq!(
        out["sha256"].as_str().unwrap(),
        sha256_hex(&dir.join("orm.png"))
    );
    assert!(packed.text.contains("sha256"), "{}", packed.text);
    let orm = image::open(dir.join("orm.png")).unwrap().to_rgb16();
    let px = orm.get_pixel(63, 0).0;
    assert!((px[0] as f32 / 65535.0 - 0.75).abs() < 0.01, "{px:?}");
    assert!(px[1] > 65000 && px[2] > 65000, "{px:?}");
    assert!(orm.get_pixel(0, 63).0[1] < 300 && orm.get_pixel(0, 63).0[2] < 300);

    let mismatch = mcp.call(
        "material",
        json!({"action": "texture_set", "mode": "pack", "output": p("bad.png"),
               "channels": {"r": p("ao.png"), "g": p("small.png")}}),
    );
    assert!(
        mismatch.error && mismatch.text.contains("differ in size"),
        "{}",
        mismatch.text
    );
    let resized = mcp.ok(
        "material",
        json!({"action": "texture_set", "mode": "pack", "output": p("mixed.png"), "size": [32, 32],
               "channels": {"r": p("ao.png"), "g": p("small.png"), "b": 0.0, "a": 1.0}}),
    );
    assert_eq!(resized.data["output"]["channels"], 4);
    assert_eq!(resized.data["output"]["width"], 32);

    let inverted = mcp.ok(
        "material",
        json!({"action": "texture_set", "mode": "invert", "source": p("rough.png"), "output": p("gloss.png")}),
    );
    assert_eq!(inverted.data["inverted"], json!(["r", "g", "b"]));
    let gloss = image::open(dir.join("gloss.png")).unwrap().to_luma8();
    assert_eq!(
        (gloss.get_pixel(0, 0).0[0], gloss.get_pixel(63, 0).0[0]),
        (255, 0)
    );

    let normal = mcp.ok(
        "material",
        json!({"action": "texture_set", "mode": "height_to_normal", "source": p("rough.png"),
               "strength": 4, "normal_format": "directx"}),
    );
    let npath = normal.data["output"]["path"].as_str().unwrap().to_string();
    assert!(npath.ends_with("rough_normal.png"), "{npath}");
    let n = image::open(&npath).unwrap().to_rgb8();
    let c = n.get_pixel(32, 32).0;
    assert!(
        c[0] < 120 && (c[1] as i32 - 128).abs() <= 1 && c[2] > 128,
        "{c:?}"
    );

    grey_png(&dir.join("odd.png"), 100, 60, false, |x, y| {
        ((x + y) % 7) as f32 / 6.0
    });
    let pow2 = mcp.ok(
        "material",
        json!({"action": "texture_set", "mode": "resize", "source": p("odd.png"), "filter": "cubic"}),
    );
    assert_eq!(pow2.data["to"], json!([128, 64]));
    assert_eq!(pow2.data["output"]["width"], 128);

    let seamless = mcp.ok(
        "material",
        json!({"action": "texture_set", "mode": "seamless", "source": p("rough.png"), "blend": 0.25}),
    );
    let e = &seamless.data["seam_error"];
    assert!(
        e["after"].as_f64().unwrap() < e["before"].as_f64().unwrap() / 5.0,
        "{}",
        seamless.text
    );
    let deep = mcp.ok(
        "material",
        json!({"action": "texture_set", "mode": "to_16bit", "source": p("ao.png")}),
    );
    assert_eq!(deep.data["output"]["bits"], 16);
    let over = mcp.call(
        "material",
        json!({"action": "texture_set", "mode": "invert", "source": p("ao.png"), "output": p("ao.png")}),
    );
    assert!(
        over.error && over.text.contains("overwrite"),
        "{}",
        over.text
    );
    let in_batch = mcp.call(
        "batch",
        json!({"steps": [{"op": "material", "args": {"action": "texture_set", "mode": "invert"}}]}),
    );
    assert!(in_batch.error, "{}", in_batch.text);
}

fn texture_set_assign(mcp: &mut Mcp, dir: &std::path::Path) {
    let p = |n: &str| dir.join(n).to_string_lossy().to_string();
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "TS_Box"}),
    );
    let assigned = mcp.ok(
        "material",
        json!({"action": "texture_set", "mode": "pack", "output": p("orm2.png"),
               "channels": {"r": p("ao.png"), "g": p("rough.png"), "b": p("metal.png")},
               "name": "TS_ORM", "assign": {"roughness": "g", "metallic": "b"}, "objects": ["TS_Box"]}),
    );
    assert_eq!(
        assigned.data["assigned"]["material"], "TS_ORM",
        "{}",
        assigned.text
    );
    let wired = mcp.ok(
        "exec",
        json!({"read_only": true, "code": "m = D.materials['TS_ORM']; b = m.node_tree.nodes['Principled BSDF']\n\
(b.inputs['Roughness'].links[0].from_socket.name, b.inputs['Roughness'].links[0].from_node.type,\n\
 b.inputs['Metallic'].links[0].from_socket.name,\n\
 sorted({n.image.colorspace_settings.name for n in m.node_tree.nodes if n.type == 'TEX_IMAGE'}),\n\
 D.objects['TS_Box'].active_material.name)"}),
    );
    assert!(
        wired
            .text
            .contains("('Green', 'SEPARATE_COLOR', 'Blue', ['Non-Color'], 'TS_ORM')"),
        "{}",
        wired.text
    );
}

fn asset_library(mcp: &mut Mcp, dir: &std::path::Path) {
    let p = |n: &str| dir.join(n).to_string_lossy().to_string();
    mcp.ok("file", json!({"action": "new", "discard_changes": true}));
    mcp.ok(
        "exec",
        json!({"code": "c = D.collections.new('AL_Chairs'); C.scene.collection.children.link(c)\n\
me = D.meshes.new('AL_ChairMesh'); me.from_pydata([(0,0,0),(1,0,0),(0,1,0)], [], [(0,1,2)])\n\
o = D.objects.new('AL_Chair', me); c.objects.link(o)\n\
D.materials.new('AL_Oak')\n\
len(c.objects)"}),
    );
    let unsaved = mcp.call(
        "assets",
        json!({"action": "mark", "targets": ["object:AL_Chair"], "catalog": "Furniture/Chairs"}),
    );
    assert!(
        unsaved.error && unsaved.text.contains("save it first"),
        "{}",
        unsaved.text
    );
    mcp.ok(
        "file",
        json!({"action": "save_as", "path": p("lib/assets.blend")}),
    );
    let marked = mcp.ok(
        "assets",
        json!({"action": "mark", "targets": ["object:AL_Chair", "collection:AL_Ch*", "material:AL_Oak"],
               "catalog": "Furniture//Chairs/", "tags": ["wood", "e2e"], "author": "tester",
               "description": "a test chair"}),
    );
    assert_eq!(
        marked.data["assets"].as_array().unwrap().len(),
        3,
        "{}",
        marked.text
    );
    assert_eq!(marked.data["catalog"]["path"], "Furniture/Chairs");
    assert_eq!(marked.data["catalog"]["created"], true);
    let uuid = marked.data["catalog"]["uuid"].as_str().unwrap().to_string();
    let cats = std::fs::read_to_string(dir.join("lib/blender_assets.cats.txt")).unwrap();
    assert!(
        cats.contains(&format!("{uuid}:Furniture/Chairs:Furniture-Chairs")),
        "{cats}"
    );
    assert!(cats.contains("VERSION 1"), "{cats}");
    let again = mcp.ok(
        "assets",
        json!({"action": "mark", "targets": ["object:AL_Chair"], "catalog": "Furniture/Chairs", "preview": false}),
    );
    assert_eq!(again.data["catalog"]["created"], false);
    assert_eq!(again.data["catalog"]["uuid"], uuid.as_str());
    let listed = mcp.ok("assets", json!({"action": "catalogs"}));
    let row = &listed.data["catalogs"][0];
    assert_eq!(
        (row["path"].as_str(), row["assets"].as_u64()),
        (Some("Furniture/Chairs"), Some(3))
    );
    let made = mcp.ok(
        "assets",
        json!({"action": "catalogs", "catalog": "Lights/Ceiling"}),
    );
    assert_eq!(made.data["catalog"]["created"], true);
    assert_eq!(made.data["catalogs"].as_array().unwrap().len(), 2);
    let unmarked = mcp.ok(
        "assets",
        json!({"action": "unmark", "targets": ["material:AL_Oak"]}),
    );
    assert_eq!(unmarked.data["cleared"], 1);
    let bad = mcp.call("assets", json!({"action": "mark", "targets": ["chair"]}));
    assert!(bad.error && bad.text.contains("kind:Name"), "{}", bad.text);
    mcp.ok("file", json!({"action": "save"}));

    mcp.ok("file", json!({"action": "new", "discard_changes": true}));
    let count = "(len(D.objects), len(D.collections), len(D.libraries))";
    let scene_before = mcp.ok("exec", json!({"read_only": true, "code": count}));
    let seen = mcp.ok(
        "assets",
        json!({"action": "inspect_file", "path": p("lib/assets.blend")}),
    );
    let assets = seen.data["assets"].as_array().unwrap();
    assert_eq!(assets.len(), 2, "{}", seen.text);
    let chair = assets.iter().find(|a| a["name"] == "AL_Chair").unwrap();
    assert_eq!(chair["type"], "object");
    assert_eq!(chair["catalog"], "Furniture/Chairs");
    assert_eq!(chair["tags"], json!(["wood", "e2e"]));
    assert_eq!(
        (chair["author"].as_str(), chair["description"].as_str()),
        (Some("tester"), Some("a test chair"))
    );
    let scene_now = mcp.ok("exec", json!({"read_only": true, "code": count}));
    assert_eq!(
        scene_now.text, scene_before.text,
        "inspect_file leaves nothing behind"
    );
    assert!(
        scene_now.text.trim_end().ends_with(", 0)"),
        "{}",
        scene_now.text
    );
    let only_colls = mcp.ok(
        "assets",
        json!({"action": "inspect_file", "path": p("lib/assets.blend"), "type": "collection"}),
    );
    assert_eq!(only_colls.data["assets"].as_array().unwrap().len(), 1);

    let inst = mcp.ok(
        "assets",
        json!({"action": "import_asset", "path": p("lib/assets.blend"), "name": "AL_Chairs",
               "as_instance": true, "collection": "AL_Imported"}),
    );
    assert_eq!(inst.data["type"], "collection");
    let empty = inst.data["instance"].as_str().unwrap().to_string();
    let linked = mcp.ok(
        "assets",
        json!({"action": "import_asset", "path": p("lib/assets.blend"), "name": "AL_Chair", "link": true}),
    );
    assert_eq!(linked.data["linked"], true);
    let check = mcp.ok(
        "exec",
        json!({"read_only": true, "code": format!("e = D.objects['{empty}']\n(e.instance_type, e.instance_collection.name, e.users_collection[0].name, D.collections['AL_Chairs'].asset_data is None, sorted(o.library is not None for o in D.objects if o.name == 'AL_Chair'))")}),
    );
    assert!(
        check
            .text
            .contains("('COLLECTION', 'AL_Chairs', 'AL_Imported', True, [False, True])"),
        "{}",
        check.text
    );
    let missing = mcp.call(
        "assets",
        json!({"action": "import_asset", "path": p("lib/assets.blend"), "name": "Nope"}),
    );
    assert!(
        missing.error && missing.text.contains("AL_Chair"),
        "{}",
        missing.text
    );
}

/// Python that defines coll(name, obj): a collection with one small mesh
/// object, linked to the scene.
const MAKE_COLL: &str = r#"
def coll(name, obj):
    c = D.collections.new(name)
    C.scene.collection.children.link(c)
    me = D.meshes.new(obj + 'Mesh')
    me.from_pydata([(0, 0, 0), (1, 0, 0), (0, 1, 0)], [], [(0, 1, 2)])
    c.objects.link(D.objects.new(obj, me))
    return c
"#;

fn make_source(mcp: &mut Mcp, path: &str, code: &str) {
    mcp.ok("file", json!({"action": "new", "discard_changes": true}));
    mcp.ok(
        "exec",
        json!({"code": format!("for o in list(D.objects): D.objects.remove(o)\nfor c in list(D.collections): D.collections.remove(c)\n{MAKE_COLL}\n{code}\nlen(D.collections)")}),
    );
    mcp.ok("file", json!({"action": "save_as", "path": path}));
}

fn merge_files(mcp: &mut Mcp, dir: &std::path::Path) {
    let p = |n: &str| dir.join(n).to_string_lossy().to_string();
    make_source(
        mcp,
        &p("a.blend"),
        "coll('MG_Furniture', 'MG_Table'); coll('MG_Lights', 'MG_Lamp')",
    );
    make_source(
        mcp,
        &p("b.blend"),
        "f = coll('MG_Furniture', 'MG_Sofa'); f.children.link(coll('MG_Cushions', 'MG_Cushion')); C.scene.collection.children.unlink(D.collections['MG_Cushions']); coll('MG_Plants', 'MG_Fern')",
    );
    make_source(mcp, &p("base.blend"), "coll('MG_Furniture', 'MG_OldTable')");
    let renamed = mcp.ok(
        "file",
        json!({"action": "merge", "collection": "MG_Assembled", "save_as": p("merged.blend"), "cold_reopen": true,
               "sources": [{"path": p("a.blend")},
                           {"path": p("b.blend"), "collections": ["MG_Pl*", "MG_Furniture"]}]}),
    );
    let brought = renamed.data["brought"].as_array().unwrap();
    let names: Vec<(&str, &str)> = brought
        .iter()
        .map(|b| (b["name"].as_str().unwrap(), b["as"].as_str().unwrap()))
        .collect();
    assert_eq!(
        names,
        vec![
            ("MG_Furniture", "MG_Furniture.001"),
            ("MG_Lights", "MG_Lights"),
            ("MG_Furniture", "MG_Furniture.002"),
            ("MG_Plants", "MG_Plants"),
        ],
        "{}",
        renamed.text
    );
    assert!(brought[0]["source"].as_str().unwrap().ends_with("a.blend"));
    assert_eq!(
        brought[2]["objects"], 2,
        "a collection comes with its children"
    );
    assert_eq!(renamed.data["saved"]["atomic"], true, "{}", renamed.text);
    assert_eq!(
        renamed.data["saved"]["sha256"].as_str().unwrap(),
        sha256_hex(&dir.join("merged.blend"))
    );
    assert!(renamed.data["validated"].is_object(), "{}", renamed.text);
    let info = mcp.ok("file", json!({}));
    assert!(info.text.contains("merged.blend"), "{}", info.text);
    mcp.ok("undo", json!({}));
    let undone = mcp.ok(
        "exec",
        json!({"read_only": true, "code": "sorted(c.name for c in D.collections)"}),
    );
    assert!(
        undone.text.contains("['MG_Furniture']"),
        "one undo step takes the merge back: {}",
        undone.text
    );

    let skipped = mcp.ok(
        "file",
        json!({"action": "merge", "on_conflict": "skip", "sources": [{"path": p("a.blend")}]}),
    );
    assert_eq!(
        skipped.data["skipped"].as_array().unwrap().len(),
        1,
        "{}",
        skipped.text
    );
    assert_eq!(skipped.data["brought"][0]["as"], "MG_Lights");
    mcp.ok("undo", json!({}));
    // Only the private branch should disappear when we replace Furniture.
    let setup = r#"
old = D.collections['MG_Furniture']
other = coll('MG_Other', 'MG_Bench')
shared = coll('MG_Shared', 'MG_Chair')
other.children.link(shared)
old.children.link(shared)
C.scene.collection.children.unlink(shared)
private = coll('MG_Private', 'MG_Stool')
old.children.link(private)
C.scene.collection.children.unlink(private)
"#;
    mcp.ok("exec", json!({"code": format!("{MAKE_COLL}\n{setup}")}));
    let replaced = mcp.ok(
        "file",
        json!({"action": "merge", "on_conflict": "replace", "sources": [{"path": p("b.blend"), "collections": ["MG_Furniture"], "mode": "link"}]}),
    );
    assert_eq!(
        replaced.data["brought"][0]["replaced_objects"], 2,
        "{}",
        replaced.text
    );
    let after = mcp.ok(
        "exec",
        json!({"read_only": true, "code": r#"
assert 'MG_Private' not in D.collections and 'MG_Stool' not in D.objects
assert 'MG_Chair' in D.collections['MG_Other'].children['MG_Shared'].objects
('MG_OldTable' in D.objects, D.collections['MG_Furniture'].library is not None)
"#}),
    );
    assert!(after.text.contains("(False, True)"), "{}", after.text);
    let bad = mcp.call(
        "file",
        json!({"action": "merge", "sources": [{"path": p("a.blend"), "collections": ["Nothing*"]}]}),
    );
    assert!(bad.error && bad.text.contains("MG_Lights"), "{}", bad.text);
    let bad_rule = mcp.call(
        "file",
        json!({"action": "merge", "on_conflict": "merge", "sources": [{"path": p("a.blend")}]}),
    );
    assert!(
        bad_rule.error && bad_rule.text.contains("rename, replace, skip"),
        "{}",
        bad_rule.text
    );
}

fn swap_prototypes(mcp: &mut Mcp) {
    mcp.ok("file", json!({"action": "new", "discard_changes": true}));
    let setup = r#"
a = coll('SW_ProtoA', 'SW_ProtoAObj')
coll('SW_ProtoB', 'SW_ProtoBObj')
c = coll('SW_ProtoC', 'SW_ProtoCObj')
for i in range(3):
    e = D.objects.new('SW_Inst_%d' % i, None)
    e.instance_type = 'COLLECTION'
    e.instance_collection = a
    C.scene.collection.objects.link(e)
other = D.objects.new('SW_Other', None)
other.instance_type = 'COLLECTION'
other.instance_collection = c
C.scene.collection.objects.link(other)
ng = D.node_groups.new('SW_Instancer', 'GeometryNodeTree')
ng.interface.new_socket('Geometry', in_out='OUTPUT', socket_type='NodeSocketGeometry')
s = ng.interface.new_socket('Proto', in_out='INPUT', socket_type='NodeSocketCollection')
info = ng.nodes.new('GeometryNodeCollectionInfo')
out = ng.nodes.new('NodeGroupOutput')
gin = ng.nodes.new('NodeGroupInput')
ng.links.new(gin.outputs['Proto'], info.inputs['Collection'])
ng.links.new(info.outputs[0], out.inputs[0])
o = D.objects.new('SW_Scatterer', D.meshes.new('SW_Base'))
C.scene.collection.objects.link(o)
m = o.modifiers.new('GN', 'NODES')
m.node_group = ng
getattr(m.properties.inputs, s.identifier).value = a
len(D.objects)
"#;
    mcp.ok("exec", json!({"code": format!("{MAKE_COLL}\n{setup}")}));
    let dry = mcp.ok(
        "object",
        json!({"action": "swap_prototype", "objects": ["SW_*"], "prototype": "SW_ProtoB",
               "from_prototype": "SW_ProtoA", "dry_run": true}),
    );
    assert_eq!(dry.data["swapped"], 4, "{}", dry.text);
    assert_eq!(dry.data["before"]["SW_ProtoA"], 4);
    assert_eq!(dry.data["after"]["SW_ProtoB"], 4);
    assert_eq!(
        dry.data["after"]["SW_ProtoC"], 1,
        "the other prototype is left alone"
    );
    assert!(
        !dry.text.contains("changes:"),
        "a dry run changes nothing: {}",
        dry.text
    );
    let still = mcp.ok(
        "exec",
        json!({"read_only": true, "code": "D.objects['SW_Inst_0'].instance_collection.name"}),
    );
    assert!(still.text.contains("SW_ProtoA"), "{}", still.text);
    let done = mcp.ok(
        "object",
        json!({"action": "swap_prototype", "objects": ["SW_*"], "prototype": "SW_ProtoB", "from_prototype": "SW_ProtoA"}),
    );
    assert_eq!(done.data["swapped"], 4, "{}", done.text);
    let now = mcp.ok(
        "exec",
        json!({"read_only": true, "code": "o = D.objects['SW_Scatterer']; m = o.modifiers['GN']\n\
(sorted({D.objects['SW_Inst_%d' % i].instance_collection.name for i in range(3)}), getattr(m.properties.inputs, D.node_groups['SW_Instancer'].interface.items_tree['Proto'].identifier).value.name, D.objects['SW_Other'].instance_collection.name)"}),
    );
    assert!(
        now.text
            .contains("(['SW_ProtoB'], 'SW_ProtoB', 'SW_ProtoC')"),
        "{}",
        now.text
    );
    let bad_socket = mcp.call(
        "object",
        json!({"action": "swap_prototype", "objects": ["SW_Scatterer"], "prototype": "SW_ProtoA", "socket": "Nope"}),
    );
    assert!(
        bad_socket.error && bad_socket.text.contains("Nope"),
        "{}",
        bad_socket.text
    );
    let bad_proto = mcp.call(
        "object",
        json!({"action": "swap_prototype", "objects": ["SW_*"], "prototype": "SW_Missing"}),
    );
    assert!(
        bad_proto.error && bad_proto.text.contains("SW_ProtoA"),
        "{}",
        bad_proto.text
    );
}

fn render_buffer(mcp: &mut Mcp, dir: &std::path::Path) {
    mcp.ok("file", json!({"action": "new", "discard_changes": true}));
    mcp.ok(
        "set",
        json!({"target": "scene", "values": {"view_layers[0].use_pass_z": true, "view_layers[0].use_pass_normal": true}}),
    );
    mcp.ok(
        "render",
        json!({"engine": "CYCLES", "samples": 2, "resolution": [48, 32], "preview_size": 0}),
    );
    let listed = mcp.ok("render", json!({"action": "buffer"}));
    let passes = listed.data["passes"].as_array().unwrap();
    let find = |name: &str| passes.iter().find(|p| p["pass"] == name).cloned();
    let combined = find("Combined").unwrap_or_else(|| panic!("{}", listed.text));
    assert_eq!(combined["size"], json!([48, 32]));
    assert_eq!(combined["channels"], "RGBA");
    let depth = find("Depth").unwrap();
    let z = &depth["stats"]["Z"];
    assert!(
        z["min"].as_f64().unwrap() > 0.0 && z["max"].as_f64().unwrap() < 1e6,
        "{}",
        listed.text
    );
    assert!(
        depth["background_pixels"].as_u64().unwrap() > 0,
        "{}",
        listed.text
    );
    assert!(find("Normal").is_some());
    assert_eq!(listed.data["written"], 0);

    let out = dir.join("passes");
    let pngs = mcp.ok(
        "render",
        json!({"action": "buffer", "output": out, "file_format": "png", "passes": ["Depth", "ViewLayer.Combined"]}),
    );
    assert_eq!(pngs.data["written"], 2, "{}", pngs.text);
    let dpng = image::open(out.join("ViewLayer_Depth.png"))
        .unwrap()
        .to_luma16();
    let (lo, hi) = dpng
        .pixels()
        .fold((u16::MAX, 0), |(l, h), p| (l.min(p.0[0]), h.max(p.0[0])));
    assert_eq!((lo, hi), (0, 65535), "depth is normalised for PNG");
    assert_eq!(
        image::open(out.join("ViewLayer_Combined.png"))
            .unwrap()
            .width(),
        48
    );
    let exrs = mcp.ok("render", json!({"action": "buffer", "output": out}));
    assert_eq!(
        exrs.data["written"].as_u64(),
        Some(passes.len() as u64),
        "{}",
        exrs.text
    );
    let head = std::fs::read(out.join("ViewLayer_Normal.exr")).unwrap();
    assert_eq!(&head[..4], &[0x76, 0x2f, 0x31, 0x01], "an OpenEXR file");
    let bad = mcp.call("render", json!({"action": "buffer", "passes": ["Nope"]}));
    assert!(bad.error && bad.text.contains("Combined"), "{}", bad.text);
    let file_out = mcp.call(
        "render",
        json!({"action": "buffer", "output": dir.join("x.exr")}),
    );
    assert!(
        file_out.error && file_out.text.contains("directory"),
        "{}",
        file_out.text
    );
    let in_batch = mcp.call(
        "batch",
        json!({"steps": [{"op": "render", "args": {"action": "buffer"}}]}),
    );
    assert!(in_batch.error, "{}", in_batch.text);
}

fn cloth_drape(mcp: &mut Mcp) {
    mcp.ok("file", json!({"action": "new", "discard_changes": true}));
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "grid", "name": "CL_Sheet", "location": [0, 0, 1.6],
               "options": {"x_subdivisions": 16, "y_subdivisions": 16, "size": 3}}),
    );
    mcp.ok(
        "material",
        json!({"name": "CL_Fabric", "base_color": [0.6, 0.2, 0.2], "objects": ["CL_Sheet"]}),
    );
    let baked = mcp.ok(
        "object",
        json!({"action": "cloth", "objects": ["CL_Sheet"], "preset": "cotton", "surface": ["Cube"],
               "frames": [1, 30], "bake": true}),
    );
    let o = &baked.data["objects"][0];
    assert_eq!(o["settings"]["mass"], 0.3, "{}", baked.text);
    assert_eq!(baked.data["colliders"][0]["added"], true);
    assert!(
        o["sim_seconds"].as_f64().is_some() && o["baked"] == true,
        "{}",
        baked.text
    );
    let (rest, end) = (
        o["rest_z"][0].as_f64().unwrap(),
        o["end_z"][0].as_f64().unwrap(),
    );
    assert!(end < rest - 0.2, "the sheet falls: {}", baked.text);
    assert!(baked.text.contains("simulated in"), "{}", baked.text);
    let applied = mcp.ok(
        "object",
        json!({"action": "cloth", "objects": ["CL_Sheet"], "apply_at_frame": 30}),
    );
    let a = &applied.data["objects"][0];
    assert_eq!(a["uv_layers"], json!(["UVMap"]), "{}", applied.text);
    assert_eq!(a["materials"], json!(["CL_Fabric"]));
    let low = a["applied_z"][0].as_f64().unwrap();
    assert!(
        low < 1.5 && low > 0.0,
        "draped over the cube, not through the floor: {}",
        applied.text
    );
    let mesh = mcp.ok(
        "exec",
        json!({"read_only": true, "code": "o = D.objects['CL_Sheet']; (len(o.modifiers), round(min((o.matrix_world @ v.co).z for v in o.data.vertices), 2) < 1.5, C.scene.frame_current)"}),
    );
    assert!(mesh.text.contains("(0, True, 1)"), "{}", mesh.text);

    mcp.ok(
        "object",
        json!({"action": "create", "kind": "grid", "name": "CL_Banner", "location": [4, 0, 2], "rotation": [90, 0, 0],
               "options": {"x_subdivisions": 6, "y_subdivisions": 6, "size": 1}}),
    );
    let pinned = mcp.ok(
        "object",
        json!({"action": "cloth", "objects": ["CL_Banner"], "preset": "silk", "pin": {"above_z": 2.45},
               "frames": [1, 12], "bake": true, "options": {"use_self_collision": false, "air_damping": 2}}),
    );
    let b = &pinned.data["objects"][0];
    assert_eq!(
        b["pin"]["vertices"], 7,
        "the top row of a 6x6-cut grid: {}",
        pinned.text
    );
    assert_eq!(b["settings"]["air_damping"], 2.0);
    assert!(
        (b["end_z"][1].as_f64().unwrap() - b["rest_z"][1].as_f64().unwrap()).abs() < 1e-3,
        "{}",
        pinned.text
    );
    let too_long = mcp.call(
        "object",
        json!({"action": "cloth", "objects": ["CL_Banner"], "frames": [1, 5000], "bake": true}),
    );
    assert!(
        too_long.error && too_long.text.contains("at most 1000"),
        "{}",
        too_long.text
    );
    let bad_option = mcp.call(
        "object",
        json!({"action": "cloth", "objects": ["CL_Banner"], "options": {"stiffness": 3}}),
    );
    assert!(
        bad_option.error && bad_option.text.contains("tension_stiffness"),
        "{}",
        bad_option.text
    );
    let bad_preset = mcp.call(
        "object",
        json!({"action": "cloth", "objects": ["CL_Banner"], "preset": "wool"}),
    );
    assert!(
        bad_preset.error && bad_preset.text.contains("cotton"),
        "{}",
        bad_preset.text
    );
    // Cloth has no dry run: asking for one refuses instead of simulating.
    let no_dry = mcp.call(
        "object",
        json!({"action": "cloth", "objects": ["CL_Banner"], "dry_run": true}),
    );
    assert!(
        no_dry.error
            && no_dry
                .text
                .contains("dry_run is only for delete and swap_prototype"),
        "{}",
        no_dry.text
    );
}

#[test]
#[ignore = "needs Blender installed"]
fn texture_sets_asset_library_swap_buffer_merge_and_cloth() {
    let dir = std::env::temp_dir().join(format!("bmcp_e2e_assets_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut mcp = Mcp::start();
    texture_sets_without_blender(&mut mcp, &dir);
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let early = mcp.call("render", json!({"action": "buffer"}));
    assert!(
        early.error && early.text.contains("render"),
        "{}",
        early.text
    );
    texture_set_assign(&mut mcp, &dir);
    asset_library(&mut mcp, &dir);
    merge_files(&mut mcp, &dir);
    swap_prototypes(&mut mcp);
    render_buffer(&mut mcp, &dir);
    cloth_drape(&mut mcp);
    mcp.ok("session", json!({"action": "close"}));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "needs Blender installed"]
fn render_post_denoise_look_lut_vignette_and_exposures() {
    let dir = std::env::temp_dir().join(format!("bmcp_e2e_post_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    // A tiny, very noisy Cycles render with the denoising passes, as a multilayer EXR.
    mcp.ok(
        "exec",
        json!({"code": "s = C.scene\ns.render.engine = 'CYCLES'\ns.cycles.device = 'CPU'\ns.cycles.samples = 4\ns.cycles.use_denoising = False\ns.cycles.use_adaptive_sampling = False\ns.render.resolution_x, s.render.resolution_y, s.render.resolution_percentage = 160, 120, 100\ns.view_layers[0].cycles.denoising_store_passes = True\nbpy.ops.mesh.primitive_plane_add(size=20, location=(0, 0, -1))\nD.objects['Light'].data.energy = 2000\nst = s.render.image_settings\nst.media_type = 'MULTI_LAYER_IMAGE'\nst.file_format = 'OPEN_EXR_MULTILAYER'\nst.color_depth = '32'"}),
    );
    let noisy = dir.join("noisy.exr");
    mcp.ok("render", json!({"output": noisy, "preview_size": 0}));
    assert!(noisy.is_file());

    // Settings meant for post are refused elsewhere instead of being ignored.
    let stray = mcp.call("render", json!({"action": "settings", "lut": "x.cube"}));
    assert!(
        stray.error && stray.text.contains("lut only apply to action=post"),
        "{}",
        stray.text
    );

    // Denoise a glob of files with the guides found in the multilayer EXR.
    let pattern = dir.join("*.exr");
    let den = mcp.ok(
        "render",
        json!({"action": "post", "files": [pattern], "denoise": true, "sheet": true, "preview_size": 256}),
    );
    assert_eq!(den.images, 1, "{}", den.text);
    let file = &den.data["files"][0];
    assert_eq!(file["size"], json!([160, 120]), "{}", den.text);
    assert_eq!(file["albedo"], "Denoising Albedo", "{}", den.text);
    assert_eq!(file["normal"], "Denoising Normal", "{}", den.text);
    assert!(
        file["passes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "Denoising Albedo")
    );
    let out = &file["outputs"][0];
    let denoised = dir.join("noisy_post.exr");
    assert_eq!(
        std::path::Path::new(out["path"].as_str().unwrap()),
        denoised
    );
    assert_eq!(out["format"], "exr");
    assert_eq!(
        out["size_bytes"],
        std::fs::metadata(&denoised).unwrap().len()
    );
    assert_eq!(out["sha256"].as_str().unwrap(), sha256_hex(&denoised));
    let (before, after) = (
        file["stats"]["noise"].as_f64().unwrap(),
        out["stats"]["noise"].as_f64().unwrap(),
    );
    assert!(
        before > 0.02 && after < before / 3.0,
        "noise {before} -> {after}"
    );
    let sheet = std::path::PathBuf::from(den.data["sheet"].as_str().unwrap());
    assert_eq!(sheet, dir.join("contact_sheet_post.jpg"));
    assert!(std::fs::read(&sheet).unwrap().starts_with(&[0xFF, 0xD8]));

    // A second run over the same glob leaves the first run's result alone.
    let again = mcp.ok(
        "render",
        json!({"action": "post", "files": [pattern], "denoise": true, "prefilter": "fast"}),
    );
    assert_eq!(again.data["skipped"], json!([denoised]), "{}", again.text);
    assert_eq!(again.data["files"].as_array().unwrap().len(), 1);

    // A missing pass fails that file and names the passes there are.
    let bad = mcp.call(
        "render",
        json!({"action": "post", "files": [noisy], "denoise": true, "albedo": "Nope", "suffix": "_bad"}),
    );
    assert!(
        bad.error && bad.text.contains("no pass 'Nope'") && bad.text.contains("Denoising Albedo"),
        "{}",
        bad.text
    );
    assert!(!dir.join("noisy_bad.exr").exists());
    // Display settings make no sense for scene-linear output.
    let exr_look = mcp.call(
        "render",
        json!({"action": "post", "files": [noisy], "file_format": "exr", "look": "Punchy"}),
    );
    assert!(
        exr_look.error && exr_look.text.contains("png or jpeg"),
        "{}",
        exr_look.text
    );

    // A look with effects, then the same with a LUT (halves blue) and a vignette.
    let lut = dir.join("half_blue.cube");
    let mut cube = String::from("TITLE \"half blue\"\nLUT_3D_SIZE 2\n");
    for b in 0..2 {
        for g in 0..2 {
            for r in 0..2 {
                cube.push_str(&format!("{r} {g} {}\n", f64::from(b) * 0.5));
            }
        }
    }
    std::fs::write(&lut, cube).unwrap();
    let effects = json!({"glare": "fog_glow", "threshold": 0.8, "strength": 0.3, "dispersion": 0.05, "sharpen": 0.1});
    let plain = mcp.ok(
        "render",
        json!({"action": "post", "files": [denoised], "view_transform": "AgX", "look": "Punchy",
               "effects": effects, "suffix": "_look"}),
    );
    assert_eq!(
        plain.data["files"][0]["view"]["look"], "AgX - Punchy",
        "{}",
        plain.text
    );
    let mut graded_fx = effects.clone();
    graded_fx["vignette"] = json!(0.6);
    graded_fx["roundness"] = json!(0.0);
    let graded = mcp.ok(
        "render",
        json!({"action": "post", "files": [denoised], "view_transform": "AgX", "look": "Punchy",
               "effects": graded_fx, "lut": lut, "suffix": "_graded"}),
    );
    let graded_out = &graded.data["files"][0]["outputs"][0];
    let graded_png = dir.join("noisy_post_graded.png");
    assert_eq!(graded_out["format"], "png", "{}", graded.text);
    // The hash is of the file after the LUT.
    assert_eq!(
        graded_out["sha256"].as_str().unwrap(),
        sha256_hex(&graded_png)
    );
    let a = image::open(dir.join("noisy_post_look.png")).unwrap();
    let b = image::open(&graded_png).unwrap();
    assert_eq!(a.color(), image::ColorType::Rgba16);
    assert_eq!((b.width(), b.height()), (160, 120));
    let (a, b) = (a.to_rgba16(), b.to_rgba16());
    // The centre keeps red and green and loses half its blue ...
    let (ca, cb) = (mean16(&a, 80, 60, 3), mean16(&b, 80, 60, 3));
    assert!(
        (ca[0] - cb[0]).abs() < 0.01 && (ca[1] - cb[1]).abs() < 0.01,
        "{ca:?} {cb:?}"
    );
    assert!((cb[2] - ca[2] * 0.5).abs() < 0.01, "{ca:?} {cb:?}");
    // ... and the corners go darker.
    for (x, y) in [(2, 2), (157, 2), (2, 117), (157, 117)] {
        let (pa, pb) = (mean16(&a, x, y, 2), mean16(&b, x, y, 2));
        assert!(pb[1] < pa[1] * 0.8, "corner {x},{y}: {pa:?} -> {pb:?}");
    }

    // Three exposures from one EXR: scene-linear files, each twice as bright.
    let exp = mcp.ok(
        "render",
        json!({"action": "post", "files": [noisy], "exposures": [-1, 0, 1], "suffix": "_x"}),
    );
    let outs = exp.data["files"][0]["outputs"].as_array().unwrap();
    let names: Vec<&str> = outs
        .iter()
        .map(|o| {
            std::path::Path::new(o["path"].as_str().unwrap())
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
        })
        .collect();
    assert_eq!(
        names,
        ["noisy_x_ev-1.exr", "noisy_x_ev+0.exr", "noisy_x_ev+1.exr"]
    );
    let means: Vec<f64> = outs
        .iter()
        .map(|o| o["stats"]["mean"].as_f64().unwrap())
        .collect();
    let input_mean = exp.data["files"][0]["stats"]["mean"].as_f64().unwrap();
    assert!(
        (means[1] - input_mean).abs() < input_mean * 0.01,
        "{means:?} vs {input_mean}"
    );
    assert!(
        (means[0] * 2.0 - means[1]).abs() < means[1] * 0.01,
        "{means:?}"
    );
    assert!(
        (means[2] - means[1] * 2.0).abs() < means[1] * 0.02,
        "{means:?}"
    );
    for o in outs {
        let p = std::path::Path::new(o["path"].as_str().unwrap());
        assert_eq!(o["size_bytes"], std::fs::metadata(p).unwrap().len());
        assert_eq!(o["sha256"].as_str().unwrap(), sha256_hex(p));
    }
    // The noisy input and nothing else was ever overwritten or left half written.
    let leftovers: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("bmcp-tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // Read-only servers refuse to write.
    let mut ro = Mcp::start_with(&["--read-only"]);
    let denied = ro.call(
        "render",
        json!({"action": "post", "files": [noisy], "denoise": true}),
    );
    assert!(
        denied.error && denied.text.contains("read-only"),
        "{}",
        denied.text
    );

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore = "needs Blender installed"]
fn misspelt_arguments_and_lossy_steps_are_refused() {
    let dir = std::env::temp_dir().join(format!("bmcp-sweep-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = |name: &str| dir.join(name).to_string_lossy().replace('\\', "/");
    let mut mcp = Mcp::start();
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    let refused = |mcp: &mut Mcp, tool: &str, args: Value, why: &str| {
        let out = mcp.call(tool, args);
        assert!(out.error && out.text.contains(why), "{tool}: {}", out.text);
    };
    let exec = |mcp: &mut Mcp, code: &str| mcp.ok("exec", json!({"code": code})).text;

    // What a tool does not take is an error, not silently dropped.
    refused(
        &mut mcp,
        "undo",
        json!({"action": "redo"}),
        "has no argument 'action'",
    );
    refused(
        &mut mcp,
        "material",
        json!({"name": "M", "color": [1, 0, 0]}),
        "has no argument 'color'",
    );
    refused(
        &mut mcp,
        "batch",
        json!({"steps": [{"op": "object", "args": {"action": "create", "size": 1}}]}),
        "steps[0]: object has no argument 'size'",
    );
    refused(
        &mut mcp,
        "object",
        json!({"action": "transform", "objects": "Cube"}),
        "'objects' must be a list",
    );
    refused(
        &mut mcp,
        "inspect",
        json!({"target": "Cube"}),
        "object:Cube",
    );
    refused(
        &mut mcp,
        "scene",
        json!({"types": ["MSH"]}),
        "unknown object type",
    );
    refused(&mut mcp, "file", json!({"action": "export"}), "needs path");

    // A save cannot be rolled back, so nothing may follow it.
    refused(
        &mut mcp,
        "batch",
        json!({"steps": [
            {"op": "file", "args": {"action": "save_as", "path": path("a.blend")}},
            {"op": "object", "args": {"action": "delete", "objects": ["Nope"]}}
        ]}),
        "only as the last step",
    );

    // The top-level mode of the collection action counts.
    mcp.ok(
        "object",
        json!({"action": "collection", "objects": ["Cube"], "collection": "Extra", "mode": "link"}),
    );
    let users = exec(&mut mcp, "len(D.objects['Cube'].users_collection)");
    assert!(users.contains('2'), "{users}");

    // Clearing animation leaves drivers and takes shape keys along.
    exec(
        &mut mcp,
        "o = D.objects['Cube']\no.driver_add('location', 2).driver.expression = '1'\no.keyframe_insert('location', index=0, frame=1)\no.shape_key_add(name='Basis')\nk = o.shape_key_add(name='Up')\nk.keyframe_insert('value', frame=1)",
    );
    mcp.ok(
        "animate",
        json!({"action": "clear", "target": "object:Cube"}),
    );
    let left = exec(
        &mut mcp,
        "o = D.objects['Cube']\nka = o.data.shape_keys.animation_data\nprint(len(o.animation_data.drivers), o.animation_data.action, ka and ka.action)",
    );
    assert!(left.contains("1 None None"), "{left}");

    // Two objects on one action: clearing one leaves the other's keys alone.
    exec(
        &mut mcp,
        "a = D.objects.new('ShareA', None)\nb = D.objects.new('ShareB', None)\nfor o in (a, b):\n    C.scene.collection.objects.link(o)\na.keyframe_insert('location', frame=1)\nb.animation_data_create().action = a.animation_data.action\nif hasattr(b.animation_data, 'action_slot'):\n    b.animation_data.action_slot = a.animation_data.action.slots.new('OBJECT', 'ShareB')\nelse:\n    b.animation_data.action = a.animation_data.action.copy()\nb.keyframe_insert('location', frame=1)",
    );
    mcp.ok(
        "animate",
        json!({"action": "clear", "target": "object:ShareB", "path": "location"}),
    );
    let kept = mcp.ok(
        "animate",
        json!({"action": "get", "target": "object:ShareA"}),
    );
    assert!(kept.text.contains("location"), "{}", kept.text);

    // EEVEE by any name it has had.
    for engine in ["EEVEE", "BLENDER_EEVEE", "BLENDER_EEVEE_NEXT"] {
        mcp.ok("render", json!({"action": "configure", "engine": engine}));
    }

    // A curve that already existed carries the camera; a parented one is refused.
    exec(
        &mut mcp,
        "c = D.curves.new('Rail', 'CURVE')\nc.dimensions = '3D'\ns = c.splines.new('POLY')\ns.points.add(1)\ns.points[0].co = (10, 0, 0, 1)\ns.points[1].co = (10, 5, 0, 1)\nC.scene.collection.objects.link(D.objects.new('Rail', c))\nC.view_layer.update()",
    );
    mcp.ok(
        "animate",
        json!({"action": "camera_path", "mode": "curve", "curve": "Rail", "camera": "Camera", "targets": ["Cube"], "frames": 10}),
    );
    let at = exec(
        &mut mcp,
        "print(round(D.objects['Camera'].evaluated_get(C.evaluated_depsgraph_get()).matrix_world.translation.x))",
    );
    assert!(at.contains("10"), "{at}");
    exec(&mut mcp, "D.objects['Camera'].parent = D.objects['Light']");
    refused(
        &mut mcp,
        "animate",
        json!({"action": "camera_path", "mode": "orbit", "camera": "Camera", "targets": ["Cube"]}),
        "is parented",
    );

    // The shadow catcher takes its transparency with it; a sky world stays.
    mcp.ok("stage", json!({"ground": "shadow_catcher"}));
    mcp.ok("stage", json!({"ground": "none"}));
    let film = exec(&mut mcp, "print(C.scene.render.film_transparent)");
    assert!(film.contains("False"), "{film}");
    exec(
        &mut mcp,
        "w = C.scene.world\nw.use_nodes = True\nw.node_tree.nodes.new('ShaderNodeTexSky')",
    );
    let sun = mcp.ok("stage", json!({"lighting": "sun"}));
    assert!(sun.text.contains("world kept"), "{}", sun.text);

    // Packed paint is not dropped for the older file on disk.
    exec(
        &mut mcp,
        &format!(
            "i = D.images.new('Paint', 4, 4)\ni.filepath_raw = '{}'\ni.file_format = 'PNG'\ni.pixels = [1, 0, 0, 1] * 16\ni.save()\ni.pixels = [0, 1, 0, 1] * 16\ni.pack()\ni.use_fake_user = True",
            path("paint.png")
        ),
    );
    let unpack = mcp.call(
        "material",
        json!({"action": "textures", "mode": "unpack", "images": ["Paint"]}),
    );
    assert!(unpack.text.contains("stays packed"), "{}", unpack.text);
    exec(
        &mut mcp,
        &format!(
            "i = D.images.load('{}')\ni.name = 'Loose'\ni.use_fake_user = True\ni.pixels = [0, 0, 1, 1] * 16",
            path("paint.png")
        ),
    );
    refused(
        &mut mcp,
        "material",
        json!({"action": "textures", "mode": "replace", "images": ["Loose"], "path": path("paint.png")}),
        "unsaved edits",
    );

    // Purging is a change to the file.
    exec(&mut mcp, "D.meshes.new('Orphan')");
    mcp.ok(
        "file",
        json!({"action": "save_as", "path": path("b.blend")}),
    );
    mcp.ok("file", json!({"action": "purge"}));
    let info = mcp.ok("file", json!({"action": "info"}));
    assert!(info.text.contains("unsaved changes: yes"), "{}", info.text);

    // Light groups made for one render do not stay behind.
    mcp.ok(
        "render",
        json!({"engine": "CYCLES", "samples": 1, "resolution": [16, 16], "preview_size": 0,
               "light_groups": "per_light", "output": path("lg.png")}),
    );
    let groups = exec(&mut mcp, "print(len(C.view_layer.lightgroups))");
    assert!(groups.contains('0'), "{groups}");

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A private home for one test: the servers and Blenders it starts get it
/// through their own environment only, so their discovery folder holds just
/// what this test makes, whatever runs beside it. Removed on drop.
struct Home {
    root: TestDir,
}

impl Home {
    fn new(test: &str) -> Self {
        let root = TestDir::new(test);
        for sub in [
            "AppData/Local",
            "AppData/Roaming",
            ".local/share",
            ".config",
        ] {
            std::fs::create_dir_all(root.0.join(sub)).unwrap();
        }
        Self { root }
    }

    /// The variables dirs::data_local_dir and Blender's user folders follow.
    fn env(&self) -> Vec<(&'static str, String)> {
        let at = |sub: &str| self.root.0.join(sub).to_string_lossy().into_owned();
        vec![
            ("HOME", at("")),
            ("USERPROFILE", at("")),
            ("LOCALAPPDATA", at("AppData/Local")),
            ("APPDATA", at("AppData/Roaming")),
            ("XDG_DATA_HOME", at(".local/share")),
            ("XDG_CONFIG_HOME", at(".config")),
        ]
    }

    fn mcp(&self) -> Mcp {
        let env = self.env();
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        Mcp::start_env(&[], &env)
    }

    /// Where the server keeps its files under this home.
    fn app_dir(&self) -> std::path::PathBuf {
        let base = if cfg!(windows) {
            self.root.0.join("AppData/Local")
        } else if cfg!(target_os = "macos") {
            self.root.0.join("Library/Application Support")
        } else {
            self.root.0.join(".local/share")
        };
        base.join("rust-blender-mcp")
    }

    /// The instance file a bridge started under this home writes.
    fn record(&self, pid: u32) -> std::path::PathBuf {
        self.app_dir().join("instances").join(format!("{pid}.json"))
    }
}

/// Instance files a test plants, removed on drop only while they still hold
/// the bytes the test wrote.
struct Planted<'h>(&'h Home, Vec<(std::path::PathBuf, Vec<u8>)>);

impl<'h> Planted<'h> {
    fn new(home: &'h Home) -> Self {
        Self(home, Vec::new())
    }

    fn plant(&mut self, pid: u32, pipe: &str) -> std::path::PathBuf {
        let bytes = serde_json::to_vec_pretty(&json!({
            "pid": pid, "pipe": pipe, "token": "unused", "blender_version": "5.3.0",
            "bridge_version": "0.0.0", "headless": true, "started_unix": 1, "capabilities": [],
        }))
        .unwrap();
        self.plant_bytes(pid, bytes)
    }

    /// Writes `bytes` as the instance file of `pid`.
    fn plant_bytes(&mut self, pid: u32, bytes: Vec<u8>) -> std::path::PathBuf {
        let path = self.0.record(pid);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Never replace a file this test did not write.
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap_or_else(|e| panic!("{} exists already: {e}", path.display()));
        out.write_all(&bytes).unwrap();
        self.1.push((path.clone(), bytes));
        path
    }
}

impl Drop for Planted<'_> {
    fn drop(&mut self) {
        for (path, bytes) in &self.1 {
            if std::fs::read(path).is_ok_and(|now| now == *bytes) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// A bridge socket name that was never created.
fn unused_pipe(pid: u32) -> String {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("bmcp-{pid}-{:x}{nanos:x}{n:x}", std::process::id())
}

/// The pid of a process that has exited.
fn exited_pid() -> u32 {
    let mut quick = if cfg!(windows) {
        Command::new("cmd").args(["/C", "exit 0"]).spawn()
    } else {
        Command::new("true").spawn()
    }
    .expect("a short process starts");
    let pid = quick.id();
    quick.wait().unwrap();
    pid
}

/// A bridge socket that exists but cannot be checked: a Windows pipe whose
/// only instance is taken answers busy. The record is planted under `pid`.
#[cfg(windows)]
fn busy_socket(
    planted: &mut Planted<'_>,
    pid: u32,
) -> (std::path::PathBuf, Box<dyn std::any::Any>) {
    use interprocess::local_socket::{ListenerOptions, Stream, prelude::*};
    let pipe = unused_pipe(pid);
    let name = || bmcp_proto::socket_name(&pipe).unwrap();
    let listener = ListenerOptions::new().name(name()).create_sync().unwrap();
    let holder = Stream::connect(name()).unwrap();
    (planted.plant(pid, &pipe), Box::new((listener, holder)))
}

/// Named checks, reported together so one run shows every result.
#[derive(Default)]
struct SessionChecks {
    passed: Vec<String>,
    failed: Vec<String>,
    not_run: Vec<String>,
}

impl SessionChecks {
    fn check(&mut self, name: &str, ok: bool, detail: impl std::fmt::Display) {
        if ok {
            self.passed.push(name.to_string());
        } else {
            self.failed.push(format!("{name}: {detail}"));
        }
    }

    fn skip(&mut self, name: &str, why: &str) {
        self.not_run.push(format!("{name}: {why}"));
    }

    fn finish(self, test: &str) {
        let report = json!({"test": test, "passed": self.passed, "failed": self.failed,
                            "not_run": self.not_run});
        println!("SESSION_CHECKS {report}");
        assert!(self.failed.is_empty(), "{report:#}");
    }
}

/// session action=list, as text and structured data.
struct Listed {
    text: String,
    data: Value,
}

impl Listed {
    fn of(mcp: &mut Mcp) -> Self {
        let out = mcp.ok("session", json!({"action": "list"}));
        Self {
            text: out.text,
            data: out.data,
        }
    }

    fn status(&self, pid: u32) -> Value {
        self.data["instances"]
            .as_array()
            .and_then(|all| all.iter().find(|i| i["pid"] == pid))
            .map(|i| i["status"].clone())
            .unwrap_or(Value::Null)
    }

    fn line(&self, pid: u32) -> String {
        line_of(&self.text, &format!("pid {pid} |"))
    }
}

fn line_of(text: &str, needle: &str) -> String {
    text.lines()
        .find(|l| l.contains(needle))
        .unwrap_or_default()
        .to_string()
}

/// The text of the blender://instances resource.
fn instances_resource(mcp: &mut Mcp) -> String {
    let resource = mcp.request("resources/read", json!({"uri": "blender://instances"}));
    resource["result"]["contents"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// Whether a list or resource text tells the caller that nothing runs.
fn claims_absence(text: &str) -> bool {
    text.contains("launch")
        || text.contains("None of these is live")
        || text.contains("No local Blender instances are running")
        || text.contains("No Blender instances are running")
}

#[test]
#[ignore = "needs Blender installed"]
fn session_list_tells_live_instances_from_stale_files() {
    let mut checks = SessionChecks::default();
    let home = Home::new("tells");
    let mut host = home.mcp();
    let launched = host.ok("session", json!({"action": "launch", "headless": true}));
    let live = launched.data["pid"].as_u64().expect("pid") as u32;
    // A second server holds no connection to that Blender.
    let mut observer = home.mcp();

    // A pid now used by a process that is not Blender (a reused pid), and
    // the pid of a process that has exited.
    let reused = observer.child.id();
    let exited = exited_pid();
    let mut planted = Planted::new(&home);
    let reused_file = planted.plant(reused, &unused_pipe(reused));
    let exited_file = planted.plant(exited, &unused_pipe(exited));
    #[cfg(windows)]
    let busy = {
        let pid = std::process::id();
        let (file, socket) = busy_socket(&mut planted, pid);
        Some((pid, file, socket))
    };
    #[cfg(not(windows))]
    let busy: Option<(u32, std::path::PathBuf, ())> = None;
    if busy.is_none() {
        for name in [
            "busy_is_inaccessible",
            "busy_file_kept",
            "busy_close_refused",
        ] {
            checks.skip(name, "needs a Windows pipe");
        }
    }

    let listed = Listed::of(&mut observer);
    let mut pids = vec![live, reused, exited];
    pids.extend(busy.as_ref().map(|b| b.0));
    checks.check(
        "list_names_every_file",
        pids.iter().all(|p| !listed.line(*p).is_empty()),
        &listed.text,
    );
    checks.check(
        "probed_live_is_live",
        listed.status(live) == "live" && !listed.line(live).contains("STALE"),
        format!("{} / {}", listed.status(live), listed.line(live)),
    );
    for (name, pid) in [
        ("reused_pid_is_stale", reused),
        ("exited_pid_is_stale", exited),
    ] {
        checks.check(
            name,
            listed.status(pid) == "stale" && listed.line(pid).contains("STALE: nothing listens"),
            format!("{} / {}", listed.status(pid), listed.line(pid)),
        );
    }
    if let Some((pid, ..)) = &busy {
        checks.check(
            "busy_is_inaccessible",
            listed.status(*pid) == "inaccessible" && listed.line(*pid).contains("INACCESSIBLE"),
            format!("{} / {}", listed.status(*pid), listed.line(*pid)),
        );
    }
    checks.check(
        "live_present_no_verdict",
        !claims_absence(&listed.text) && !listed.text.contains("No live bridge confirmed"),
        &listed.text,
    );
    checks.check(
        "stale_files_kept",
        reused_file.is_file() && exited_file.is_file(),
        "a probe deleted a file",
    );
    if let Some((_, file, ..)) = &busy {
        checks.check("busy_file_kept", file.is_file(), "a probe deleted it");
    }

    // The server holding the connection probes it too, and finds it live.
    let own = Listed::of(&mut host);
    checks.check(
        "held_live_is_live",
        own.status(live) == "live" && own.text.contains(&format!("* pid {live} |")),
        &own.text,
    );
    let text = instances_resource(&mut observer);
    checks.check(
        "resource_marks_stale",
        line_of(&text, &format!("pid {exited} |")).contains("STALE"),
        &text,
    );
    let live_line = line_of(&text, &format!("pid {live} |"));
    checks.check(
        "resource_live_unmarked",
        !live_line.is_empty() && !live_line.contains("STALE") && !live_line.contains("INACC"),
        &text,
    );
    if let Some((pid, ..)) = &busy {
        checks.check(
            "resource_marks_inaccessible",
            line_of(&text, &format!("pid {pid} |")).contains("INACCESSIBLE"),
            &text,
        );
    } else {
        checks.skip("resource_marks_inaccessible", "needs a Windows pipe");
    }

    // Closing a stale pid says so and closes nothing; unowned live or
    // unchecked instances are still refused.
    let closed = observer.call("session", json!({"action": "close", "pid": exited}));
    checks.check(
        "stale_close_explains",
        closed.error && closed.text.contains("stale") && closed.text.contains("Nothing was closed"),
        &closed.text,
    );
    checks.check(
        "stale_close_keeps_file",
        exited_file.is_file(),
        "close deleted it",
    );
    let closed = observer.call("session", json!({"action": "close", "pid": live}));
    checks.check(
        "live_close_refused",
        closed.error && closed.text.contains("it launched"),
        &closed.text,
    );
    if let Some((pid, file, ..)) = &busy {
        let closed = observer.call("session", json!({"action": "close", "pid": pid}));
        checks.check(
            "busy_close_refused",
            closed.error && closed.text.contains("it launched") && file.is_file(),
            &closed.text,
        );
    }

    // The probes left the bridge serving the client it already had. The host
    // keeps its connection, so this does not test the idle exit: see
    // session_probe_leaves_an_unconnected_headless_blender_running.
    let scene = host.call("scene", json!({}));
    checks.check("live_still_serves", !scene.error, &scene.text);
    drop(observer);
    host.ok("session", json!({"action": "close"}));
    drop(busy);
    drop(planted);
    drop(home);
    checks.finish("session_list_tells_live_instances_from_stale_files");
}

#[test]
#[ignore = "needs Blender installed"]
fn session_list_never_calls_unchecked_instances_dead() {
    let mut checks = SessionChecks::default();
    // The verdict covers every record in the folder, so the observer gets a
    // folder that holds only what this test plants.
    let home = Home::new("unchecked");
    let mut observer = home.mcp();

    // Every bridge gone: absence, and the advice to launch, are earned.
    {
        let mut stale = Planted::new(&home);
        let (a, b) = (exited_pid(), exited_pid());
        stale.plant(a, &unused_pipe(a));
        stale.plant(b, &unused_pipe(b));
        let listed = Listed::of(&mut observer);
        checks.check(
            "all_stale_listed_stale",
            listed.status(a) == "stale" && listed.status(b) == "stale",
            &listed.text,
        );
        checks.check(
            "all_stale_advises_launch",
            listed
                .text
                .contains("None of these is live. Use action=launch"),
            &listed.text,
        );
        let text = instances_resource(&mut observer);
        checks.check(
            "all_stale_resource_says_none_live",
            text.contains("None of these is live") && text.matches("STALE").count() == 2,
            &text,
        );
    }

    // Only bridges that could not be checked: nothing is known to be dead.
    let mut odd = Planted::new(&home);
    let named = exited_pid();
    // The socket name of another pid fails the form check.
    odd.plant(named, &unused_pipe(named + 1));
    #[cfg(windows)]
    let busy = Some(busy_socket(&mut odd, exited_pid()));
    #[cfg(not(windows))]
    let busy: Option<(std::path::PathBuf, ())> = None;
    let unchecked = |checks: &mut SessionChecks, observer: &mut Mcp, stage: &str, n: usize| {
        let listed = Listed::of(observer);
        let statuses: Vec<Value> = listed.data["instances"]
            .as_array()
            .map(|all| all.iter().map(|i| i["status"].clone()).collect())
            .unwrap_or_default();
        checks.check(
            &format!("{stage}_listed"),
            statuses.len() == n && !statuses.contains(&json!("live")),
            &listed.text,
        );
        checks.check(
            &format!("{stage}_no_absence_or_launch_advice"),
            !claims_absence(&listed.text),
            &listed.text,
        );
        checks.check(
            &format!("{stage}_says_unconfirmed"),
            listed.text.contains("No live bridge confirmed"),
            &listed.text,
        );
        let text = instances_resource(observer);
        checks.check(
            &format!("{stage}_resource_unconfirmed"),
            text.contains("INACCESSIBLE")
                && text.contains("No live bridge confirmed")
                && !claims_absence(&text),
            &text,
        );
    };
    let n = 1 + usize::from(busy.is_some());
    unchecked(&mut checks, &mut observer, "unchecked_only", n);
    let listed = Listed::of(&mut observer);
    checks.check(
        "bad_name_is_inaccessible",
        listed.status(named) == "inaccessible"
            && listed.line(named).contains("not a bridge socket"),
        listed.line(named),
    );

    // Gone and unchecked together: still nothing known to be dead.
    let gone = exited_pid();
    odd.plant(gone, &unused_pipe(gone));
    unchecked(&mut checks, &mut observer, "mixed", n + 1);
    drop(busy);
    drop(odd);

    // Records that cannot be read are reported by file name, without their
    // contents, and never taken as no instance at all.
    let mut bad = Planted::new(&home);
    let shape = exited_pid();
    bad.plant_bytes(
        shape,
        br#"{"pid": "SECRET-VALUE-1", "pipe": "SECRET-VALUE-2", "token": "SECRET-VALUE-3"}"#
            .to_vec(),
    );
    let cut = exited_pid();
    bad.plant_bytes(cut, br#"{"pid": 1, "token": "SECRET-VALUE-4"#.to_vec());
    // A record that parses, with its token where the socket name belongs.
    let swapped = exited_pid();
    bad.plant(swapped, "SECRET-VALUE-5");
    let denied = exited_pid();
    let denied_file = bad.plant(denied, &unused_pipe(denied));
    let unlock = deny_read(&denied_file);
    let listed = Listed::of(&mut observer);
    let text = instances_resource(&mut observer);
    let unreadable = listed.data["unreadable"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let named_in = |pid: u32, reason: &str| {
        let file = format!("{pid}.json");
        unreadable.iter().any(|u| {
            u["file"] == file.as_str() && u["reason"].as_str().unwrap_or("").contains(reason)
        }) && line_of(&listed.text, &file).contains("UNREADABLE")
            && line_of(&text, &file).contains("UNREADABLE")
    };
    checks.check(
        "malformed_named",
        named_in(shape, "not a valid instance record") && named_in(cut, "not a valid"),
        &listed.text,
    );
    match &unlock {
        Some(_) => checks.check(
            "denied_named",
            named_in(denied, "could not be read"),
            &listed.text,
        ),
        None => checks.skip("denied_named", "the record stayed readable"),
    }
    checks.check(
        "rejected_name_reported",
        listed.status(swapped) == "inaccessible"
            && line_of(&text, &format!("pid {swapped} |")).contains("INACCESSIBLE"),
        &listed.text,
    );
    checks.check(
        "contents_not_repeated",
        !listed.text.contains("SECRET")
            && !listed.data.to_string().contains("SECRET")
            && !text.contains("SECRET"),
        &listed.text,
    );
    checks.check(
        "unreadable_not_absence",
        !claims_absence(&listed.text)
            && listed.text.contains("No live bridge confirmed")
            && !claims_absence(&text)
            && text.contains("No live bridge confirmed"),
        format!("{}\n---\n{text}", listed.text),
    );
    drop(unlock);

    // The automatic client is unchanged: it skips what it cannot read and
    // still removes the file of a bridge it finds gone.
    let gone = exited_pid();
    let gone_file = bad.plant(gone, &unused_pipe(gone));
    let call = observer.call("scene", json!({}));
    checks.check(
        "client_unchanged",
        call.error && !gone_file.exists() && home.record(shape).is_file(),
        &call.text,
    );
    drop(observer);
    drop(bad);
    drop(home);
    checks.finish("session_list_never_calls_unchecked_instances_dead");
}

/// Denies this account reading `path` until the guard drops; None if the
/// file stays readable (an administrator or root reads anyway).
fn deny_read(path: &std::path::Path) -> Option<Box<dyn std::any::Any>> {
    #[cfg(windows)]
    {
        struct Undo(std::path::PathBuf, String);
        impl Drop for Undo {
            fn drop(&mut self) {
                let _ = Command::new("icacls")
                    .arg(&self.0)
                    .args(["/remove:d", &self.1])
                    .stdout(Stdio::null())
                    .status();
            }
        }
        let out = Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .ok()?;
        let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let sid = format!("*{}", line.rsplit(',').next()?.trim_matches('"'));
        let undo = Undo(path.to_path_buf(), sid.clone());
        Command::new("icacls")
            .arg(path)
            .args(["/deny", &format!("{sid}:(RD)")])
            .stdout(Stdio::null())
            .status()
            .ok()
            .filter(|s| s.success())?;
        std::fs::read(path)
            .is_err()
            .then(|| Box::new(undo) as Box<dyn std::any::Any>)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        struct Undo(std::path::PathBuf);
        impl Drop for Undo {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, PermissionsExt::from_mode(0o600));
            }
        }
        let undo = Undo(path.to_path_buf());
        std::fs::set_permissions(path, PermissionsExt::from_mode(0o000)).ok()?;
        std::fs::read(path)
            .is_err()
            .then(|| Box::new(undo) as Box<dyn std::any::Any>)
    }
}

#[test]
#[ignore = "needs Blender installed"]
fn session_probe_leaves_an_unconnected_headless_blender_running() {
    let mut checks = SessionChecks::default();
    // Its own folder: an unrelated Blender cannot be found or probed here.
    let home = Home::new("idle");
    // A launch puts this build's bridge where Blender can load it.
    let mut host = home.mcp();
    host.ok("session", json!({"action": "launch", "headless": true}));
    host.ok("session", json!({"action": "close"}));
    drop(host);
    let bridges = home.app_dir().join("bridge");
    let module = std::fs::read_dir(&bridges)
        .unwrap()
        .flatten()
        .flat_map(|d| std::fs::read_dir(d.path()).into_iter().flatten().flatten())
        .filter(|f| f.file_name().to_string_lossy().starts_with("bmcp_bridge"))
        .max_by_key(|f| f.metadata().and_then(|m| m.modified()).ok())
        .expect("a bridge copy");
    let dir = serde_json::to_string(&module.path().parent().unwrap().to_string_lossy()).unwrap();
    let Some(blender) = std::env::var_os("BLENDER_PATH") else {
        checks.skip("all", "BLENDER_PATH is not set");
        return checks.finish("session_probe_leaves_an_unconnected_headless_blender_running");
    };

    // A headless Blender serving a bridge no client has connected to. It
    // leaves 2 s after its last client disconnects, or after 60 s with none.
    let mut blender = Command::new(blender)
        .args(["--background", "--python-exit-code", "1", "--python-expr"])
        .arg(format!(
            "import sys; sys.path.insert(0, {dir}); import bmcp_bridge; bmcp_bridge.serve_forever()"
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .envs(home.env())
        .spawn()
        .expect("Blender starts");
    let pid = blender.id();
    let started = Instant::now();
    let written = || {
        std::fs::read(home.record(pid)).is_ok_and(|b| serde_json::from_slice::<Value>(&b).is_ok())
    };
    while !written() && started.elapsed() < Duration::from_secs(90) {
        assert!(
            blender.try_wait().unwrap().is_none(),
            "Blender exited at startup"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // Probe it once, then stay silent for longer than the 2 s exit. A probe
    // counted as a client that left would end the Blender in that silence;
    // probing again could restart the timer and hide it.
    let mut observer = home.mcp();
    let listed = Listed::of(&mut observer);
    let probed = Instant::now();
    checks.check(
        "probed_once_is_live",
        listed.status(pid) == "live",
        &listed.text,
    );
    std::thread::sleep(Duration::from_secs(5));
    checks.check(
        "unconnected_blender_outlives_a_probe",
        blender.try_wait().unwrap().is_none() && home.record(pid).is_file(),
        format!("it was gone {:?} after the probe", probed.elapsed()),
    );

    // A real client connects and leaves; the Blender then exits on its own.
    let used = observer.call("session", json!({"action": "use", "pid": pid}));
    let scene = observer.call("scene", json!({}));
    let running = blender.try_wait().unwrap().is_none();
    let served = !used.error && !scene.error && running;
    checks.check(
        "serves_a_real_client",
        served,
        format!("running: {running}\n{}\n{}", used.text, scene.text),
    );
    drop(observer);
    if served {
        let left = Instant::now();
        let exit = loop {
            let exit = blender.try_wait().unwrap();
            if exit.is_some() || left.elapsed() > Duration::from_secs(30) {
                break exit;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let recorded = home.record(pid).exists();
        checks.check(
            "exits_on_its_own_after_its_client",
            exit.is_some_and(|status| status.success()) && !recorded,
            format!("pid {pid} within 30 s: exit {exit:?}, record left: {recorded}"),
        );
    } else {
        checks.skip(
            "exits_on_its_own_after_its_client",
            "no client was served by a running Blender",
        );
    }
    drop(home);
    checks.finish("session_probe_leaves_an_unconnected_headless_blender_running");
}

/// The help of `object` `scale` on create and of `bake` `kind=diffuse` says
/// what Blender measurably does. `engine_*` checks record that behaviour and
/// hold with or without the help; `help_*` checks need the corrected help.
#[test]
#[ignore = "needs Blender installed"]
fn primitive_scale_and_diffuse_bake_help_match_blender() {
    fn record(checks: &mut Vec<(String, bool, String)>, name: &str, ok: bool, detail: String) {
        checks.push((name.to_string(), ok, detail));
    }
    fn near(a: &[f64], b: &[f64], tol: f64) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() <= tol)
    }
    fn to_srgb(c: f64) -> f64 {
        if c <= 0.003_130_8 {
            12.92 * c
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        }
    }
    fn to_linear(c: f64) -> f64 {
        if c <= 0.040_45 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    fn floats(v: &Value) -> Vec<f64> {
        v.as_array()
            .map(|a| a.iter().filter_map(Value::as_f64).collect())
            .unwrap_or_default()
    }
    let mut checks = Vec::new();
    let mut mcp = Mcp::start();

    // What the server advertises to clients.
    let listing = mcp.request("tools/list", json!({}));
    let tool = |name: &str| -> Value {
        listing["result"]["tools"]
            .as_array()
            .and_then(|t| t.iter().find(|t| t["name"] == name))
            .cloned()
            .unwrap_or_else(|| panic!("tool {name} is not listed"))
    };
    let (object, bake) = (tool("object"), tool("bake"));
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let scale_help = text(&object["inputSchema"]["properties"]["scale"]["description"]);
    let kind_help = text(&bake["inputSchema"]["properties"]["kind"]["description"]);
    let bake_help = text(&bake["description"]);
    for (name, help, phrase) in [
        (
            "help_scale_into_mesh",
            &scale_help,
            "built into the mesh (object scale stays 1)",
        ),
        (
            "help_scale_cube",
            &scale_help,
            "cube, sphere, cylinder and cone are 2 m across by default, so scale [1, 2, 3] makes a 2 x 4 x 6 m cube",
        ),
        (
            "help_scale_metres",
            &scale_help,
            "options.size 1 (cube), radius 0.5 (sphere), radius 0.5 and depth 1 (cylinder) or radius1 0.5 and depth 1 (cone)",
        ),
        (
            "help_scale_no_depth",
            &scale_help,
            "sphere and ico_sphere take no depth",
        ),
        (
            "help_scale_ico",
            &scale_help,
            "ico_sphere takes radius too, but its bounds can come out narrower",
        ),
        (
            "help_scale_ignored",
            &scale_help,
            "plane, grid, circle and monkey ignore it",
        ),
        (
            "help_scale_torus",
            &scale_help,
            "torus takes it as object scale",
        ),
        (
            "help_scale_transform",
            &scale_help,
            "For transform: the object scale",
        ),
        (
            "help_kind_aliases",
            &kind_help,
            "diffuse (also base_color, color, albedo) bakes the diffuse colour contribution without light or shadow, not the raw Base Color",
        ),
        (
            "help_kind_dielectric",
            &kind_help,
            "a non-metallic, non-transmissive Principled surface at default settings bakes a few percent darker than its Base Color",
        ),
        (
            "help_kind_metallic",
            &kind_help,
            "Metallic scales it down, and Metallic 1 or Transmission Weight 1 bakes black",
        ),
        (
            "help_kind_combined",
            &kind_help,
            "combined includes the lighting",
        ),
        ("help_bake_tool", &bake_help, "diffuse colour (no lighting)"),
    ] {
        record(
            &mut checks,
            name,
            help.contains(phrase),
            format!("{phrase:?} in {help:?}"),
        );
    }

    // No exact size for ico_sphere and no raw Base Color promise.
    record(
        &mut checks,
        "help_scale_no_ico_bounds",
        !scale_help.is_empty() && !scale_help.contains("ico_sphere, cylinder"),
        scale_help.clone(),
    );
    record(
        &mut checks,
        "help_kind_no_raw_base_color",
        !kind_help.contains("the Base Color without light"),
        kind_help.clone(),
    );

    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    mcp.ok(
        "exec",
        json!({"code": "for o in list(D.objects):\n    D.objects.remove(o)"}),
    );

    // Primitives: what create's scale does to each kind.
    let scale = json!([1, 2, 3]);
    let mut made = Vec::new();
    for kind in ["cube", "sphere", "ico_sphere", "cylinder", "cone", "torus"] {
        made.push((format!("S_{kind}"), kind, json!({"scale": scale})));
    }
    for kind in ["plane", "grid", "circle", "monkey"] {
        made.push((format!("S_{kind}"), kind, json!({"scale": scale})));
        made.push((format!("U_{kind}"), kind, json!({})));
    }
    for (kind, options) in [
        ("cube", json!({"size": 1})),
        ("sphere", json!({"radius": 0.5})),
        ("ico_sphere", json!({"radius": 0.5})),
        ("cylinder", json!({"radius": 0.5, "depth": 1})),
        ("cone", json!({"radius1": 0.5, "depth": 1})),
    ] {
        made.push((
            format!("M_{kind}"),
            kind,
            json!({"scale": scale, "options": options}),
        ));
    }
    made.push(("T_plane".to_string(), "plane", json!({})));
    for (name, kind, extra) in &made {
        let mut args = json!({"action": "create", "kind": kind, "name": name});
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        mcp.ok("object", args);
    }
    mcp.ok(
        "object",
        json!({"action": "transform", "objects": ["T_plane"], "scale": scale}),
    );
    let measured = printed_json(&mcp.ok(
        "exec",
        json!({"code": "import json\nprint(json.dumps({o.name: [list(o.dimensions), list(o.scale)] for o in D.objects}))", "read_only": true}),
    ));
    let dims = |name: &str| floats(&measured[name][0]);
    let obj_scale = |name: &str| floats(&measured[name][1]);
    let unit = [1.0, 1.0, 1.0];
    for kind in ["cube", "sphere", "cylinder", "cone"] {
        let name = format!("S_{kind}");
        let ok = near(&dims(&name), &[2.0, 4.0, 6.0], 1e-3) && near(&obj_scale(&name), &unit, 1e-6);
        record(
            &mut checks,
            &format!("engine_scale_{kind}"),
            ok,
            format!("{}", measured[&name]),
        );
        let name = format!("M_{kind}");
        let ok = near(&dims(&name), &[1.0, 2.0, 3.0], 1e-3) && near(&obj_scale(&name), &unit, 1e-6);
        record(
            &mut checks,
            &format!("engine_metres_{kind}"),
            ok,
            format!("{}", measured[&name]),
        );
    }
    // radius 0.5 sizes an ico sphere only roughly: narrower on X.
    let d = dims("M_ico_sphere");
    let target = [1.0, 2.0, 3.0];
    let ok = d.len() == 3
        && d.iter()
            .zip(target)
            .all(|(v, t)| *v <= t + 1e-3 && *v >= 0.85 * t)
        && d[0] < 0.99
        && near(&obj_scale("M_ico_sphere"), &unit, 1e-6);
    record(
        &mut checks,
        "engine_metres_ico_sphere_approx",
        ok,
        format!("{}", measured["M_ico_sphere"]),
    );
    // An ico sphere's widest vertices miss the X axis: about 2 m across.
    let d = dims("S_ico_sphere");
    let ok = d.len() == 3
        && (d[0] - 2.0).abs() < 0.15
        && near(&d[1..], &[4.0, 6.0], 1e-3)
        && near(&obj_scale("S_ico_sphere"), &unit, 1e-6);
    record(
        &mut checks,
        "engine_scale_ico_sphere",
        ok,
        format!("{}", measured["S_ico_sphere"]),
    );
    for kind in ["plane", "grid", "circle", "monkey"] {
        let (s, u) = (format!("S_{kind}"), format!("U_{kind}"));
        let base = dims(&u);
        let ok = base.len() == 3
            && base[0] > 0.5
            && near(&dims(&s), &base, 1e-6)
            && near(&obj_scale(&s), &unit, 1e-6);
        record(
            &mut checks,
            &format!("engine_ignored_{kind}"),
            ok,
            format!("{} vs {}", measured[&s], measured[&u]),
        );
    }
    let ok = near(&dims("T_plane"), &[2.0, 4.0, 0.0], 1e-3)
        && near(&obj_scale("T_plane"), &[1.0, 2.0, 3.0], 1e-6);
    record(
        &mut checks,
        "engine_transform_plane",
        ok,
        format!("{}", measured["T_plane"]),
    );
    let ok = near(&dims("S_torus"), &[2.5, 5.0, 1.5], 1e-3)
        && near(&obj_scale("S_torus"), &[1.0, 2.0, 3.0], 1e-6);
    record(
        &mut checks,
        "engine_torus_object_scale",
        ok,
        format!("{}", measured["S_torus"]),
    );

    // Spheres take no depth; cylinder and cone (above) do.
    for kind in ["sphere", "ico_sphere"] {
        let out = mcp.call(
            "object",
            json!({"action": "create", "kind": kind, "name": format!("D_{kind}"),
                   "scale": scale, "options": {"radius": 0.5, "depth": 1}}),
        );
        record(
            &mut checks,
            &format!("engine_depth_refused_{kind}"),
            out.error && out.text.contains("'depth' is neither an option"),
            out.text.lines().next().unwrap_or_default().to_string(),
        );
    }

    // Diffuse bakes: a dark scene, then a bright one, then no specular layer.
    let base_color = [0.5, 0.2, 0.05];
    mcp.ok(
        "exec",
        json!({"code": r#"
for o in list(D.objects):
    D.objects.remove(o)
bpy.ops.mesh.primitive_plane_add(size=2)
o = C.active_object
o.name = 'BakePlane'
m = D.materials.new('BakeMat')
m.use_nodes = True
m.node_tree.nodes['Principled BSDF'].inputs['Base Color'].default_value = (0.5, 0.2, 0.05, 1)
o.data.materials.append(m)
w = C.scene.world or D.worlds.new('BakeWorld')
C.scene.world = w
w.use_nodes = True
w.node_tree.nodes['Background'].inputs['Strength'].default_value = 0
"#}),
    );
    let bake_into = |mcp: &mut Mcp, kind: &str, image: &str, samples: u32| -> Outcome {
        mcp.ok(
            "bake",
            json!({"object": "BakePlane", "kind": kind, "size": 32, "samples": samples,
                   "image": image, "preview_size": 0}),
        )
    };
    bake_into(&mut mcp, "diffuse", "BakeDark", 1);
    mcp.ok(
        "exec",
        json!({"code": "bpy.ops.object.light_add(type='SUN', location=(0, 0, 5))\nC.active_object.data.energy = 20\nC.scene.world.node_tree.nodes['Background'].inputs['Strength'].default_value = 5"}),
    );
    bake_into(&mut mcp, "diffuse", "BakeLit", 1);
    // Each alias bakes the same diffuse colour.
    for alias in ["albedo", "base_color", "color"] {
        let image = format!("BakeAlias_{alias}");
        let out = mcp.call(
            "bake",
            json!({"object": "BakePlane", "kind": alias, "size": 32, "samples": 1,
                   "image": image, "preview_size": 0}),
        );
        record(
            &mut checks,
            &format!("engine_alias_{alias}"),
            !out.error && out.text.contains("Baked diffuse 32x32 for BakePlane in"),
            out.text.lines().next().unwrap_or_default().to_string(),
        );
    }

    bake_into(&mut mcp, "combined", "BakeCombined", 4);
    mcp.ok(
        "exec",
        json!({"code": "D.materials['BakeMat'].node_tree.nodes['Principled BSDF'].inputs['Specular IOR Level'].default_value = 0"}),
    );
    bake_into(&mut mcp, "diffuse", "BakeNoSpec", 1);
    // Metallic and transmissive controls (Specular IOR Level stays 0).
    for (image, setting) in [
        ("BakeMetal", "b.inputs['Metallic'].default_value = 1"),
        ("BakeHalfMetal", "b.inputs['Metallic'].default_value = 0.5"),
        (
            "BakeTransmit",
            "b.inputs['Metallic'].default_value = 0\nb.inputs['Transmission Weight'].default_value = 1",
        ),
    ] {
        mcp.ok(
            "exec",
            json!({"code": format!("b = D.materials['BakeMat'].node_tree.nodes['Principled BSDF']\n{setting}")}),
        );
        bake_into(&mut mcp, "diffuse", image, 1);
    }
    let px = printed_json(&mcp.ok(
        "exec",
        json!({"code": "import json, statistics as st\nnames = ['BakeDark', 'BakeLit', 'BakeCombined', 'BakeNoSpec', 'BakeMetal', 'BakeHalfMetal', 'BakeTransmit'] + ['BakeAlias_' + a for a in ('albedo', 'base_color', 'color')]\nprint(json.dumps({n: [st.median(list(D.images[n].pixels)[i::4]) for i in range(3)] + [D.images[n].colorspace_settings.name] for n in names if n in D.images}))", "read_only": true}),
    ));
    let rgb = |name: &str| floats(&px[name]).into_iter().take(3).collect::<Vec<_>>();
    let (dark, lit, combined, nospec) = (
        rgb("BakeDark"),
        rgb("BakeLit"),
        rgb("BakeCombined"),
        rgb("BakeNoSpec"),
    );
    record(
        &mut checks,
        "engine_diffuse_ignores_light",
        dark.len() == 3 && near(&dark, &lit, 1.0 / 255.0 + 1e-6),
        format!("dark {dark:?} lit {lit:?}"),
    );
    for alias in ["albedo", "base_color", "color"] {
        let pixels = rgb(&format!("BakeAlias_{alias}"));
        record(
            &mut checks,
            &format!("engine_alias_{alias}_pixels"),
            pixels.len() == 3 && near(&pixels, &lit, 1e-6),
            format!("{alias} {pixels:?} diffuse {lit:?}"),
        );
    }
    for (check, image) in [
        ("engine_diffuse_metallic_black", "BakeMetal"),
        ("engine_diffuse_transmission_black", "BakeTransmit"),
    ] {
        let pixels = rgb(image);
        record(
            &mut checks,
            check,
            pixels.len() == 3 && pixels.iter().all(|c| *c < 1.0 / 255.0),
            format!("{image} {pixels:?}"),
        );
    }
    let half = rgb("BakeHalfMetal");
    let ratios: Vec<f64> = half
        .iter()
        .zip(&nospec)
        .map(|(h, n)| to_linear(*h) / to_linear(*n))
        .collect();
    record(
        &mut checks,
        "engine_diffuse_half_metallic_scaled",
        ratios.len() == 3 && ratios.iter().all(|r| (0.4..0.6).contains(r)),
        format!("Metallic 0.5 / 0 linear {ratios:?}"),
    );
    record(
        &mut checks,
        "engine_combined_sees_light",
        combined.len() == 3 && !near(&combined, &lit, 0.1),
        format!("combined {combined:?} diffuse {lit:?}"),
    );
    let expected: Vec<f64> = base_color.iter().map(|c| to_srgb(*c)).collect();
    record(
        &mut checks,
        "engine_diffuse_no_specular_is_base_color",
        px["BakeNoSpec"][3] == "sRGB" && near(&nospec, &expected, 1.5 / 255.0),
        format!(
            "no specular {nospec:?} sRGB Base Color {expected:?} {}",
            px["BakeNoSpec"]
        ),
    );
    let ratios: Vec<f64> = lit
        .iter()
        .zip(base_color)
        .map(|(c, b)| to_linear(*c) / b)
        .collect();
    let ok = ratios.len() == 3
        && ratios.iter().all(|r| (0.9..0.99).contains(r))
        && ratios.iter().all(|r| (r - ratios[0]).abs() < 0.03);
    record(
        &mut checks,
        "engine_diffuse_specular_few_percent_darker",
        ok,
        format!("linear diffuse / Base Color {ratios:?}"),
    );
    mcp.ok("session", json!({"action": "close"}));

    let passed: Vec<&str> = checks
        .iter()
        .filter(|c| c.1)
        .map(|c| c.0.as_str())
        .collect();
    let failed: Vec<Value> = checks
        .iter()
        .filter(|c| !c.1)
        .map(|c| json!({"check": c.0, "detail": c.2}))
        .collect();
    println!(
        "T37_CHECKS {}",
        json!({"passed": passed, "failed": failed, "total": checks.len()})
    );
    assert!(failed.is_empty(), "failed checks: {failed:#?}");
}

/// Every render output with a file sha256 also gets `pixels_sha256`, the
/// hash of its decoded PNG samples: pixel-identical renders whose files
/// differ only in Blender's metadata match, a changed pixel does not, and a
/// file changed after its sha256 was recorded is reported, not hashed.
/// `engine_*` checks record what Blender and the files do and hold on the
/// base too; the others need the pixel hashes.
#[test]
#[ignore = "needs Blender installed"]
fn render_outputs_report_decoded_pixel_hashes() {
    fn record(checks: &mut Vec<(String, bool, String)>, name: &str, ok: bool, detail: String) {
        checks.push((name.to_string(), ok, detail));
    }
    /// Decoded samples at their stored depth, for an independent comparison.
    fn decoded(path: &std::path::Path) -> (image::ColorType, Vec<u8>) {
        let img = image::open(path).unwrap();
        (img.color(), img.as_bytes().to_vec())
    }
    let dir = std::env::temp_dir().join(format!("bmcp_e2e_pixels_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut checks = Vec::new();
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok(
        "exec",
        json!({"code": "s = C.scene\ns.render.engine = 'CYCLES'\ns.cycles.device = 'CPU'\ns.cycles.samples = 2\ns.cycles.use_denoising = False\ns.render.resolution_x, s.render.resolution_y, s.render.resolution_percentage = 64, 48, 100\ns.render.image_settings.file_format = 'PNG'\ns.render.image_settings.color_mode = 'RGBA'\ns.render.image_settings.color_depth = '8'"}),
    );
    let run = |mcp: &mut Mcp, name: &str| -> (Value, String, std::path::PathBuf) {
        let path = dir.join(name);
        let out = mcp.ok("render", json!({"output": path, "preview_size": 0}));
        (out.data["cells"][0].clone(), out.text, path)
    };
    let s = |v: &Value| v.as_str().unwrap_or_default().to_string();

    // The same scene rendered twice into two files whose metadata differs:
    // a note Blender writes into the file without drawing it.
    let note = |mcp: &mut Mcp, text: &str| {
        mcp.ok(
            "set",
            json!({"target": "scene", "values": {"render.use_stamp_note": true,
                   "render.use_stamp": false, "render.stamp_note_text": text}}),
        );
    };
    note(&mut mcp, "first take");
    let (a, a_text, a_path) = run(&mut mcp, "a.png");
    note(&mut mcp, "second take");
    let (b, _, b_path) = run(&mut mcp, "b.png");
    let notes = |p: &std::path::Path| {
        let raw = std::fs::read(p).unwrap();
        let has = |t: &[u8]| raw.windows(t.len()).any(|w| w == t);
        (has(b"first take"), has(b"second take"))
    };
    record(
        &mut checks,
        "engine_notes_in_metadata",
        notes(&a_path) == (true, false) && notes(&b_path) == (false, true),
        format!("{:?} {:?}", notes(&a_path), notes(&b_path)),
    );
    let (da, db) = (decoded(&a_path), decoded(&b_path));
    record(
        &mut checks,
        "engine_same_decoded_pixels",
        da == db && da.0 == image::ColorType::Rgba8,
        format!("{:?} {} bytes, equal {}", da.0, da.1.len(), da == db),
    );
    record(
        &mut checks,
        "engine_file_hashes_differ",
        a["sha256"].is_string() && a["sha256"] != b["sha256"],
        format!("{} vs {}", a["sha256"], b["sha256"]),
    );
    record(
        &mut checks,
        "engine_sha256_is_file_bytes",
        s(&a["sha256"]) == sha256_hex(&a_path),
        format!("{}", a["sha256"]),
    );
    record(
        &mut checks,
        "run_pixels_match",
        a["pixels_sha256"].as_str().is_some_and(|p| p.len() == 64)
            && a["pixels_sha256"] == b["pixels_sha256"],
        format!("{} vs {}", a["pixels_sha256"], b["pixels_sha256"]),
    );
    record(
        &mut checks,
        "run_pixel_shape",
        a["pixel_size"] == json!([64, 48]) && a["pixel_format"] == "rgba8",
        format!("{} {}", a["pixel_size"], a["pixel_format"]),
    );
    record(
        &mut checks,
        "run_text_names_pixels",
        a_text.contains(&format!("pixels_sha256 Camera: {}", s(&a["pixels_sha256"]))),
        a_text.clone(),
    );

    // One changed pixel region: the cube turns red.
    mcp.ok(
        "exec",
        json!({"code": "m = D.materials.new('PixelRed')\nm.diffuse_color = (1, 0, 0, 1)\nm.use_nodes = True\nm.node_tree.nodes['Principled BSDF'].inputs['Base Color'].default_value = (1, 0, 0, 1)\nD.objects['Cube'].data.materials.clear()\nD.objects['Cube'].data.materials.append(m)"}),
    );
    let (c, _, c_path) = run(&mut mcp, "c.png");
    let dc = decoded(&c_path);
    record(
        &mut checks,
        "engine_changed_decoded_pixels",
        dc.0 == da.0 && dc.1.len() == da.1.len() && dc.1 != da.1,
        format!(
            "{} of {} bytes differ",
            dc.1.iter().zip(&da.1).filter(|(x, y)| x != y).count(),
            da.1.len()
        ),
    );
    record(
        &mut checks,
        "run_changed_pixels_differ",
        c["pixels_sha256"].as_str().is_some_and(|p| p.len() == 64)
            && c["pixels_sha256"] != a["pixels_sha256"],
        format!("{} vs {}", c["pixels_sha256"], a["pixels_sha256"]),
    );

    // EXIF control: a's samples with an EXIF block that differs only in its
    // DateTime, then with a rotating orientation. skip_existing makes the
    // server report the files as they are, through the same render reply.
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    /// `png` with its eXIf chunk (Blender writes one) replaced by `exif`.
    fn with_exif(png: &[u8], exif: &[u8]) -> Vec<u8> {
        let mut out = png[..8].to_vec();
        let mut at = 8;
        let mut replaced = false;
        while at < png.len() {
            let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let kind = &png[at + 4..at + 8];
            if kind == b"eXIf" {
                let mut chunk = (exif.len() as u32).to_be_bytes().to_vec();
                chunk.extend_from_slice(b"eXIf");
                chunk.extend_from_slice(exif);
                let crc = crc32(&chunk[4..]);
                chunk.extend_from_slice(&crc.to_be_bytes());
                out.extend_from_slice(&chunk);
                replaced = true;
            } else {
                out.extend_from_slice(&png[at..at + 12 + len]);
            }
            at += 12 + len;
        }
        assert!(replaced, "the render has no eXIf chunk");
        out
    }
    /// Big-endian EXIF: IFD0 with Orientation and DateTime.
    fn exif(orientation: u16, date: &str) -> Vec<u8> {
        let mut e = b"MM\0*".to_vec();
        e.extend_from_slice(&8u32.to_be_bytes());
        e.extend_from_slice(&2u16.to_be_bytes());
        e.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1]);
        e.extend_from_slice(&orientation.to_be_bytes());
        e.extend_from_slice(&[0, 0, 0x01, 0x32, 0, 2, 0, 0, 0, 20]);
        e.extend_from_slice(&38u32.to_be_bytes());
        e.extend_from_slice(&0u32.to_be_bytes());
        let mut text = date.as_bytes().to_vec();
        text.resize(20, 0);
        e.extend_from_slice(&text);
        e
    }
    let a_bytes = std::fs::read(&a_path).unwrap();
    let mut exif_cells = Vec::new();
    for (name, orientation, date) in [
        ("x1.png", 1, "2026:12:21 01:00:00"),
        ("x2.png", 1, "2026:12:21 01:00:01"),
        ("x6.png", 6, "2026:12:21 01:00:00"),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, with_exif(&a_bytes, &exif(orientation, date))).unwrap();
        let out = mcp.ok(
            "render",
            json!({"output": path, "skip_existing": true, "preview_size": 0}),
        );
        exif_cells.push((out.data["cells"][0].clone(), path));
    }
    let (x1, x2, x6) = (&exif_cells[0].0, &exif_cells[1].0, &exif_cells[2].0);
    record(
        &mut checks,
        "engine_exif_files_skipped_as_written",
        exif_cells.iter().all(|(c, p)| {
            c["state"] == "skipped" && s(&c["sha256"]) == sha256_hex(p) && decoded(p) == da
        }) && x1["sha256"] != x2["sha256"],
        format!("{x1} | {x2} | {x6}"),
    );
    record(
        &mut checks,
        "exif_date_ignored",
        x1["pixels_sha256"].is_string()
            && x1["pixels_sha256"] == x2["pixels_sha256"]
            && x1["pixels_sha256"] == a["pixels_sha256"],
        format!(
            "{} {} a={}",
            x1["pixels_sha256"], x2["pixels_sha256"], a["pixels_sha256"]
        ),
    );
    record(
        &mut checks,
        "exif_orientation_counts",
        x6["pixels_sha256"].is_string() && x6["pixels_sha256"] != x1["pixels_sha256"],
        format!("{} vs {}", x6["pixels_sha256"], x1["pixels_sha256"]),
    );

    // Pass PNGs written next to the output get theirs too.
    let passes = mcp.ok(
        "render",
        json!({"output": dir.join("p.png"), "passes": ["z"], "pass_format": "png", "preview_size": 0}),
    );
    let zf = passes.data["cells"][0]["files"]
        .as_array()
        .and_then(|f| f.iter().find(|f| f["pass"] == "z"))
        .cloned()
        .unwrap_or_default();
    let z_path = std::path::PathBuf::from(s(&zf["path"]));
    record(
        &mut checks,
        "engine_pass_file_hashed",
        zf["sha256"].is_string() && z_path.is_file() && s(&zf["sha256"]) == sha256_hex(&z_path),
        format!("{zf}"),
    );
    record(
        &mut checks,
        "run_pass_pixels",
        zf["pixels_sha256"].as_str().is_some_and(|p| p.len() == 64)
            && zf["pixel_size"] == json!([64, 48])
            && zf["pixels_sha256"] != passes.data["cells"][0]["pixels_sha256"],
        format!("{zf}"),
    );

    // 16-bit output keeps its depth; EXR gets no pixel hash, with the reason.
    mcp.ok(
        "set",
        json!({"target": "scene", "values": {"render.image_settings.color_depth": "16"}}),
    );
    let (d16, _, d16_path) = run(&mut mcp, "d16.png");
    record(
        &mut checks,
        "engine_sixteen_bit_file",
        decoded(&d16_path).0 == image::ColorType::Rgba16,
        format!("{:?}", decoded(&d16_path).0),
    );
    record(
        &mut checks,
        "run_sixteen_bit_unreduced",
        d16["pixel_format"] == "rgba16" && d16["pixels_sha256"].is_string(),
        format!("{} {}", d16["pixel_format"], d16["pixels_sha256"]),
    );
    mcp.ok(
        "set",
        json!({"target": "scene", "values": {"render.image_settings.file_format": "OPEN_EXR", "render.image_settings.color_depth": "16"}}),
    );
    let (exr, _, _) = run(&mut mcp, "e.exr");
    record(
        &mut checks,
        "run_exr_not_hashed",
        exr["sha256"].is_string()
            && exr["pixels_sha256"].is_null()
            && exr.get("pixels_sha256").is_some()
            && s(&exr["pixels_note"]).contains("not a PNG"),
        format!("{exr}"),
    );
    mcp.ok(
        "set",
        json!({"target": "scene", "values": {"render.image_settings.file_format": "PNG", "render.image_settings.color_depth": "8"}}),
    );

    // A background job: status hashes the finished cell, image agrees, and
    // a file replaced afterwards is reported instead of hashed.
    let job_path = dir.join("job.png");
    let started = mcp.ok("render", json!({"action": "start", "output": job_path}));
    let job_id = s(&started.data["job_id"]);
    let st = wait_for_job(&mut mcp, &job_id);
    let cell = st["cells"][0].clone();
    let job_decoded = decoded(&job_path);
    record(
        &mut checks,
        "engine_job_succeeded",
        st["state"] == "succeeded" && s(&cell["sha256"]) == sha256_hex(&job_path),
        format!("{} {}", st["state"], cell["sha256"]),
    );
    record(
        &mut checks,
        "status_pixels",
        cell["pixels_sha256"]
            .as_str()
            .is_some_and(|p| p.len() == 64)
            && (job_decoded == dc) == (cell["pixels_sha256"] == c["pixels_sha256"]),
        format!(
            "{} (run c {}; decoded equal to c: {})",
            cell["pixels_sha256"],
            c["pixels_sha256"],
            job_decoded == dc
        ),
    );
    let img = mcp.ok(
        "render",
        json!({"action": "image", "job_id": job_id, "preview_size": 64}),
    );
    record(
        &mut checks,
        "image_pixels_match_status",
        img.data["pixels_sha256"].is_string()
            && img.data["pixels_sha256"] == cell["pixels_sha256"]
            && img.data["sha256"] == cell["sha256"]
            && img
                .text
                .contains(&format!("pixels_sha256={}", s(&cell["pixels_sha256"]))),
        format!("{} | {}", img.data["pixels_sha256"], img.text),
    );
    std::fs::copy(&a_path, &job_path).unwrap();
    let replaced = mcp.ok(
        "render",
        json!({"action": "image", "job_id": job_id, "preview_size": 64}),
    );
    record(
        &mut checks,
        "image_changed_file_reported",
        replaced.data["pixels_sha256"].is_null()
            && replaced.data.get("pixels_sha256").is_some()
            && s(&replaced.data["pixels_note"]).contains("changed after its sha256 was recorded"),
        format!("{}", replaced.data),
    );
    // Recorded and current hashes are told apart, in the data and the text.
    let (recorded, current) = (s(&cell["sha256"]), sha256_hex(&a_path));
    record(
        &mut checks,
        "image_changed_recorded_vs_current",
        replaced.data["sha256"] == cell["sha256"]
            && replaced.data["current_sha256"] == json!(current)
            && replaced.data.get("pixel_size").is_none()
            && replaced.data.get("pixel_format").is_none()
            && s(&replaced.data["pixels_note"]).contains(&format!(
                "(recorded sha256={recorded}, current sha256={current})"
            )),
        format!("{}", replaced.data),
    );
    record(
        &mut checks,
        "image_changed_text_warns",
        replaced.text.contains(&format!(
            "recorded sha256={recorded}. WARNING: the file changed"
        )) && replaced.text.contains(&format!("current sha256={current}"))
            && replaced.text.contains("has no pixels_sha256")
            && !replaced
                .text
                .contains(&format!("pixels_sha256={}", s(&cell["pixels_sha256"]))),
        replaced.text.clone(),
    );
    let st2 = mcp.ok("render", json!({"action": "status", "job_id": job_id}));
    record(
        &mut checks,
        "status_keeps_recorded_pair",
        st2.data["cells"][0]["pixels_sha256"].is_string()
            && st2.data["cells"][0]["pixels_sha256"] == cell["pixels_sha256"]
            && st2.data["cells"][0]["sha256"] == cell["sha256"],
        format!("{}", st2.data["cells"][0]),
    );

    // An EXR job is shown through a PNG preview, which is not the output.
    mcp.ok(
        "set",
        json!({"target": "scene", "values": {"render.image_settings.file_format": "OPEN_EXR"}}),
    );
    let started = mcp.ok(
        "render",
        json!({"action": "start", "output": dir.join("job.exr")}),
    );
    let exr_job = s(&started.data["job_id"]);
    let exr_st = wait_for_job(&mut mcp, &exr_job);
    let exr_img = mcp.ok(
        "render",
        json!({"action": "image", "job_id": exr_job, "preview_size": 64}),
    );
    record(
        &mut checks,
        "engine_exr_job_previewed",
        exr_st["state"] == "succeeded" && exr_img.images == 1 && exr_img.data["sha256"].is_string(),
        format!("{} {}", exr_st["state"], exr_img.data),
    );
    record(
        &mut checks,
        "exr_job_not_hashed",
        exr_st["cells"][0]["pixels_sha256"].is_null()
            && s(&exr_st["cells"][0]["pixels_note"]).contains("not a PNG")
            && exr_img.data["pixels_sha256"].is_null()
            && exr_img.data.get("pixels_sha256").is_some()
            && s(&exr_img.data["pixels_note"]).contains("converted from"),
        format!("{} | {}", exr_st["cells"][0], exr_img.data),
    );
    mcp.ok(
        "set",
        json!({"target": "scene", "values": {"render.image_settings.file_format": "PNG"}}),
    );

    // post: two inputs with the same pixels give outputs with the same pixels.
    let post = mcp.ok(
        "render",
        json!({"action": "post", "files": [a_path, b_path], "effects": {"vignette": 0.3}, "file_format": "png"}),
    );
    let outs: Vec<Value> = post.data["files"]
        .as_array()
        .map(|f| f.iter().map(|r| r["outputs"][0].clone()).collect())
        .unwrap_or_default();
    let post_ok = outs.len() == 2
        && outs.iter().all(|o| {
            o["pixels_sha256"].as_str().is_some_and(|p| p.len() == 64)
                && s(&o["sha256"]) == sha256_hex(std::path::Path::new(&s(&o["path"])))
        })
        && outs[0]["pixels_sha256"] == outs[1]["pixels_sha256"]
        && outs[0]["pixels_sha256"] != a["pixels_sha256"]
        && post
            .text
            .contains(&format!("pixels_sha256={}", s(&outs[0]["pixels_sha256"])));
    let post_decoded = outs.len() == 2
        && decoded(std::path::Path::new(&s(&outs[0]["path"])))
            == decoded(std::path::Path::new(&s(&outs[1]["path"])));
    record(
        &mut checks,
        "engine_post_same_decoded_pixels",
        post_decoded,
        format!("{}", post_decoded),
    );
    record(
        &mut checks,
        "post_pixels",
        post_ok,
        format!("{outs:?} | {}", post.text),
    );

    mcp.ok("session", json!({"action": "close"}));
    let failed: Vec<Value> = checks
        .iter()
        .filter(|c| !c.1)
        .map(|c| json!({"check": c.0, "detail": c.2}))
        .collect();
    let passed: Vec<&str> = checks
        .iter()
        .filter(|c| c.1)
        .map(|c| c.0.as_str())
        .collect();
    println!(
        "PIXEL_CHECKS {}",
        json!({"total": checks.len(), "passed": passed, "failed": failed})
    );
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(failed.is_empty(), "failed checks: {failed:#?}");
}

/// Atomic save_as and save_copy keep the replaced file and its backups as
/// Save Versions says, and a backup never holds the version being saved.
#[test]
#[ignore = "needs Blender installed"]
fn atomic_saves_keep_the_previous_versions() {
    use std::path::Path;

    let mut mcp = Mcp::start();
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    let stamp = std::time::SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("bmcp_e2e_backups_{}_{stamp}", std::process::id()));

    fn versions(mcp: &mut Mcp, n: u32) {
        let code =
            format!("C.preferences.filepaths.save_version = {n}\nC.preferences.is_dirty = False");
        mcp.ok("exec", json!({"code": code}));
    }
    fn prefs(mcp: &mut Mcp) -> String {
        let code = "(C.preferences.filepaths.save_version, C.preferences.is_dirty)";
        mcp.ok("exec", json!({"code": code, "read_only": true}))
            .text
    }
    /// Saves the scene under a new name, so that every version differs.
    fn save(mcp: &mut Mcp, take: u32, action: &str, path: &Path) -> Outcome {
        mcp.ok(
            "exec",
            json!({"code": format!("C.scene.name = 'Take_{take}'")}),
        );
        mcp.call(
            "file",
            json!({"action": action, "path": path.to_str().unwrap(), "atomic": true}),
        )
    }
    /// Every entry of the folder with its bytes (none for a folder).
    fn files(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let bytes = std::fs::read(e.path()).unwrap_or_default();
                (e.file_name().to_string_lossy().into_owned(), bytes)
            })
            .collect()
    }
    fn names(dir: &Path) -> Vec<String> {
        files(dir).into_keys().collect()
    }

    let dir_of = |action: &str| dir.join(action);
    for action in ["save_as", "save_copy"] {
        let dir = dir_of(action);
        let work = dir.join("work.blend");
        let read = |n: &str| std::fs::read(dir.join(n)).unwrap();
        versions(&mut mcp, 3);
        let preferences = prefs(&mut mcp);

        // The first save has no previous version, so no backup.
        let first = save(&mut mcp, 1, action, &work);
        assert!(!first.error, "{}", first.text);
        assert_eq!(names(&dir), ["work.blend"], "{}", first.text);

        let mut takes = vec![read("work.blend")];
        for take in 2..=5 {
            let out = save(&mut mcp, take, action, &work);
            assert!(!out.error, "{}", out.text);
            takes.push(read("work.blend"));
        }
        let all = ["work.blend", "work.blend1", "work.blend2", "work.blend3"];
        assert_eq!(names(&dir), all, "{action}");
        assert!(takes[4] != takes[3], "{action}");
        assert!(read("work.blend1") == takes[3], "{action}: .blend1");
        assert!(read("work.blend2") == takes[2], "{action}: .blend2");
        assert!(read("work.blend3") == takes[1], "{action}: .blend3");
        assert_eq!(prefs(&mut mcp), preferences, "{action}");

        // Another program holds a backup, then the file itself: the save
        // fails and the file and every backup stay as they were.
        #[cfg(windows)]
        for held in ["work.blend1", "work.blend"] {
            use std::os::windows::fs::OpenOptionsExt;
            let before = files(&dir);
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1) // FILE_SHARE_READ only: no rename over or away.
                .open(dir.join(held))
                .unwrap();
            let out = save(&mut mcp, 6, action, &work);
            drop(lock);
            assert!(out.error, "{action}, {held}: {}", out.text);
            assert!(out.text.ends_with("; nothing was saved"), "{}", out.text);
            assert!(files(&dir) == before, "{action}, {held}: {}", out.text);
        }

        // With backups off, the older ones stay where they are.
        versions(&mut mcp, 0);
        let before = files(&dir);
        let out = save(&mut mcp, 7, action, &work);
        assert!(!out.error, "{}", out.text);
        assert_eq!(names(&dir), all, "{action}");
        for name in &all[1..] {
            assert!(read(name) == before[*name], "{action}: {name}");
        }
    }

    // The file is saved but Blender cannot make it the working file (its own
    // temporary name is taken): the previous version is still the backup.
    let dir = dir_of("save_as");
    let work = dir.join("work.blend");
    versions(&mut mcp, 1);
    let preferences = prefs(&mut mcp);
    let previous = std::fs::read(&work).unwrap();
    std::fs::create_dir(dir.join("work.blend@")).unwrap();
    let out = save(&mut mcp, 8, "save_as", &work);
    assert!(out.error, "{}", out.text);
    assert!(std::fs::read(&work).unwrap() != previous, "{}", out.text);
    assert!(
        std::fs::read(dir.join("work.blend1")).unwrap() == previous,
        "{}",
        out.text
    );
    assert_eq!(prefs(&mut mcp), preferences);

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

/// The color primvars a .usda file declares, per mesh prim path in file
/// order, read from its text.
fn usda_meshes(path: &std::path::Path) -> Vec<(String, Vec<String>)> {
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    let mut parents: Vec<(usize, String)> = Vec::new();
    let mut in_mesh = false;
    for line in std::fs::read_to_string(path).unwrap().lines() {
        let indent = line.len() - line.trim_start().len();
        let line = line.trim();
        if let Some(def) = line.strip_prefix("def ") {
            parents.retain(|(at, _)| *at < indent);
            parents.push((indent, def.split('"').nth(1).unwrap().to_string()));
            in_mesh = def.starts_with("Mesh ");
            if in_mesh {
                let path = parents.iter().map(|(_, name)| format!("/{name}"));
                found.push((path.collect(), Vec::new()));
            }
        } else if in_mesh
            && line.starts_with("color")
            && let Some((_, rest)) = line.split_once(" primvars:")
        {
            let name = rest.split(" =").next().unwrap();
            let name = name.trim_end_matches(".timeSamples").to_string();
            let names = &mut found.last_mut().unwrap().1;
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    found
}

fn usda_colors(path: &std::path::Path) -> std::collections::BTreeMap<String, Vec<String>> {
    let meshes = usda_meshes(path);
    let count = meshes.len();
    let found: std::collections::BTreeMap<_, _> = meshes.into_iter().collect();
    assert_eq!(found.len(), count, "prim paths are unique");
    found
}

fn usda_prims(path: &std::path::Path) -> Vec<String> {
    usda_meshes(path)
        .into_iter()
        .map(|(prim, _)| prim)
        .collect()
}

/// The report's row of one object.
fn usd_row(out: &Outcome, object: &str) -> Value {
    let rows = out.data["usd_colors"]["meshes"].as_array().unwrap();
    let row = rows.iter().find(|m| m["object"] == object);
    row.unwrap_or_else(|| panic!("no {object}: {rows:?}"))
        .clone()
}

/// The same table from an export reply: prim path to its color primvars.
fn reported_colors(out: &Outcome) -> std::collections::BTreeMap<String, Vec<String>> {
    let rows = out.data["usd_colors"]["meshes"].as_array();
    rows.unwrap_or_else(|| panic!("no usd_colors.meshes: {}", out.data))
        .iter()
        .map(|m| {
            let prim = m["prim"].as_str().unwrap();
            let names = m["colors"].as_array().unwrap().iter();
            let names = names.map(|c| c["primvar"].as_str().unwrap().to_string());
            (prim.to_string(), names.collect())
        })
        .collect()
}

/// Starts Blender with an empty scene and mesh(name, [(attribute, type,
/// domain)]) for the exec calls that follow.
fn usd_color_session(tag: &str) -> (Mcp, std::path::PathBuf) {
    usd_color_session_env(tag, &[])
}

fn usd_color_session_env(tag: &str, env: &[(&str, &str)]) -> (Mcp, std::path::PathBuf) {
    let mut mcp = Mcp::start_env(&["--exec", "full"], env);
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    mcp.ok(
        "exec",
        json!({"code": r#"
import builtins
def wipe():
    for o in list(D.objects):
        D.objects.remove(o)
    for me in list(D.meshes):
        D.meshes.remove(me)
def mesh(name, attrs):
    me = D.meshes.new(name)
    me.from_pydata([(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)], [], [(0, 1, 2, 3)])
    for n, kind, domain in attrs:
        a = me.attributes.new(n, kind, domain)
        if kind.endswith("COLOR"):
            for v in a.data:
                v.color = (1.0, 0.0, 0.5, 1.0)
    o = D.objects.new(name, me)
    C.scene.collection.objects.link(o)
    return o
builtins.wipe, builtins.mesh = wipe, mesh
wipe()
"#}),
    );
    let dir = std::env::temp_dir().join(format!("bmcp_usd_{tag}_{}", std::process::id()));
    (mcp, dir)
}

fn usd_warnings(out: &Outcome) -> Vec<String> {
    let list = out.data["warnings"].as_array().cloned().unwrap_or_default();
    let list: Vec<String> = list
        .iter()
        .map(|w| w.as_str().unwrap().to_string())
        .collect();
    // Every warning is in the text too, and no other one is.
    for w in &list {
        assert!(out.text.contains(&format!("Warning: {w}")), "{}", out.text);
    }
    assert_eq!(
        out.text.matches("Warning: ").count(),
        list.len(),
        "{}",
        out.text
    );
    list
}

/// Blender writes a color attribute under its own name; only one called
/// displayColor becomes the displayColor primvar, active or not.
#[test]
#[ignore = "needs Blender installed"]
fn usd_export_reports_written_colors_and_warns_without_display_color() {
    let (mut mcp, dir) = usd_color_session("written");
    mcp.ok(
        "exec",
        json!({"code": r#"
two = mesh("Two", [("Tint", "BYTE_COLOR", "CORNER"), ("Mask", "FLOAT_COLOR", "POINT")])
two.data.color_attributes.active_color_name = "Tint"
two.data.color_attributes.render_color_index = two.data.color_attributes.find("Mask")
both = mesh("Both", [("displayColor", "FLOAT_COLOR", "POINT"), ("Tint", "FLOAT_COLOR", "POINT")])
both.data.color_attributes.active_color_name = "Tint"
mesh("Case", [("DisplayColor", "FLOAT_COLOR", "POINT")])
mesh("Good", [("displayColor", "BYTE_COLOR", "CORNER"), ("displayOpacity", "FLOAT", "CORNER")])
mesh("Plain", [("weight", "FLOAT", "POINT"), ("flow", "FLOAT_VECTOR", "POINT")])
words = D.curves.new("Words", "FONT")
words.body = "x"
C.scene.collection.objects.link(D.objects.new("Words", words))
hidden = mesh("Hidden", [("Tint", "FLOAT_COLOR", "POINT")])
hidden.hide_render = True
"#}),
    );
    let export = |mcp: &mut Mcp, name: &str, extra: Value| {
        let path = dir.join(name);
        let mut args = json!({"action": "export", "path": path});
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        (mcp.ok("file", args), path)
    };

    // The whole scene: what the reply lists is what the file declares.
    let (out, path) = export(&mut mcp, "all.usda", json!({}));
    let mut file = usda_colors(&path);
    assert_eq!(
        serde_json::to_value(&file).unwrap(),
        json!({"/root/Two/Two": ["Mask", "Tint"], "/root/Both/Both": ["displayColor", "Tint"],
               "/root/Case/Case": ["DisplayColor"], "/root/Good/Good": ["displayColor"],
               "/root/Plain/Plain": [], "/root/Words/Words": []}),
        "the exporter's own naming"
    );
    let colors = &out.data["usd_colors"];
    assert_eq!(colors["source"], "file", "{colors}");
    assert_eq!(colors["mesh_count"], 6, "{colors}");
    assert_eq!(colors["with_colors"], 4, "{colors}");
    assert_eq!(colors["without_display_color"], 2, "{colors}");
    file.retain(|_, names| !names.is_empty());
    assert_eq!(reported_colors(&out), file);
    let row = |object: &str| usd_row(&out, object);
    assert_eq!(
        row("Two"),
        json!({"prim": "/root/Two/Two", "object": "Two", "mesh": "Two",
               "colors": [{"primvar": "Mask", "type": "color4f[]", "interpolation": "vertex"},
                          {"primvar": "Tint", "type": "color4f[]", "interpolation": "faceVarying"}],
               "color_count": 2, "display_color": false, "display_opacity": false,
               "dropped": [], "dropped_count": 0, "unmatched": [], "unmatched_count": 0})
    );
    assert_eq!(row("Good")["display_color"], true);
    assert_eq!(row("Good")["display_opacity"], true);
    assert_eq!(row("Good")["colors"][0]["type"], "color3f[]");
    assert_eq!(row("Both")["display_color"], true);
    let warnings = usd_warnings(&out);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let w = &warnings[0];
    assert!(
        w.contains("2 mesh(es) have vertex colors but no displayColor")
            && w.contains("Two (Mask, Tint)")
            && w.contains("Case (DisplayColor)"),
        "{w}"
    );
    for quiet in ["Both", "Good", "Plain", "Hidden"] {
        assert!(!w.contains(quiet), "{quiet}: {w}");
    }
    assert!(
        out.text
            .contains("Good: displayColor (color3f[], faceVarying)"),
        "{}",
        out.text
    );

    // Only the exported objects count.
    let (out, path) = export(&mut mcp, "good.usda", json!({"objects": ["Good", "Both"]}));
    assert_eq!(reported_colors(&out), usda_colors(&path));
    assert_eq!(reported_colors(&out).len(), 2);
    assert!(usd_warnings(&out).is_empty());
    mcp.ok(
        "exec",
        json!({"code": "for o in D.objects:\n    o.select_set(o.name == 'Case')"}),
    );
    let (out, path) = export(&mut mcp, "selected.usda", json!({"selected": true}));
    assert_eq!(reported_colors(&out), usda_colors(&path));
    assert!(usd_warnings(&out)[0].contains("1 mesh(es)"), "{}", out.text);

    // No colors, or no meshes at all: nothing to say.
    let (out, _) = export(&mut mcp, "plain.usda", json!({"objects": ["Plain"]}));
    assert!(usd_warnings(&out).is_empty());
    assert!(!out.text.contains("ertex color"), "{}", out.text);
    assert_eq!(out.data["usd_colors"]["mesh_count"], 1);
    assert_eq!(out.data["usd_colors"]["meshes"], json!([]));
    let (out, _) = export(
        &mut mcp,
        "none.usda",
        json!({"options": {"export_meshes": false}}),
    );
    assert!(usd_warnings(&out).is_empty());
    assert_eq!(out.data["usd_colors"]["mesh_count"], 0);

    // The report follows the file, whatever export_mesh_colors did to it.
    let (out, path) = export(
        &mut mcp,
        "off.usda",
        json!({"objects": ["Two", "Good"], "options": {"export_mesh_colors": false}}),
    );
    let mut file = usda_colors(&path);
    file.retain(|_, names| !names.is_empty());
    let mut reported = reported_colors(&out);
    reported.retain(|_, names| !names.is_empty());
    assert_eq!(reported, file);

    // The option asks for the colors to go: none of them counts as dropped.
    assert_eq!(out.data["usd_colors"]["not_compared"], 2);

    // Other formats have no such report.
    let (out, _) = export(&mut mcp, "two.glb", json!({"objects": ["Two"]}));
    assert!(out.data.get("usd_colors").is_none(), "{}", out.data);
    assert!(usd_warnings(&out).is_empty());

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Color attributes the exporter leaves out are named. What cannot be told
/// for sure is not: names USD may change, meshes with modifiers, meshes the
/// scene has no single match for.
#[test]
#[ignore = "needs Blender installed"]
fn usd_export_names_the_colors_blender_leaves_out() {
    let (mut mcp, dir) = usd_color_session("dropped");
    mcp.ok(
        "exec",
        json!({"code": r#"
import builtins
C1, TINT = ("displayColor", "FLOAT_COLOR", "POINT"), ("Tint", "FLOAT_COLOR", "POINT")
def tree(name):
    g = D.node_groups.new(name, "GeometryNodeTree")
    for way in ("INPUT", "OUTPUT"):
        g.interface.new_socket("Geometry", in_out=way, socket_type="NodeSocketGeometry")
    return g, g.nodes.new("NodeGroupInput"), g.nodes.new("NodeGroupOutput")
def remover(o):
    g, i, e = tree("Remove")
    r = g.nodes.new("GeometryNodeRemoveAttribute")
    r.inputs["Name"].default_value = "Tint"
    g.links.new(i.outputs[0], r.inputs[0])
    g.links.new(r.outputs[0], e.inputs[0])
    m = o.modifiers.new("Remove", "NODES")
    m.node_group = g
    return m
builtins.C1, builtins.TINT, builtins.tree, builtins.remover = C1, TINT, tree, remover
mesh("Speed", [C1, ("velocity", "FLOAT_COLOR", "POINT")])
mesh("Rim", [("Edges", "FLOAT_COLOR", "EDGE")])
mesh("Opacity", [C1, ("displayOpacity", "FLOAT_COLOR", "POINT")])
mesh("Unseen", [C1, ("velocity", "BYTE_COLOR", "POINT")]).hide_viewport = True
mesh("Under", [C1, TINT, ("_Tint", "FLOAT_COLOR", "EDGE")])
mesh("Colon", [C1, ("a:b", "FLOAT_COLOR", "POINT"), ("a_b", "FLOAT_COLOR", "EDGE")])
mesh("Vector", [("displayColor", "FLOAT_VECTOR", "POINT"), ("_displayColor", "FLOAT_COLOR", "EDGE")])
mesh("Clash", [C1, ("a b", "FLOAT_COLOR", "POINT"), ("a_b", "FLOAT_COLOR", "CORNER")])
mesh("Internal", [C1, (".inner", "FLOAT_COLOR", "POINT")])
mesh("Renamed", [C1, ("My Tint.001", "FLOAT_COLOR", "POINT"), ("1st", "FLOAT_COLOR", "POINT"), ("Gr\u00fcn", "FLOAT_COLOR", "FACE")])
mesh("Unsure", [("\u9752", "FLOAT_COLOR", "EDGE")])
remover(mesh("Removed", [C1, TINT]))
"#}),
    );
    let path = dir.join("dropped.usda");
    let out = mcp.ok("file", json!({"action": "export", "path": path}));
    let file = usda_colors(&path);
    // The exporter's own behavior the report describes.
    for (mesh, colors) in [
        ("Speed", json!(["displayColor"])),
        ("Rim", json!([])),
        ("Opacity", json!(["displayColor"])),
        ("Unseen", json!(["displayColor"])),
        ("Under", json!(["Tint", "displayColor"])),
        ("Colon", json!(["a:b", "displayColor"])),
        ("Vector", json!(["displayColor"])),
        ("Clash", json!(["a_b", "displayColor"])),
        ("Internal", json!(["displayColor"])),
        ("Unsure", json!([])),
        ("Removed", json!(["displayColor"])),
    ] {
        let mut names = file[&format!("/root/{mesh}/{mesh}")].clone();
        names.sort();
        let mut colors: Vec<String> = serde_json::from_value(colors).unwrap();
        colors.sort();
        assert_eq!(names, colors, "{mesh}");
    }
    assert_eq!(file["/root/Renamed/Renamed"].len(), 4, "{file:?}");

    for (object, dropped, unmatched) in [
        ("Speed", json!(["velocity"]), json!([])),
        ("Rim", json!(["Edges"]), json!([])),
        ("Opacity", json!(["displayOpacity"]), json!([])),
        ("Unseen", json!(["velocity"]), json!([])),
        ("Under", json!(["_Tint"]), json!([])),
        ("Colon", json!(["a_b"]), json!([])),
        ("Vector", json!(["_displayColor"]), json!([])),
        ("Clash", json!([]), json!(["a b"])),
        ("Internal", json!([]), json!([])),
        ("Renamed", json!([]), json!(["My Tint.001", "1st"])),
        ("Unsure", json!([]), json!(["\u{9752}"])),
        ("Removed", Value::Null, Value::Null),
    ] {
        let row = usd_row(&out, object);
        assert_eq!(row["dropped"], dropped, "{row}");
        assert_eq!(row["unmatched"], unmatched, "{row}");
        let count = |v: &Value| v.as_array().map(|l| json!(l.len())).unwrap_or_default();
        assert_eq!(row["dropped_count"], count(&dropped), "{row}");
        assert_eq!(row["unmatched_count"], count(&unmatched), "{row}");
    }
    let colors = &out.data["usd_colors"];
    assert_eq!(
        (&colors["with_dropped"], &colors["not_compared"]),
        (&json!(7), &json!(1))
    );
    let warnings = usd_warnings(&out);
    let w = warnings
        .iter()
        .find(|w| w.contains("not in the file"))
        .unwrap();
    assert!(w.starts_with("7 mesh(es) have color attributes that are not in the file: "));
    for part in [
        "Speed (velocity)",
        "Rim (Edges)",
        "Opacity (displayOpacity)",
        "Unseen (velocity)",
        "Under (_Tint)",
        "Colon (a_b)",
        "Vector (_displayColor)",
    ] {
        assert!(w.contains(part), "{part}: {w}");
    }
    for quiet in ["Clash", "Internal", "Renamed", "Unsure", "Removed"] {
        assert!(!w.contains(quiet), "{quiet}: {w}");
    }
    assert!(
        out.text.contains("1 mesh(es) could not be compared"),
        "{}",
        out.text
    );

    // The meshes at hand are not always the exported ones: a modifier may
    // depend on the frame, or on another object that differs in renders.
    let library = dir.join("library.blend");
    mcp.ok(
        "exec",
        json!({"code": format!("path = {:?}\n{}", library.to_str().unwrap(), r#"
wipe()
D.libraries.write(path, {mesh("Twin", [C1, ("velocity", "FLOAT_COLOR", "POINT")])})
wipe()
mesh("Twin", [C1])
with D.libraries.load(path, link=True) as (have, get):
    get.objects = ["Twin"]
C.scene.collection.objects.link(get.objects[0])
leaf = mesh("Leaf", [C1, TINT])
remover(leaf).show_viewport = False
g, i, e = tree("Copy")
info = g.nodes.new("GeometryNodeObjectInfo")
info.inputs["Object"].default_value = leaf
g.links.new(info.outputs["Geometry"], e.inputs[0])
mesh("Copy", []).modifiers.new("Copy", "NODES").node_group = g

keyed = mesh("Keyed", [C1, TINT])
m = remover(keyed)
for frame, on in ((1, True), (3, True), (4, False)):
    for k in ("show_viewport", "show_render"):
        setattr(m, k, on)
        keyed.keyframe_insert(f'modifiers["Remove"].{k}', frame=frame)

g, i, e = tree("Pulse")
store = g.nodes.new("GeometryNodeStoreNamedAttribute")
store.data_type = "FLOAT_COLOR"
store.inputs["Name"].default_value = "Pulse"
part = g.nodes.new("ShaderNodeMath")
part.operation = "DIVIDE"
part.inputs[1].default_value = 10
color = g.nodes.new("FunctionNodeCombineColor")
g.links.new(g.nodes.new("GeometryNodeInputSceneTime").outputs["Frame"], part.inputs[0])
g.links.new(part.outputs[0], color.inputs[0])
g.links.new(color.outputs[0], next(s for s in store.inputs if s.name == "Value" and s.enabled))
g.links.new(i.outputs[0], store.inputs[0])
g.links.new(store.outputs[0], e.inputs[0])
mesh("Pulsing", []).modifiers.new("Pulse", "NODES").node_group = g

mesh("Still", [C1, ("velocity", "FLOAT_COLOR", "POINT")])
C.scene.frame_start, C.scene.frame_end = 1, 3
C.scene.frame_set(10)
"#)}),
    );
    let path = dir.join("animated.usda");
    let out = mcp.ok(
        "file",
        json!({"action": "export", "path": path, "options": {"export_animation": true}}),
    );
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("primvars:Pulse.timeSamples")
    );
    let file = usda_colors(&path);
    assert_eq!(reported_colors(&out), file);
    assert_eq!(file["/root/Pulsing/Pulsing"], ["Pulse"]);
    for object in ["Copy", "Keyed"] {
        let row = usd_row(&out, object);
        assert_eq!(
            file[row["prim"].as_str().unwrap()],
            ["displayColor"],
            "{row}"
        );
        assert_eq!(row["dropped"], Value::Null, "{row}");
    }
    let rows = out.data["usd_colors"]["meshes"].as_array().unwrap();
    let twins: Vec<_> = rows.iter().filter(|m| m["object"] == "Twin").collect();
    assert_eq!(twins.len(), 2, "{rows:?}");
    assert!(twins.iter().all(|m| m["dropped"].is_null()), "{twins:?}");
    assert_eq!(out.data["usd_colors"]["not_compared"], 6);
    let warnings = usd_warnings(&out);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains(": Pulsing (Pulse). "), "{warnings:?}");
    assert!(
        warnings[1].starts_with(
            "1 mesh(es) have color attributes that are not in the file: Still (velocity). "
        ),
        "{warnings:?}"
    );

    // Blender's names may be missing from the file, or sit on the mesh
    // prim itself.
    for (option, object, dropped) in [
        (
            json!({"author_blender_name": false}),
            Value::Null,
            Value::Null,
        ),
        (
            json!({"export_custom_properties": false}),
            Value::Null,
            Value::Null,
        ),
        (
            json!({"merge_parent_xform": true}),
            json!("Still"),
            json!(["velocity"]),
        ),
    ] {
        let out = mcp.ok(
            "file",
            json!({"action": "export", "path": dir.join("names.usda"), "objects": ["Still"],
                   "options": option}),
        );
        let row = &out.data["usd_colors"]["meshes"][0];
        assert_eq!(
            (&row["object"], &row["dropped"]),
            (&object, &dropped),
            "{option}: {row}"
        );
        assert_eq!(
            usd_warnings(&out).len(),
            usize::from(!dropped.is_null()),
            "{option}: {}",
            out.text
        );
    }

    // Instances: each prim is counted, the object is named once.
    mcp.ok(
        "exec",
        json!({"code": r#"
wipe()
src = mesh("Leaf", [TINT, ("velocity", "FLOAT_COLOR", "POINT")])
lib = D.collections.new("Lib")
C.scene.collection.objects.unlink(src)
lib.objects.link(src)
for n in ("TreeA", "TreeB"):
    e = D.objects.new(n, None)
    e.instance_type, e.instance_collection = "COLLECTION", lib
    C.scene.collection.objects.link(e)
"#}),
    );
    let out = mcp.ok(
        "file",
        json!({"action": "export", "path": dir.join("instances.usdc"),
               "options": {"use_instancing": true}}),
    );
    assert_eq!(out.data["usd_colors"]["mesh_count"], 2, "{}", out.data);
    let warnings = usd_warnings(&out);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].starts_with("2 mesh(es)"), "{warnings:?}");
    assert_eq!(warnings[0].matches("Leaf (Tint)").count(), 1);
    assert_eq!(warnings[1].matches("Leaf (velocity)").count(), 1);

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The report on binary files agrees with a re-import, leaves the file and
/// the scene alone, and makes no claim when the file could not be read back.
#[test]
#[ignore = "needs Blender installed"]
fn usd_export_color_report_reads_binary_files_and_does_not_guess() {
    let (mut mcp, dir) = usd_color_session("binary");
    let exec = |mcp: &mut Mcp, code: &str| {
        let out = mcp.ok("exec", json!({"code": code}));
        out.text.trim().to_string()
    };
    let build = r#"
wipe()
mesh("Two", [("Tint", "BYTE_COLOR", "CORNER"), ("Mask", "FLOAT_COLOR", "POINT")])
mesh("Good", [("displayColor", "FLOAT_COLOR", "POINT")])
mesh("Plain", [])
D.objects["Good"].select_set(True)
C.view_layer.objects.active = D.objects["Two"]
"#;
    let state = "print([(o.name, o.select_get(), o.data.name, [a.name for a in o.data.attributes]) for o in D.objects], C.view_layer.objects.active.name, len(D.meshes), len(D.collections), C.scene.frame_current)";
    let mut expected = std::collections::BTreeMap::new();
    expected.insert(
        "/root/Good/Good".to_string(),
        vec!["displayColor".to_string()],
    );
    expected.insert(
        "/root/Two/Two".to_string(),
        vec!["Mask".into(), "Tint".into()],
    );
    for ext in ["usdc", "usd", "usdz"] {
        exec(&mut mcp, build);
        let before = exec(&mut mcp, state);
        let path = dir.join(format!("scene.{ext}"));
        let out = mcp.ok(
            "file",
            json!({"action": "export", "path": path, "verify_reimport": true}),
        );
        assert_eq!(out.data["usd_colors"]["source"], "file", "{}", out.data);
        assert_eq!(reported_colors(&out), expected, "{ext}");
        assert_eq!(usd_warnings(&out).len(), 1, "{ext}: {}", out.text);
        assert_eq!(out.data["verify"]["parity"], true, "{}", out.text);
        assert_eq!(exec(&mut mcp, state), before, "{ext}: the scene changed");
        let sha = exec(
            &mut mcp,
            &format!(
                "import hashlib\nprint(hashlib.sha256(open({:?}, 'rb').read()).hexdigest())",
                path.to_str().unwrap()
            ),
        );
        assert!(
            sha.contains(out.data["sha256"].as_str().unwrap()),
            "{ext}: the file changed"
        );
        // Blender's own importer finds the same attributes.
        exec(&mut mcp, "wipe()");
        mcp.ok("file", json!({"action": "import", "path": path}));
        let back = exec(
            &mut mcp,
            "print(sorted((o.name.split('.')[0], sorted(a.name for a in o.data.color_attributes)) for o in D.objects if o.type == 'MESH'))",
        );
        assert!(
            back.contains("[('Good', ['displayColor']), ('Plain', []), ('Two', ['Mask', 'Tint'])]"),
            "{ext}: {back}"
        );
    }

    // A second export to the same path is read again, not remembered.
    exec(
        &mut mcp,
        "wipe()\nmesh('Next', [('Other', 'FLOAT_COLOR', 'POINT')])",
    );
    let path = dir.join("scene.usdc");
    let out = mcp.ok("file", json!({"action": "export", "path": path}));
    assert_eq!(
        json!(reported_colors(&out)),
        json!({"/root/Next/Next": ["Other"]})
    );

    // Long lists are cut, and say so.
    exec(
        &mut mcp,
        "wipe()\nfor i in range(103):\n    mesh(f'M{i:03}', [('Tint', 'FLOAT_COLOR', 'POINT')])",
    );
    let out = mcp.ok("file", json!({"action": "export", "path": path}));
    let colors = &out.data["usd_colors"];
    assert_eq!(colors["meshes"].as_array().unwrap().len(), 100);
    assert_eq!(
        (
            &colors["with_colors"],
            &colors["meshes_listed"],
            &colors["meshes_to_list"]
        ),
        (&json!(103), &json!(100), &json!(103))
    );
    let warning = &usd_warnings(&out)[0];
    assert!(warning.starts_with("103 mesh(es)"), "{warning}");
    assert_eq!(warning.matches("(Tint)").count(), 8, "{warning}");
    assert!(warning.contains(", 95 more."), "{warning}");

    // Without USD's Python module the export still works, and the scene's
    // colors are not passed off as the file's.
    exec(&mut mcp, build);
    exec(&mut mcp, "import sys\nsys.modules['pxr'] = None");
    std::fs::remove_file(&path).unwrap();
    let out = mcp.ok("file", json!({"action": "export", "path": path}));
    assert!(path.is_file());
    let colors = out.data["usd_colors"].as_object().unwrap();
    assert_eq!(colors["source"], "unchecked", "{colors:?}");
    assert_eq!(colors.len(), 2, "a source and a reason: {colors:?}");
    let reason = colors["reason"].as_str().unwrap();
    assert!(reason.contains("pxr"), "{reason}");
    assert!(
        out.text
            .contains(&format!("Vertex colors were not checked: {reason}")),
        "{}",
        out.text
    );
    assert!(usd_warnings(&out).is_empty());
    assert!(!out.text.contains("Two") && !out.text.contains("Tint"));

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Many colors, long names and many meshes: the reply stays small, says how
/// much it left out, and lists the meshes with problems first.
#[test]
#[ignore = "needs Blender installed"]
fn usd_export_color_report_is_bounded_and_lists_problems_first() {
    let (mut mcp, dir) = usd_color_session("bounds");
    let path = dir.join("bounds.usda");
    let export = |mcp: &mut Mcp, build: &str| {
        mcp.ok("exec", json!({"code": format!("wipe()\n{build}")}));
        let out = mcp.ok("file", json!({"action": "export", "path": path}));
        let colors = &out.data["usd_colors"];
        assert!(colors.to_string().len() <= 160_000, "{colors}");
        assert!(out.text.len() <= 16_000, "{} bytes of text", out.text.len());
        assert_eq!(
            colors["meshes_listed"],
            colors["meshes"].as_array().unwrap().len()
        );
        out
    };
    let many = |domain: &str| {
        format!(
            "mesh('Many', [(f'Color_{{i:03}}', 'FLOAT_COLOR', '{domain}') for i in range(502)])"
        )
    };
    for (domain, listed, count) in [
        ("POINT", "colors", "color_count"),
        ("EDGE", "dropped", "dropped_count"),
    ] {
        let out = export(&mut mcp, &many(domain));
        let row = usd_row(&out, "Many");
        assert_eq!(row[listed].as_array().unwrap().len(), 16, "{row}");
        assert_eq!(row[count], 502, "{row}");
        let warning = &usd_warnings(&out)[0];
        assert_eq!(warning.matches("Color_").count(), 16, "{warning}");
        assert!(warning.contains(", 486 more)"), "{warning}");
    }
    let out = export(
        &mut mcp,
        "mesh('Many', [(f'Color {i:03}', 'FLOAT_COLOR', 'EDGE') for i in range(502)])",
    );
    let row = usd_row(&out, "Many");
    assert_eq!(row["unmatched"].as_array().unwrap().len(), 16, "{row}");
    assert_eq!(row["unmatched_count"], 502, "{row}");

    // Long names use up the room before the number of meshes does.
    let out = export(
        &mut mcp,
        "for k in range(60):\n    mesh(f'L{k:02}', [(c * 1500, 'FLOAT_COLOR', 'POINT') for c in 'abc'])",
    );
    let colors = &out.data["usd_colors"];
    assert_eq!(
        (&colors["with_colors"], &colors["meshes_to_list"]),
        (&json!(60), &json!(60))
    );
    let listed = colors["meshes_listed"].as_u64().unwrap();
    assert!((10..60).contains(&listed), "{listed} listed");
    assert!(usd_warnings(&out)[0].contains("60 more"), "{}", out.text);

    // Each list of names takes 4,000 bytes at most, with its separators and
    // the count of what was left out; and it names as many meshes as fit.
    let lists = |out: &Outcome| {
        let between = |from: &str, to: &str| {
            let (_, rest) = out.text.split_once(from).unwrap();
            rest.split_once(to).unwrap().0.to_string()
        };
        [
            between("Vertex colors in the file: ", ".\nWarning: "),
            between("but no displayColor: ", ". Readers that take"),
        ]
    };
    for (letter, repeat, meshes, named) in [
        // "M0 (aaa...)" is 500 bytes: eight are 4,000, plus separators.
        ("a", 495, 8, 7),
        ("a", 495, 9, 7),
        // Eight of 498 and seven separators are 3,998.
        ("a", 493, 8, 8),
        // The ninth mesh's ", 1 more" no longer fits next to them.
        ("a", 493, 9, 7),
        ("\u{e9}", 470, 8, 4),
        ("\u{8272}", 470, 8, 2),
        ("\u{8272}", 3600, 1, 0),
        ("\u{8272}", 3, 8, 8),
    ] {
        let out = export(
            &mut mcp,
            &format!(
                "for i in range({meshes}):\n    mesh(f'M{{i}}', [('{letter}' * {repeat}, 'FLOAT_COLOR', 'POINT')])"
            ),
        );
        let [note, missing] = lists(&out);
        let case = format!("{letter} x {repeat}, {meshes} meshes");
        for list in [&note, &missing] {
            assert!(list.len() <= 4000, "{case}: {} bytes", list.len());
        }
        assert_eq!(missing.matches('M').count(), named, "{case}");
        let left_out = format!("{} more", meshes - named);
        assert_eq!(missing.ends_with(&left_out), named < meshes, "{case}");
    }

    // Clean meshes do not push the others out of the list.
    let out = export(
        &mut mcp,
        r#"
for i in range(300):
    mesh(f"A{i:03}", [("displayColor", "FLOAT_COLOR", "POINT")])
    if i % 30 == 15:
        mesh(f"Missing{i:03}", [("Tint", "FLOAT_COLOR", "POINT")])
        mesh(f"Dropped{i:03}", [("displayColor", "FLOAT_COLOR", "POINT"), ("velocity", "FLOAT_COLOR", "POINT")])
"#,
    );
    let late = usda_prims(&path)
        .iter()
        .skip(100)
        .filter(|p| p.contains("Missing") || p.contains("Dropped"))
        .count();
    assert!(late > 0, "the file already has the problems first");
    let colors = &out.data["usd_colors"];
    assert_eq!(
        (&colors["meshes_listed"], &colors["meshes_to_list"]),
        (&json!(100), &json!(320))
    );
    let rows = colors["meshes"].as_array().unwrap();
    let problem = |m: &Value| m["display_color"] == false || m["dropped"] != json!([]);
    assert!(rows[..20].iter().all(problem), "{:?}", &rows[..20]);
    assert!(!rows[20..].iter().any(problem));
    assert_eq!(usd_warnings(&out).len(), 2);

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Text USD is slow to read back, so large files are left unread, whatever
/// their extension; binary files of any size are read.
#[test]
#[ignore = "needs Blender installed"]
fn usd_export_leaves_large_text_files_unread() {
    // USD's own switch: .usd files are written as text.
    let (mut mcp, dir) = usd_color_session_env("large", &[("USD_DEFAULT_FILE_FORMAT", "usda")]);
    let export = |mcp: &mut Mcp, name: &str| {
        let path = dir.join(name);
        let out = mcp.ok("file", json!({"action": "export", "path": path}));
        let mut head = [0; 5];
        std::io::Read::read_exact(&mut std::fs::File::open(&path).unwrap(), &mut head).unwrap();
        (out, &head == b"#usda")
    };
    mcp.ok(
        "exec",
        json!({"code": "mesh('Small', [('Tint', 'FLOAT_COLOR', 'POINT')])"}),
    );
    let (out, text) = export(&mut mcp, "small.usd");
    assert!(text, "a text .usd");
    assert_eq!(out.data["usd_colors"]["source"], "file", "{}", out.data);
    assert_eq!(usd_warnings(&out).len(), 1);

    mcp.ok(
        "exec",
        json!({"code": r#"
wipe()
bpy.ops.mesh.primitive_grid_add(x_subdivisions=1000, y_subdivisions=1000)
for n, v in (("Tint", 0.25), ("Mask", 0.5)):
    a = C.object.data.attributes.new(n, "FLOAT_COLOR", "CORNER")
    a.data.foreach_set("color", [v] * (4 * len(a.data)))
"#}),
    );
    let (out, text) = export(&mut mcp, "large.usd");
    assert!(text, "a text .usd");
    assert!(out.data["size_bytes"].as_u64().unwrap() > 128 << 20);
    let colors = &out.data["usd_colors"];
    assert_eq!(colors["source"], "unchecked", "{colors}");
    let reason = colors["reason"].as_str().unwrap();
    assert!(
        reason.contains("text USD") && reason.contains("128 MiB") && reason.contains(".usdc"),
        "{reason}"
    );
    assert!(out.text.contains(reason), "{}", out.text);
    assert!(usd_warnings(&out).is_empty());

    let (out, text) = export(&mut mcp, "large.usdc");
    assert!(!text, "a binary .usdc");
    assert!(out.data["size_bytes"].as_u64().unwrap() > 128 << 20);
    assert_eq!(out.data["usd_colors"]["source"], "file", "{}", out.data);
    assert_eq!(usd_warnings(&out).len(), 1);

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Frame handlers can swap or edit a mesh during an animated export, so the
/// mesh at hand afterwards says nothing about what was dropped.
#[test]
#[ignore = "needs Blender installed"]
fn usd_export_makes_no_drop_claims_when_frame_handlers_ran() {
    let (mut mcp, dir) = usd_color_session("handlers");
    let export = |mcp: &mut Mcp, name: &str, animated: bool| {
        let path = dir.join(format!("{name}.usda"));
        let out = mcp.ok(
            "file",
            json!({"action": "export", "path": path, "options": {"export_animation": animated}}),
        );
        let file = usda_colors(&path);
        assert_eq!(reported_colors(&out), file, "{name}");
        (out, file)
    };
    let scene = r#"
import builtins
for h in (bpy.app.handlers.frame_change_pre, bpy.app.handlers.frame_change_post):
    h.clear()
wipe()
C.scene.frame_start, C.scene.frame_end = 1, 3
C.scene.frame_set(10)
moving = mesh("Moving", [("displayColor", "FLOAT_COLOR", "POINT"), ("Out", "FLOAT_COLOR", "POINT")])
mesh("Still", [("displayColor", "FLOAT_COLOR", "POINT"), ("velocity", "FLOAT_COLOR", "POINT")])
"#;
    let swap = r#"
other = moving.data.copy()
other.name = "Inside"
other.attributes.remove(other.attributes["Out"])
other.use_fake_user = moving.data.use_fake_user = True
def apply(inside):
    D.objects["Moving"].data = D.meshes["Inside" if inside else "Moving"]
"#;
    let edit = r#"
def apply(inside):
    a = D.objects["Moving"].data.attributes
    if inside and "Out" in a:
        a.remove(a["Out"])
    if not inside and "Out" not in a:
        a.new("Out", "FLOAT_COLOR", "POINT")
"#;
    // The last one is gone from the list by the time the export returns.
    for (name, change, hook, once) in [
        ("swap_pre", swap, "frame_change_pre", "False"),
        ("edit_post", edit, "frame_change_post", "False"),
        ("once", edit, "frame_change_pre", "True"),
    ] {
        let handler = format!(
            r#"
hook = bpy.app.handlers.{hook}
seen = []
builtins.seen = seen
def on_frame(scene, *_):
    seen.append(scene.frame_current)
    apply(scene.frame_current <= 3)
    if {once} and scene.frame_current > 3:
        hook.remove(on_frame)
hook.append(on_frame)
"#
        );
        mcp.ok("exec", json!({"code": format!("{scene}{change}{handler}")}));
        let (out, file) = export(&mut mcp, name, true);
        let prim = usd_row(&out, "Moving")["prim"].clone();
        assert_eq!(file[prim.as_str().unwrap()], ["displayColor"], "{name}");
        let after = mcp.ok(
            "exec",
            json!({"code": format!("print(seen, 'Out' in D.objects['Moving'].data.attributes, len(bpy.app.handlers.{hook}))")}),
        );
        let left = if once == "True" { 0 } else { 1 };
        assert!(
            after.text.contains(&format!("[1, 2, 3, 10] True {left}")),
            "{name}: {}",
            after.text
        );
        for object in ["Moving", "Still"] {
            let row = usd_row(&out, object);
            assert_eq!(row["dropped"], Value::Null, "{name}: {row}");
            assert_eq!(row["unmatched"], Value::Null, "{name}: {row}");
        }
        assert_eq!(out.data["usd_colors"]["not_compared"], 2, "{name}");
        assert!(usd_warnings(&out).is_empty(), "{name}: {}", out.text);
        assert!(
            out.text.contains("2 mesh(es) could not be compared"),
            "{name}: {}",
            out.text
        );
    }

    // One frame is exported as it stands, handlers or not; and without
    // handlers an animated export is compared like any other.
    mcp.ok(
        "exec",
        json!({"code": format!("{scene}{edit}\nbpy.app.handlers.frame_change_pre.append(lambda s, *_: apply(s.frame_current <= 3))")}),
    );
    let (still, file) = export(&mut mcp, "still", false);
    assert_eq!(file["/root/Moving/Moving"].len(), 2, "{file:?}");
    mcp.ok("exec", json!({"code": scene}));
    let (animated, _) = export(&mut mcp, "no_handlers", true);
    for out in [still, animated] {
        assert_eq!(usd_row(&out, "Moving")["dropped"], json!([]));
        assert_eq!(usd_row(&out, "Still")["dropped"], json!(["velocity"]));
        assert_eq!(out.data["usd_colors"]["not_compared"], 0);
        let warnings = usd_warnings(&out);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(": Still (velocity). "), "{warnings:?}");
    }

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Starts Blender with an empty scene and wipe(), mesh(name, parent) and
/// empty(name, fbx_type, parent) for the exec calls that follow. in_file(path)
/// prints what Blender's own FBX parser finds: each parent, the type of its
/// node attribute and its children in the order of the connections.
fn lod_session(tag: &str) -> (Mcp, std::path::PathBuf) {
    let mut mcp = Mcp::start_with(&["--exec", "full"]);
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    mcp.ok(
        "exec",
        json!({"code": r#"
import builtins, json
def wipe():
    for o in list(D.objects):
        D.objects.remove(o)
    for c in list(D.collections):
        D.collections.remove(c)
def add(name, data, parent, coll):
    o = D.objects.new(name, data)
    (coll or C.scene.collection).objects.link(o)
    o.parent = parent
    return o
def mesh(name, parent=None, coll=None):
    me = D.meshes.new(name)
    me.from_pydata([(0, 0, 0), (1, 0, 0), (1, 1, 0)], [], [(0, 1, 2)])
    return add(name, me, parent, coll)
def empty(name, kind=None, parent=None, coll=None):
    o = add(name, None, parent, coll)
    if kind is not None:
        o["fbx_type"] = kind
    return o
def in_file(path):
    from io_scene_fbx import parse_fbx
    root = parse_fbx.parse(path)[0]
    part = {e.id: e.elems for e in root.elems}
    names = {e.props[0]: e.props[1].split(b"\0")[0].decode() for e in part[b"Objects"] if e.id == b"Model"}
    kinds = {e.props[0]: e.props[2].decode() for e in part[b"Objects"] if e.id == b"NodeAttribute"}
    out = {}
    for c in part[b"Connections"]:
        child, parent = c.props[1:3]
        if parent in names or parent == 0:
            row = out.setdefault(names.get(parent, ""), [None, []])
            if child in kinds:
                row[0] = kinds[child]
            elif child in names:
                row[1].append(names[child])
    print("FILE" + json.dumps(out))
for f in (wipe, add, mesh, empty, in_file):
    setattr(builtins, f.__name__, f)
wipe()
"#}),
    );
    let dir = std::env::temp_dir().join(format!("bmcp_lod_{tag}_{}", std::process::id()));
    (mcp, dir)
}

/// Exports with the Unreal preset; extra goes into the call.
fn unreal_export(mcp: &mut Mcp, path: &std::path::Path, extra: Value) -> Outcome {
    let mut args = json!({"action": "export", "path": path, "preset": "unreal"});
    for (k, v) in extra.as_object().unwrap() {
        args[k] = v.clone();
    }
    mcp.ok("file", args)
}

/// What Blender's parser finds in the file, see lod_session.
fn fbx_tree(mcp: &mut Mcp, path: &std::path::Path) -> Value {
    let code = format!("in_file({:?})", path.to_str().unwrap());
    let out = mcp.ok("exec", json!({"code": code}));
    let line = out.text.lines().find_map(|l| l.strip_prefix("FILE"));
    serde_json::from_str(line.unwrap_or_else(|| panic!("{}", out.text))).unwrap()
}

/// The warnings of a reply, which its text has to repeat, and no others.
fn lod_warnings(out: &Outcome) -> Vec<String> {
    let list = out.data["warnings"].as_array().cloned().unwrap_or_default();
    let list: Vec<String> = list.iter().map(|w| w.as_str().unwrap().into()).collect();
    for w in &list {
        assert!(
            out.text.contains(&format!("\nWarning: {w}")),
            "{}",
            out.text
        );
    }
    assert_eq!(
        out.text.matches("Warning: ").count(),
        list.len(),
        "{}",
        out.text
    );
    list
}

/// The reported group of that name (null: no parent) and its issue codes.
fn lod_group(out: &Outcome, name: Value) -> (Value, Vec<String>) {
    let groups = out.data["lod_groups"].as_array();
    let groups = groups.unwrap_or_else(|| panic!("no lod_groups: {}", out.data));
    let found: Vec<&Value> = groups.iter().filter(|g| g["name"] == name).collect();
    assert_eq!(found.len(), 1, "{name}: {}", out.data["lod_groups"]);
    let issues = found[0]["issues"].as_array().unwrap().iter();
    let codes = issues.map(|i| i["code"].as_str().unwrap().into()).collect();
    (found[0].clone(), codes)
}

/// Only an Empty whose fbx_type is exactly LodGroup becomes an LOD group in
/// the file. Groups are reported from the file, without a word when right.
#[test]
#[ignore = "needs Blender installed"]
fn unreal_lod_groups_need_the_exact_type() {
    let (mut mcp, dir) = lod_session("type");
    let path = dir.join("scene.fbx");
    let exec = |mcp: &mut Mcp, code: &str| mcp.ok("exec", json!({"code": code})).text;

    // Valid, whatever the order the levels were made in.
    exec(
        &mut mcp,
        "e = empty('Crate', 'LodGroup')\nfor n in (2, 0, 1):\n    mesh(f'Crate_LOD{n}', e)\nmesh('UCX_Crate_00')\nmesh('Table')\nempty('Spot')\nD.objects['Table'].select_set(True)",
    );
    let state = "print([(o.name, o.select_get(), o.parent and o.parent.name, dict(o.items())) for o in D.objects], len(D.meshes), len(D.collections), C.view_layer.objects.active)";
    let before = exec(&mut mcp, state);
    let out = unreal_export(&mut mcp, &path, json!({"verify_reimport": true}));
    assert_eq!(exec(&mut mcp, state), before, "the scene changed");
    assert_eq!(
        fbx_tree(&mut mcp, &path)["Crate"],
        json!(["LodGroup", ["Crate_LOD0", "Crate_LOD1", "Crate_LOD2"]])
    );
    assert_eq!(
        out.data["lod_groups"],
        json!([{"name": "Crate", "type": "LodGroup", "order_checked": true, "child_count": 3,
                "children": [{"name": "Crate_LOD0", "lod": 0}, {"name": "Crate_LOD1", "lod": 1},
                             {"name": "Crate_LOD2", "lod": 2}],
                "issues": []}])
    );
    assert_eq!(out.data["verify"]["parity"], true, "{}", out.text);
    assert!(lod_warnings(&out).is_empty());
    assert!(!out.text.contains("LOD"), "{}", out.text);

    // Nothing about LODs: nothing to report. Names only look like levels.
    exec(
        &mut mcp,
        "wipe()\nmesh('Table')\nmesh('Leg', empty('Set'))\nfor n in ('LOD0', 'MELOD1', 'Crate_LODs', 'Crate_LOD', 'Crate_LOD1_old', 'UCX_Crate_LOD0', 'MCDCX_Crate_LOD0'):\n    mesh(n)",
    );
    let out = unreal_export(&mut mcp, &path, json!({}));
    assert_eq!(out.data["lod_groups"], json!([]));
    assert!(lod_warnings(&out).is_empty());
    assert!(!out.text.contains("LOD"), "{}", out.text);

    // The type the exporter wrote is what counts: other spellings are kept
    // as they are, and values that are not text become Null.
    for (kind, written) in [
        ("'LODGroup'", "LODGroup"),
        ("'lod_group'", "lod_group"),
        ("''", "Null"),
        ("1", "Null"),
        ("None", "Null"),
    ] {
        exec(
            &mut mcp,
            &format!(
                "wipe()\ne = empty('Crate', {kind})\nmesh('Crate_LOD0', e)\nmesh('Crate_LOD1', e)"
            ),
        );
        let out = unreal_export(&mut mcp, &path, json!({}));
        let tree = fbx_tree(&mut mcp, &path);
        assert_eq!(
            tree["Crate"],
            json!([written, ["Crate_LOD0", "Crate_LOD1"]])
        );
        let (group, codes) = lod_group(&out, json!("Crate"));
        assert_eq!(codes, ["wrong_type"], "{kind}");
        assert_eq!(group["type"], written);
        let warnings = lod_warnings(&out);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("'Crate'")
                && warnings[0].contains(&format!("'{written}'"))
                && warnings[0].contains("fbx_type = \"LodGroup\"")
                && warnings[0].contains("Crate_LOD0, Crate_LOD1"),
            "{warnings:?}"
        );
    }
    // A misspelt type is an attempt at a group even without level names.
    exec(
        &mut mcp,
        "wipe()\ne = empty('Crate', 'Lodgroup')\nmesh('High', e)\nmesh('Low', e)",
    );
    let out = unreal_export(&mut mcp, &path, json!({}));
    assert_eq!(lod_group(&out, json!("Crate")).1, ["wrong_type"]);
    assert_eq!(lod_warnings(&out).len(), 1);

    // A mesh as the parent, and no parent at all.
    exec(
        &mut mcp,
        "wipe()\nmesh('Post_LOD1', mesh('Post'))\nmesh('Crate_LOD0.001')\nmesh('crate_lod1')",
    );
    let out = unreal_export(&mut mcp, &path, json!({}));
    let (group, codes) = lod_group(&out, json!("Post"));
    assert_eq!(
        (group["type"].clone(), codes),
        (json!("Mesh"), vec!["wrong_type".to_string()])
    );
    let (group, codes) = lod_group(&out, Value::Null);
    assert_eq!(codes, ["no_parent"]);
    assert_eq!(
        group["children"],
        json!([{"name": "Crate_LOD0.001", "lod": 0}, {"name": "crate_lod1", "lod": 1}])
    );
    let warnings = lod_warnings(&out);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("Crate_LOD0.001, crate_lod1 have no parent in the file")),
        "{warnings:?}"
    );

    // Other presets and plain FBX exports are not checked.
    for args in [json!({"preset": "unity"}), json!({"preset": null})] {
        let out = unreal_export(&mut mcp, &path, args);
        assert!(out.data.get("lod_groups").is_none(), "{}", out.data);
        assert!(lod_warnings(&out).is_empty());
    }

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Levels are read by position, and Blender orders them by object name:
/// what is missing, doubled, out of order or in between is named.
#[test]
#[ignore = "needs Blender installed"]
fn unreal_lod_levels_are_checked_in_file_order() {
    let (mut mcp, dir) = lod_session("levels");
    let path = dir.join("scene.fbx");
    // Children of the group, the order they have in the file, the issues
    // and what the warning says.
    type Names = &'static [&'static str];
    let cases: [(Names, Names, Names, Names); 9] = [
        (&[], &[], &["empty"], &["'Crate' has no meshes"]),
        (
            &["Crate_LOD1", "Crate_LOD3"],
            &["Crate_LOD1", "Crate_LOD3"],
            &["missing"],
            &["no LOD0, LOD2"],
        ),
        (
            &["Crate_LOD0", "Crate_LOD1", "Lid_LOD1"],
            &["Crate_LOD0", "Crate_LOD1", "Lid_LOD1"],
            &["duplicate"],
            &["more than one LOD1"],
        ),
        // Text order puts 10 before 2.
        (
            &[
                "C_LOD0", "C_LOD1", "C_LOD2", "C_LOD3", "C_LOD4", "C_LOD5", "C_LOD6", "C_LOD7",
                "C_LOD8", "C_LOD9", "C_LOD10",
            ],
            &[
                "C_LOD0", "C_LOD1", "C_LOD10", "C_LOD2", "C_LOD3", "C_LOD4", "C_LOD5", "C_LOD6",
                "C_LOD7", "C_LOD8", "C_LOD9",
            ],
            &["order"],
            &["LOD0, LOD1, LOD10, LOD2", "_LOD02"],
        ),
        (
            &["Low_LOD0", "High_LOD1"],
            &["High_LOD1", "Low_LOD0"],
            &["order"],
            &["LOD1, LOD0"],
        ),
        (
            &["Crate_LOD0", "Crate_LOD1", "Shadow"],
            &["Crate_LOD0", "Crate_LOD1", "Shadow"],
            &["unnumbered"],
            &["Shadow"],
        ),
        // A gap is named by its ends, however wide.
        (
            &["C_LOD0", "C_LOD2000000000"],
            &["C_LOD0", "C_LOD2000000000"],
            &["missing"],
            &["no LOD1 to LOD1999999999 with a mesh"],
        ),
        // No numbers at all: listed, but nothing to compare the order with.
        (&["High", "Low"], &["High", "Low"], &[], &[]),
        (&["C_LOD00", "C_LOD01"], &["C_LOD00", "C_LOD01"], &[], &[]),
    ];
    for (made, written, issues, says) in cases {
        mcp.ok(
            "exec",
            json!({"code": format!("wipe()\ne = empty('Crate', 'LodGroup')\nfor n in {made:?}:\n    mesh(n, e)")}),
        );
        let out = unreal_export(&mut mcp, &path, json!({}));
        let tree = fbx_tree(&mut mcp, &path);
        assert_eq!(tree["Crate"], json!(["LodGroup", written]));
        let (group, codes) = lod_group(&out, json!("Crate"));
        let names = group["children"].as_array().unwrap().iter();
        let names: Vec<&str> = names.map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, written);
        assert_eq!(codes, issues, "{made:?}: {group}");
        assert_eq!(
            group["order_checked"],
            json!(made.iter().any(|n| n.contains("_LOD")))
        );
        let warnings = lod_warnings(&out);
        assert_eq!(
            warnings.len(),
            usize::from(!issues.is_empty()),
            "{warnings:?}"
        );
        for part in says {
            assert!(warnings[0].contains(part), "{part}: {warnings:?}");
        }
    }

    // A level can be an Empty with meshes in it. One without is no level,
    // and neither is a mesh below another level.
    mcp.ok(
        "exec",
        json!({"code": r#"
wipe()
e = empty("Good", "LodGroup")
top = empty("Good_LOD0", None, e)
mesh("Body", top)
mesh("Lid", empty("Parts", None, top))
mesh("Good_LOD1", e)
empty("SOCKET_Top", None, e)
e = empty("Hollow", "LodGroup")
mesh("Hollow_LOD0", e)
empty("Hollow_LOD1", None, e)
mesh("Hollow_LOD2", e)
e = empty("Chain", "LodGroup")
mesh("Chain_LOD1", mesh("Chain_LOD0", e))
"#}),
    );
    let out = unreal_export(&mut mcp, &path, json!({}));
    assert_eq!(lod_group(&out, json!("Good")).1, [""; 0]);
    assert_eq!(lod_group(&out, json!("Hollow")).1, ["missing"]);
    assert_eq!(lod_group(&out, json!("Chain")).1, ["nested"]);
    let warnings = lod_warnings(&out);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("Chain_LOD1") && w.contains("'Chain'")),
        "{warnings:?}"
    );

    // Long lists are cut, the ones with problems come first.
    mcp.ok(
        "exec",
        json!({"code": r#"
wipe()
for i in range(100):
    mesh(f"A{i:03}_LOD0", empty(f"A{i:03}", "LodGroup"))
for i in range(12):
    empty(f"B{i:03}", "LodGroup")
for i in range(103):
    mesh(f"C{i:03}_LOD0")
"#}),
    );
    let out = unreal_export(&mut mcp, &path, json!({}));
    assert_eq!(out.data["lod_groups"].as_array().unwrap().len(), 100);
    assert_eq!(out.data["lod_groups_total"], 113);
    let (group, _) = lod_group(&out, Value::Null);
    assert_eq!(group["child_count"], 103);
    assert_eq!(group["children"].as_array().unwrap().len(), 100);
    let warnings = lod_warnings(&out);
    assert_eq!(warnings.len(), 11, "{warnings:?}");
    assert_eq!(
        warnings[10],
        "3 more LOD groups have problems, see lod_groups."
    );
    let out = unreal_export(&mut mcp, &path, json!({"objects": ["C*"]}));
    assert!(
        lod_warnings(&out)[0].starts_with("C000_LOD0, "),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("C007_LOD0 and 95 more have no parent"),
        "{}",
        out.text
    );

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A group that exists in Blender and not in the file: the reply says which
/// one and why. A file that cannot be checked is still an export.
#[test]
#[ignore = "needs Blender installed"]
fn unreal_lod_groups_left_out_of_the_file_are_named() {
    let (mut mcp, dir) = lod_session("left_out");
    let path = dir.join("scene.fbx");
    let exec = |mcp: &mut Mcp, code: &str| mcp.ok("exec", json!({"code": code})).text;
    let build =
        "wipe()\ne = empty('Crate', 'LodGroup')\nmesh('Crate_LOD0', e)\nmesh('Crate_LOD1', e)\n";
    let left_out = |out: &Outcome| {
        let (group, codes) = lod_group(out, Value::Null);
        assert_eq!(codes, ["parent_left_out"], "{group}");
        let warnings = lod_warnings(out);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("Crate_LOD0, Crate_LOD1 "),
            "{warnings:?}"
        );
        (group, warnings[0].clone())
    };

    // The parent was not asked for, is of a type that was not, or is in a
    // collection the view layer excludes.
    exec(&mut mcp, build);
    let out = unreal_export(&mut mcp, &path, json!({"objects": ["Crate_LOD*"]}));
    assert_eq!(
        fbx_tree(&mut mcp, &path)[""],
        json!([null, ["Crate_LOD0", "Crate_LOD1"]])
    );
    let (group, w) = left_out(&out);
    assert_eq!(
        group["blender_parent"],
        json!({"name": "Crate", "type": "EMPTY", "fbx_type": "LodGroup"})
    );
    assert!(
        w.contains("LodGroup 'Crate'") && w.contains("not among the exported objects"),
        "{w}"
    );
    let out = unreal_export(
        &mut mcp,
        &path,
        json!({"options": {"object_types": ["MESH"]}}),
    );
    let (_, w) = left_out(&out);
    assert!(
        w.contains("LodGroup 'Crate'") && w.contains("object_types has no EMPTY"),
        "{w}"
    );
    exec(
        &mut mcp,
        "ex = D.collections.new('Ex')\nC.scene.collection.children.link(ex)\ne = D.objects['Crate']\nC.scene.collection.objects.unlink(e)\nex.objects.link(e)\nC.view_layer.layer_collection.children['Ex'].exclude = True",
    );
    let out = unreal_export(&mut mcp, &path, json!({}));
    assert!(left_out(&out).1.contains("not among the exported objects"));
    // One that is no group either would not have helped as it is.
    exec(&mut mcp, &build.replace("LodGroup", "LODGroup"));
    let out = unreal_export(&mut mcp, &path, json!({"objects": ["Crate_LOD*"]}));
    let (group, w) = left_out(&out);
    assert_eq!(group["blender_parent"]["fbx_type"], "LODGroup");
    assert!(
        w.contains("'Crate'") && w.contains("fbx_type = \"LodGroup\""),
        "{w}"
    );
    // Only the levels are left out: the group is there, and empty.
    exec(&mut mcp, build);
    let out = unreal_export(&mut mcp, &path, json!({"objects": ["Crate"]}));
    assert_eq!(lod_group(&out, json!("Crate")).1, ["empty"]);

    // Skinned meshes: the exporter cuts the parenting to the rig itself, not
    // the one to a group under it.
    let rig = r#"
wipe()
rig = add("Rig", D.armatures.new("Rig"), None, None)
C.view_layer.objects.active = rig
bpy.ops.object.mode_set(mode="EDIT")
rig.data.edit_bones.new("root").tail = (0, 0, 1)
bpy.ops.object.mode_set(mode="OBJECT")
def skin(o):
    o.vertex_groups.new(name="root").add([0, 1, 2], 1, "REPLACE")
    o.modifiers.new("Rig", "ARMATURE").object = rig
"#;
    exec(
        &mut mcp,
        &format!(
            "{rig}e = empty('Crate', 'LodGroup', rig)\nfor n in (0, 1):\n    skin(mesh(f'Crate_LOD{{n}}', e))"
        ),
    );
    let out = unreal_export(&mut mcp, &path, json!({}));
    assert_eq!(lod_group(&out, json!("Crate")).1, [""; 0]);
    assert!(lod_warnings(&out).is_empty(), "{}", out.text);
    exec(
        &mut mcp,
        &format!("{rig}for n in (0, 1):\n    skin(mesh(f'Crate_LOD{{n}}', rig))"),
    );
    let out = unreal_export(&mut mcp, &path, json!({}));
    let (group, w) = left_out(&out);
    assert_eq!(
        group["blender_parent"],
        json!({"name": "Rig", "type": "ARMATURE", "fbx_type": null})
    );
    assert!(w.contains("does not write this parenting"), "{w}");

    // Blender writes a collection instance flat: the levels end up beside
    // their group. The original keeps its own.
    exec(
        &mut mcp,
        "wipe()\nlib = D.collections.new('Lib')\ne = empty('Crate', 'LodGroup', None, lib)\nmesh('Crate_LOD0', e, lib)\nmesh('Crate_LOD1', e, lib)\nC.scene.collection.children.link(lib)\ni = empty('Copy')\ni.instance_type, i.instance_collection = 'COLLECTION', lib\ntable = D.collections.new('Plain')\nmesh('Table', None, table)\ni = empty('Tables')\ni.instance_type, i.instance_collection = 'COLLECTION', table",
    );
    let out = unreal_export(&mut mcp, &path, json!({}));
    let tree = fbx_tree(&mut mcp, &path);
    assert_eq!(tree["Copy"][1].as_array().unwrap().len(), 3, "{tree}");
    assert_eq!(lod_group(&out, json!("Crate")).1, [""; 0]);
    assert_eq!(lod_group(&out, json!("Copy")).1, ["instanced"]);
    assert_eq!(out.data["lod_groups_total"], 2);
    let warnings = lod_warnings(&out);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("'Copy'") && warnings[0].contains("real objects"),
        "{warnings:?}"
    );

    // Linked objects carry their library's name in the file.
    let library = dir.join("library.blend");
    exec(
        &mut mcp,
        &format!(
            "path = {:?}\n{build}D.libraries.write(path, set(D.objects))\nwipe()\nwith D.libraries.load(path, link=True) as (have, get):\n    get.objects = have.objects\nfor o in get.objects:\n    C.scene.collection.objects.link(o)",
            library.to_str().unwrap()
        ),
    );
    let out = unreal_export(&mut mcp, &path, json!({}));
    let (group, codes) = lod_group(&out, json!("Crate_L_library.blend"));
    assert_eq!(codes, [""; 0]);
    assert_eq!(
        group["children"][1],
        json!({"name": "Crate_LOD1_L_library.blend", "lod": 1})
    );

    // batch_mode writes other files than the one at the path.
    exec(&mut mcp, build);
    let out = unreal_export(&mut mcp, &path, json!({"options": {"batch_mode": "SCENE"}}));
    assert_eq!(out.data["lod_groups"], Value::Null);
    let why = out.data["lod_groups_unchecked"].as_str().unwrap();
    assert!(why.contains("batch_mode"), "{why}");
    assert!(
        out.text
            .contains(&format!("\nLOD groups were not checked: {why}")),
        "{}",
        out.text
    );
    assert!(lod_warnings(&out).is_empty());

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Builds a scene, exports it and compares the issue codes over all groups,
/// sorted, and that one warning has all of says. No codes: no warning.
fn lod_case(
    mcp: &mut Mcp,
    path: &std::path::Path,
    (build, extra): (&str, Value),
    codes: &[&str],
    says: &[&str],
) -> Outcome {
    mcp.ok("exec", json!({"code": format!("wipe()\n{build}")}));
    let out = unreal_export(mcp, path, extra);
    let groups = out.data["lod_groups"].as_array().unwrap().iter();
    let issues = groups.flat_map(|g| g["issues"].as_array().unwrap());
    let mut found: Vec<&str> = issues.map(|i| i["code"].as_str().unwrap()).collect();
    found.sort_unstable();
    assert_eq!(found, codes, "{build}\n{}", out.text);
    let warnings = lod_warnings(&out);
    assert_eq!(warnings.is_empty(), codes.is_empty(), "{build}");
    let all = |w: &String| says.iter().all(|s| w.contains(s));
    assert!(
        codes.is_empty() || warnings.iter().any(all),
        "{build}\n{says:?}: {warnings:?}"
    );
    out
}

/// Every mesh in an LOD group is geometry of the level it is under, so
/// collision belongs beside the group. Empties only sort meshes into levels.
#[test]
#[ignore = "needs Blender installed"]
fn unreal_lod_groups_hold_only_their_levels() {
    let (mut mcp, dir) = lod_session("inside");
    let path = dir.join("scene.fbx");
    let mut check = |build: &str, codes: &[&str], says: &[&str]| {
        lod_case(&mut mcp, &path, (build, json!({})), codes, says)
    };
    let group = "e = empty('Crate', 'LodGroup')\n";
    let valid = format!("{group}mesh('Crate_LOD0', e)\nmesh('Crate_LOD1', e)\n");

    // Collision after the levels, before them, without numbered ones, alone
    // and below a level.
    for name in [
        "UCX_Crate_00",
        "UBX_Crate",
        "USP_Crate_00",
        "UCP_Crate_00",
        "ucx_crate",
        "MCDCX_Crate_00",
        "UCX_Crate_LOD0",
    ] {
        check(
            &format!("{valid}mesh('{name}', e)"),
            &["collision"],
            &[
                "LOD group 'Crate'",
                name,
                "beside the group",
                "UCX_Crate_00",
            ],
        );
    }
    let before = format!("{group}mesh('Wagon_LOD0', e)\nmesh('UCX_Crate_00', e)");
    check(&before, &["collision"], &[": UCX_Crate_00."]);
    let plain = format!("{group}mesh('High', e)\nmesh('Low', e)\nmesh('UCX_Crate_00', e)");
    check(&plain, &["collision"], &[": UCX_Crate_00."]);
    let alone = format!("{group}mesh('UCX_Crate_00', e)");
    check(
        &alone,
        &["collision", "empty"],
        &[": UCX_Crate_00.", "no meshes for its levels"],
    );
    let below = format!("{valid}mesh('UCX_Crate_00', D.objects['Crate_LOD0'])");
    check(&below, &["collision"], &[": UCX_Crate_00."]);
    // Beside the group is where it belongs, under any name Unreal takes.
    for name in [
        "UCX_Crate",
        "UCX_Crate_00",
        "UCX_Crate_LOD0",
        "MCDCX_Crate_LOD0",
    ] {
        check(&format!("{valid}mesh('{name}')"), &[], &[]);
    }
    check(
        "r = empty('Root')\ne = empty('Crate', 'LodGroup', r)\nmesh('Crate_LOD0', e)\nmesh('Crate_LOD1', e)\nmesh('UCX_Crate_00', r)",
        &[],
        &[],
    );

    // Empties for levels of several meshes, whatever they are called.
    for name in ["LOD", "Level", "Crate_LOD_"] {
        let out = check(
            &format!(
                "{group}a = empty('{name}0', None, e)\nb = empty('{name}1', None, e)\nmesh('Crate_LOD0', a)\nmesh('Lid_LOD0', a)\nmesh('Crate_LOD1', b)"
            ),
            &[],
            &[],
        );
        let (crate_group, _) = lod_group(&out, json!("Crate"));
        assert_eq!(
            crate_group["children"][1],
            json!({"name": format!("{name}1"), "lod": 1})
        );
        assert_eq!(crate_group["order_checked"], true);
    }
    // They still have to agree with their meshes and be in order.
    for (build, code, says) in [
        (
            "a = empty('Parts', None, e)\nmesh('Crate_LOD0', a)\nmesh('Crate_LOD1', a)",
            "nested",
            "Crate_LOD1 (under Parts)",
        ),
        (
            "mesh('Body_LOD1', empty('Crate_LOD0', None, e))\nmesh('Crate_LOD1', e)",
            "nested",
            "Body_LOD1 (under Crate_LOD0)",
        ),
        (
            "mesh('Crate_LOD1', empty('LOD0', None, e))\nmesh('Crate_LOD0', empty('LOD1', None, e))",
            "nested",
            "Crate_LOD1 (under LOD0)",
        ),
        (
            "mesh('Crate_LOD1', empty('High', None, e))\nmesh('Crate_LOD0', empty('Low', None, e))",
            "order",
            "LOD1, LOD0",
        ),
        (
            "for i in range(11):\n    mesh(f'Part{i}', empty(f'LOD{i}', None, e))",
            "order",
            "LOD0, LOD1, LOD10, LOD2",
        ),
        (
            "mesh('Crate_LOD1', mesh('Crate_LOD0', e))",
            "nested",
            "Crate_LOD1 (under Crate_LOD0)",
        ),
        (
            "mesh('Crate_LOD0', mesh('Body', e))",
            "nested",
            "Crate_LOD0 (under Body)",
        ),
    ] {
        check(&format!("{group}{build}"), &[code], &["'Crate'", says]);
    }

    // A group in a group is one level of the outer one.
    let inner = "mesh('Crate_LOD0', e)\nmesh('Crate_LOD1', e)";
    check(
        &format!("e = empty('Crate', 'LodGroup', empty('Outer', 'LodGroup'))\n{inner}"),
        &["nested_group"],
        &["LOD group 'Outer'", ": Crate."],
    );
    check(
        &format!(
            "e = empty('Crate', 'LodGroup', empty('Lod', None, empty('Outer', 'LodGroup')))\n{inner}"
        ),
        &["nested_group"],
        &["LOD group 'Outer'", ": Crate."],
    );
    check(
        &format!("e = empty('Crate', 'LodGroup', empty('Root'))\n{inner}"),
        &[],
        &[],
    );

    // An Empty is no mesh, not even with fbx_type Mesh.
    let dummy = format!("{group}empty('Crate_LOD0', 'Mesh', e)");
    let out = check(&dummy, &["empty"], &["'Crate' has no meshes"]);
    assert_eq!(out.data["lod_groups_total"], 1);
    check("empty('Crate_LOD0', 'Mesh')", &[], &[]);
    let gap = format!(
        "{group}mesh('Crate_LOD0', e)\nempty('Crate_LOD1', 'Mesh', e)\nmesh('Crate_LOD2', e)"
    );
    check(&gap, &["missing"], &["no LOD1 with a mesh"]);

    // A misspelt group without children, and types of any length.
    let out = check(
        "empty('Crate', 'LODGroup')",
        &["empty", "wrong_type"],
        &["does not read it as an LOD group"],
    );
    assert!(!out.text.contains("()"), "{}", out.text);
    let huge = "'T' * (2 * 1024 * 1024)";
    let size = |out: &Outcome| out.text.len() + out.data.to_string().len();
    let out = check(
        &format!("e = empty('Crate', {huge})\nmesh('Crate_LOD0', e)\nmesh('Crate_LOD1', e)"),
        &["wrong_type"],
        &[&format!("type '{}…'", "T".repeat(64))],
    );
    assert!(size(&out) < 5000, "{}", size(&out));
    let out = check(&format!("{valid}empty('Other', {huge})"), &[], &[]);
    assert!(size(&out) < 5000, "{}", size(&out));
    // The children of all groups share one limit, the ones to fix first.
    let many = "for g in range(30):\n    e = empty(f'G{g:02}', 'LodGroup' if g < 29 else 'Lodgroup')\n    for i in range(60):\n        mesh(f'G{g:02}_LOD{i:02}', e)";
    let out = check(many, &["wrong_type"], &["'G29'"]);
    let groups = out.data["lod_groups"].as_array().unwrap();
    let rows = groups
        .iter()
        .map(|g| g["children"].as_array().unwrap().len());
    assert_eq!((groups.len(), rows.sum::<usize>()), (30, 1000));
    assert_eq!(
        (&groups[0]["name"], &groups[29]["child_count"]),
        (&json!("G29"), &json!(60))
    );

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Numbers of any width count, too large ones are named. Linked objects are
/// found by what the exporter calls them, never by a local object's name.
#[test]
#[ignore = "needs Blender installed"]
fn unreal_lod_names_are_read_as_blender_wrote_them() {
    let (mut mcp, dir) = lod_session("names");
    let path = dir.join("scene.fbx");
    mcp.ok(
        "exec",
        json!({"code": format!(r#"
import builtins
def link(name="library.blend"):
    """Moves the objects of the scene to a library file and links them."""
    path = {:?} + "/" + name
    D.libraries.write(path, set(D.objects))
    wipe()
    for l in list(D.libraries):
        D.libraries.remove(l)
    with D.libraries.load(path, link=True) as (have, get):
        get.objects = have.objects
    for o in get.objects:
        C.scene.collection.objects.link(o)
builtins.link = link
"#, dir.to_str().unwrap())}),
    );
    let mut check = |build: &str, extra: Value, codes: &[&str], says: &[&str]| {
        lod_case(&mut mcp, &path, (build, extra), codes, says)
    };
    let levels = json!({"objects": ["*_LOD*"]});
    let meshes = json!({"options": {"object_types": ["MESH"]}});
    let group = "e = empty('Crate', 'LodGroup')\n";
    // The parents that were left out, each with its levels.
    let parents = |out: &Outcome| -> Vec<Value> {
        let groups = out.data["lod_groups"].as_array().unwrap().iter();
        let left = groups.filter(|g| g.get("blender_parent").is_some());
        let mut left: Vec<Value> = left
            .map(|g| {
                let names = g["children"].as_array().unwrap().iter();
                let names: Vec<&Value> = names.map(|c| &c["name"]).collect();
                json!([g["blender_parent"], names])
            })
            .collect();
        left.sort_by_key(Value::to_string);
        left
    };

    // Padded and wide numbers.
    let padded = format!("{group}mesh('Crate_LOD0000', e)\nmesh('Crate_LOD0001', e)");
    let out = check(&padded, json!({}), &[], &[]);
    let (found, _) = lod_group(&out, json!("Crate"));
    assert_eq!(found["order_checked"], true);
    assert_eq!(
        found["children"],
        json!([{"name": "Crate_LOD0000", "lod": 0}, {"name": "Crate_LOD0001", "lod": 1}])
    );
    let out = check(
        &padded,
        levels.clone(),
        &["parent_left_out"],
        &["Crate_LOD0000, Crate_LOD0001 are without their LodGroup 'Crate'"],
    );
    assert_eq!(parents(&out).len(), 1);
    check(
        "mesh('Crate_LOD0000')\nmesh('Crate_LOD0001')",
        json!({}),
        &["no_parent"],
        &["Crate_LOD0000, Crate_LOD0001 have no parent"],
    );
    let reversed = format!("{group}mesh('High_LOD0001', e)\nmesh('Low_LOD0000', e)");
    check(&reversed, json!({}), &["order"], &["as LOD1, LOD0,"]);
    let out = check(
        "mesh('Crate_LOD1234')",
        json!({}),
        &["no_parent"],
        &["Crate_LOD1234 has no parent"],
    );
    assert_eq!(lod_group(&out, Value::Null).0["children"][0]["lod"], 1234);
    let far = ["The LOD number is out of range: Crate_LOD99999999999."];
    let out = check(
        "mesh('Crate_LOD99999999999')",
        json!({}),
        &["no_parent", "out_of_range"],
        &far,
    );
    assert_eq!(
        lod_group(&out, Value::Null).0["children"][0]["lod"],
        Value::Null
    );
    let grouped = format!("{group}mesh('Crate_LOD0', e)\nmesh('Crate_LOD99999999999', e)");
    check(&grouped, json!({}), &["out_of_range"], &far);

    // The suffix of the whole name counts, with a library's name before it
    // or after it.
    let out = check(
        "mesh('Door_L_kit.blend_LOD0')",
        json!({}),
        &["no_parent"],
        &["Door_L_kit.blend_LOD0 has no parent"],
    );
    assert_eq!(lod_group(&out, Value::Null).0["children"][0]["lod"], 0);
    let door = format!("{group}mesh('Door_L_kit.blend_LOD0', e)\nmesh('Door_L_kit.blend_LOD1', e)");
    check(&door, json!({}), &[], &[]);
    check(
        &door,
        levels.clone(),
        &["parent_left_out"],
        &["LodGroup 'Crate' in the file"],
    );
    // Linked, so that the number is in the middle, or not one at all.
    let out = check(&format!("{door}\nlink()"), json!({}), &[], &[]);
    let (found, _) = lod_group(&out, json!("Crate_L_library.blend"));
    assert_eq!(
        found["children"][1],
        json!({"name": "Door_L_kit.blend_LOD1_L_library.blend", "lod": 1})
    );
    check("mesh('Crate_LOD1_L_side')\nlink()", json!({}), &[], &[]);
    // The library's own name can look like the start of another one.
    let out = check(
        "mesh('Crate_LOD2')\nlink('my_L_kit.blend')",
        json!({}),
        &["no_parent"],
        &["Crate_LOD2_L_my_L_kit.blend has no parent"],
    );
    assert_eq!(lod_group(&out, Value::Null).0["children"][0]["lod"], 2);
    // A local name that only looks linked is still found by itself.
    check(
        &format!("{group}mesh('Crate_LOD0_L_library.blend', e)"),
        levels.clone(),
        &["parent_left_out"],
        &["Crate_LOD0_L_library.blend is without its LodGroup 'Crate' in the file"],
    );

    // The linked parent, left out in three ways.
    let linked = format!("{group}mesh('Crate_LOD0', e)\nmesh('Crate_LOD1', e)\nlink()\n");
    let from_library = json!([
        {"name": "Crate", "type": "EMPTY", "fbx_type": "LodGroup", "library": "library.blend"},
        ["Crate_LOD0_L_library.blend", "Crate_LOD1_L_library.blend"]
    ]);
    check(&linked, json!({}), &[], &[]);
    let selected = format!("{linked}for o in D.objects:\n    o.select_set(o.type == 'MESH')");
    for (build, extra, why) in [
        (&linked, levels.clone(), "not among the exported objects"),
        (&linked, meshes.clone(), "object_types has no EMPTY"),
        (
            &selected,
            json!({"selected": true}),
            "not among the exported objects",
        ),
    ] {
        let out = check(
            build,
            extra,
            &["parent_left_out"],
            &["LodGroup 'Crate' of library.blend", why],
        );
        assert_eq!(parents(&out), std::slice::from_ref(&from_library));
    }
    // Local objects of the same names: another parent, and a parent that is
    // called the same.
    for (local, parent, level) in [
        ("mesh('Crate_LOD0', empty('Decoy'))", "Decoy", "Crate_LOD0"),
        ("mesh('Crate_LOD7', empty('Crate'))", "Crate", "Crate_LOD7"),
    ] {
        let both = ["parent_left_out", "parent_left_out"];
        let says = format!("{level} is without its parent '{parent}' in the file");
        let out = check(&format!("{linked}{local}"), meshes.clone(), &both, &[&says]);
        let mut want = vec![
            from_library.clone(),
            json!([{"name": parent, "type": "EMPTY", "fbx_type": null}, [level]]),
        ];
        want.sort_by_key(Value::to_string);
        assert_eq!(parents(&out), want);
    }
    // Two objects under one exported name: Blender writes one of them. The
    // file cannot tell which, so neither parent is named.
    let out = check(
        &format!("{linked}mesh('Crate_LOD0_L_library.blend', empty('Decoy'))"),
        meshes.clone(),
        &["no_parent", "parent_left_out"],
        &["Crate_LOD0_L_library.blend has no parent"],
    );
    assert!(!out.text.contains("Decoy"), "{}", out.text);
    // The rig is in the file, under its linked name.
    let rig = "a = add('Rig', D.armatures.new('Rig'), None, None)\nC.view_layer.objects.active = a\nbpy.ops.object.mode_set(mode='EDIT')\na.data.edit_bones.new('root').tail = (0, 0, 1)\nbpy.ops.object.mode_set(mode='OBJECT')\no = mesh('Crate_LOD0', a)\no.vertex_groups.new(name='root').add([0, 1, 2], 1, 'REPLACE')\no.modifiers.new('Rig', 'ARMATURE').object = a\nlink()";
    check(
        rig,
        json!({}),
        &["parent_left_out"],
        &[
            "parent 'Rig' of library.blend",
            "does not write this parenting",
        ],
    );

    // Only an Empty can be a LodGroup, and its type is not repeated in full.
    let out = check(
        "p = mesh('Post')\np['fbx_type'] = 'LodGroup'\nmesh('Post_LOD0', p)",
        json!({"objects": ["Post_LOD0"]}),
        &["parent_left_out"],
        &[
            "Post_LOD0 is without its parent 'Post'",
            "Parent the levels to an Empty",
        ],
    );
    assert!(!out.text.contains("LodGroup 'Post'"), "{}", out.text);
    let out = check(
        "mesh('Crate_LOD0', empty('Crate', 'T' * (2 * 1024 * 1024)))",
        levels.clone(),
        &["parent_left_out"],
        &["its parent 'Crate'"],
    );
    let size = out.text.len() + out.data.to_string().len();
    assert!(size < 5000, "{size}");

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Blender writes the objects of a collection instance as children of the
/// instancer. In an LOD group they are parts of its levels like any other
/// mesh, and only outside of one are the levels lost.
#[test]
#[ignore = "needs Blender installed"]
fn unreal_lod_instances_are_judged_by_where_they_are() {
    let (mut mcp, dir) = lod_session("instances");
    let path = dir.join("scene.fbx");
    let library = dir.join("kit.blend");
    mcp.ok(
        "exec",
        json!({"code": r#"
import builtins
def kit(name, *meshes):
    """A collection that is only instanced, not in the scene itself."""
    c = D.collections.new(name)
    for m in meshes:
        mesh(m, None, c)
    return c
def copy(o, c):
    o.instance_type, o.instance_collection = "COLLECTION", c
    return o
builtins.kit, builtins.copy = kit, copy
"#}),
    );
    // The children a model has in the file come first: the case is what it
    // says it is.
    let mut check =
        |build: &str, (parent, children): (&str, &[&str]), codes: &[&str], says: &[&str]| {
            let out = lod_case(&mut mcp, &path, (build, json!({})), codes, says);
            let tree = fbx_tree(&mut mcp, &path);
            assert_eq!(tree[parent][1], json!(children), "{build}\n{tree}");
            if parent != "Copy" {
                assert!(!out.text.contains("outside any LOD group"), "{}", out.text);
            }
            out
        };
    let group = "e = empty('Crate', 'LodGroup')\n";
    let level = |objects: &str| {
        format!(
            "{group}copy(empty('Crate_LOD0', None, e), kit('Kit', {objects}))\nmesh('Crate_LOD1', e)"
        )
    };

    // Collision in what a level instances is geometry of that level.
    let advice = [
        "LOD group 'Crate'",
        ": Crate_LOD0|UCX_Body|Dupli|1.",
        "Take UCX_Body out of what is instanced",
        "like UCX_Crate_00",
    ];
    let out = check(
        &level("'Body', 'UCX_Body'"),
        (
            "Crate_LOD0",
            &["Crate_LOD0|Body|Dupli|", "Crate_LOD0|UCX_Body|Dupli|1"],
        ),
        &["collision"],
        &advice,
    );
    assert!(!out.text.contains("Parent them beside"), "{}", out.text);
    check(
        &level("'UCX_Body'"),
        ("Crate_LOD0", &["Crate_LOD0|UCX_Body|Dupli|"]),
        &["collision", "missing"],
        &["Take UCX_Body out", "no LOD0 with a mesh"],
    );
    // Real ones and copies each get their own advice.
    check(
        &(level("'Body', 'UCX_Body'") + "\nmesh('UCX_Crate_00', e)"),
        ("Crate", &["Crate_LOD0", "Crate_LOD1", "UCX_Crate_00"]),
        &["collision"],
        &[
            "Parent them beside the group instead",
            "Take UCX_Body out of what is instanced",
        ],
    );
    // An instance in what is instanced ends up in the same place.
    check(
        &format!(
            "{group}k = kit('Outer')\ncopy(empty('Mid', None, None, k), kit('Inner', 'Body', 'UCX_Body'))\ncopy(empty('Crate_LOD0', None, e), k)\nmesh('Crate_LOD1', e)"
        ),
        (
            "Crate_LOD0",
            &[
                "Crate_LOD0|Mid|Dupli|",
                "Crate_LOD0|Body|Dupli|",
                "Crate_LOD0|UCX_Body|Dupli|1",
            ],
        ),
        &["collision"],
        &advice,
    );
    // Linked, the usual way to reuse a kit.
    check(
        &format!(
            "k = kit('Kit', 'Body', 'UCX_Body')\nD.libraries.write({0:?}, {{k}})\nwipe()\nwith D.libraries.load({0:?}, link=True) as (have, get):\n    get.collections = have.collections\n{group}copy(empty('Crate_LOD0', None, e), get.collections[0])\nmesh('Crate_LOD1', e)",
            library.to_str().unwrap()
        ),
        (
            "Crate_LOD0",
            &[
                "Crate_LOD0|Body_L_kit.blend|Dupli|",
                "Crate_LOD0|UCX_Body_L_kit.blend|Dupli|1",
            ],
        ),
        &["collision"],
        &["Take UCX_Body out of what is instanced"],
    );

    // Numbered copies: fine when they agree with their level, also as what
    // gives an Empty its number.
    for name in ["Crate_LOD", "Level"] {
        let out = check(
            &format!(
                "{group}copy(empty('{name}0', None, e), kit('A', 'Body_LOD0', 'Lid_LOD0'))\ncopy(empty('{name}1', None, e), kit('B', 'Body_LOD1'))"
            ),
            ("Crate", &[&format!("{name}0"), &format!("{name}1")]),
            &[],
            &[],
        );
        assert_eq!(
            lod_group(&out, json!("Crate")).0["children"],
            json!([{"name": format!("{name}0"), "lod": 0}, {"name": format!("{name}1"), "lod": 1}])
        );
        assert_eq!(out.data["lod_groups_total"], 1);
    }
    check(
        &level("'Body', 'Lid'"),
        ("Crate", &["Crate_LOD0", "Crate_LOD1"]),
        &[],
        &[],
    );
    check(
        &level("'Body_LOD1'"),
        ("Crate_LOD0", &["Crate_LOD0|Body_LOD1|Dupli|"]),
        &["nested"],
        &["Crate_LOD0|Body_LOD1|Dupli| (under Crate_LOD0)"],
    );
    // The group itself as the instancer: the copies are its levels.
    let levels = ["Crate|Body_LOD0|Dupli|", "Crate|Body_LOD1|Dupli|1"];
    let itself = |more: &str| {
        format!("copy(empty('Crate', 'LodGroup'), kit('Kit', 'Body_LOD0', 'Body_LOD1'{more}))")
    };
    let out = check(&itself(""), ("Crate", &levels), &[], &[]);
    assert_eq!(lod_group(&out, json!("Crate")).0["children"][1]["lod"], 1);
    check(
        &itself(", 'UCX_Body'"),
        ("Crate", &[levels[0], levels[1], "Crate|UCX_Body|Dupli|2"]),
        &["collision"],
        &["Take UCX_Body out"],
    );
    check(
        &itself("").replace("LodGroup", "LODGroup"),
        ("Crate", &levels),
        &["wrong_type"],
        &["'LODGroup'"],
    );

    // The copy of a whole group has no levels in the file, they are beside
    // it. In a level that can be a mistake, whatever they are called, and
    // their numbers are compared as well.
    let whole = "k = kit('Kit')\ng = empty('Part', 'LodGroup', None, k)\nmesh('Part_LOD0', g, k)\nmesh('Part_LOD1', g, k)\n";
    check(
        &format!("{group}{whole}copy(empty('Crate_LOD0', None, e), k)\nmesh('Crate_LOD1', e)"),
        (
            "Crate_LOD0",
            &[
                "Crate_LOD0|Part|Dupli|",
                "Crate_LOD0|Part_LOD0|Dupli|1",
                "Crate_LOD0|Part_LOD1|Dupli|2",
            ],
        ),
        &["flattened", "nested"],
        &["Part_LOD1|Dupli|2 (under Crate_LOD0)"],
    );
    let plain = "k = kit('Kit')\ng = empty('Part', 'LodGroup', None, k)\nmesh('High', g, k)\nmesh('Low', g, k)\n";
    let flat = [
        "LOD group 'Crate'",
        ": Crate_LOD0|Part|Dupli|.",
        "Check whether that is intended",
    ];
    check(
        &format!("{group}{plain}copy(empty('Crate_LOD0', None, e), k)\nmesh('Crate_LOD1', e)"),
        (
            "Crate_LOD0",
            &[
                "Crate_LOD0|Part|Dupli|",
                "Crate_LOD0|High|Dupli|1",
                "Crate_LOD0|Low|Dupli|2",
            ],
        ),
        &["flattened"],
        &flat,
    );
    // One warning for all levels, with a short list.
    let out = check(
        &format!(
            "{group}{plain}for i in range(12):\n    copy(empty(f'Crate_LOD{{i:02}}', None, e), k)"
        ),
        (
            "Crate_LOD11",
            &[
                "Crate_LOD11|Part|Dupli|",
                "Crate_LOD11|High|Dupli|1",
                "Crate_LOD11|Low|Dupli|2",
            ],
        ),
        &["flattened"],
        &["Crate_LOD07|Part|Dupli| and 4 more."],
    );
    assert!(out.text.len() < 1500, "{}", out.text);
    // Nothing to mix up: no group in the kit, a group with one mesh, also
    // with collision, and an outer group whose levels the copies are.
    let one = "k = kit('Kit')\ng = empty('Part', 'LodGroup', None, k)\nmesh('High', g, k)\n";
    let in_level = |kit: &str| {
        format!("{group}{kit}copy(empty('Crate_LOD0', None, e), k)\nmesh('Crate_LOD1', e)")
    };
    check(
        &in_level(&plain.replace(", 'LodGroup'", ", None")),
        (
            "Crate_LOD0",
            &[
                "Crate_LOD0|Part|Dupli|",
                "Crate_LOD0|High|Dupli|1",
                "Crate_LOD0|Low|Dupli|2",
            ],
        ),
        &[],
        &[],
    );
    check(
        &in_level(one),
        (
            "Crate_LOD0",
            &["Crate_LOD0|Part|Dupli|", "Crate_LOD0|High|Dupli|1"],
        ),
        &[],
        &[],
    );
    check(
        &in_level(&format!("{one}mesh('UCX_Part', g, k)\n")),
        (
            "Crate_LOD0",
            &[
                "Crate_LOD0|Part|Dupli|",
                "Crate_LOD0|High|Dupli|1",
                "Crate_LOD0|UCX_Part|Dupli|2",
            ],
        ),
        &["collision"],
        &["Take UCX_Part out"],
    );
    for (kit, names) in [
        (plain, ["High", "Low"]),
        (whole, ["Part_LOD0", "Part_LOD1"]),
    ] {
        let [a, b] = names;
        check(
            &format!("{kit}copy(empty('Crate', 'LodGroup'), k)"),
            (
                "Crate",
                &[
                    "Crate|Part|Dupli|",
                    &format!("Crate|{a}|Dupli|1"),
                    &format!("Crate|{b}|Dupli|2"),
                ],
            ),
            &[],
            &[],
        );
    }
    let outside = ["'Copy'", "outside any LOD group"];
    let lost = [
        "Copy|Part|Dupli|",
        "Copy|Part_LOD0|Dupli|1",
        "Copy|Part_LOD1|Dupli|2",
    ];
    check(
        &format!("{whole}copy(empty('Copy'), k)"),
        ("Copy", &lost),
        &["instanced"],
        &outside,
    );
    check(
        "copy(empty('Copy'), kit('Kit', 'Body_LOD0', 'Body_LOD1'))",
        ("Copy", &["Copy|Body_LOD0|Dupli|", "Copy|Body_LOD1|Dupli|1"]),
        &["instanced"],
        &outside,
    );
    check(
        &format!(
            "{group}mesh('Crate_LOD0', e)\nmesh('Crate_LOD1', e)\ncopy(empty('Copy'), kit('Kit', 'UCX_Crate_00'))"
        ),
        ("Copy", &["Copy|UCX_Crate_00|Dupli|"]),
        &[],
        &[],
    );

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A parent that was left out is read once, however many levels it has, and
/// its type is cut by bytes between characters.
#[test]
#[ignore = "needs Blender installed"]
fn unreal_lod_parents_are_read_once() {
    let (mut mcp, dir) = lod_session("parents");
    let path = dir.join("scene.fbx");
    let library = dir.join("library.blend");
    // counted() is how often fbx_type was read since count(), for each
    // object as [name, linked, reads].
    mcp.ok(
        "exec",
        json!({"code": r#"
import builtins, json
def count():
    reads = {}
    def get(self, key, *rest):
        if key == "fbx_type":
            who = (self.name, self.library is not None)
            reads[who] = reads.get(who, 0) + 1
        return super(bpy.types.Object, self).get(key, *rest)
    bpy.types.Object.get = get
    builtins.reads = reads
def counted():
    del bpy.types.Object.get
    print("READS" + json.dumps(sorted([*who, n] for who, n in reads.items())))
builtins.count, builtins.counted = count, counted
"#}),
    );
    let meshes = json!({"options": {"object_types": ["MESH"]}});
    let mut check = |build: &str, codes: &[&str]| {
        let build = format!("{build}\ncount()");
        let out = lod_case(&mut mcp, &path, (&build, meshes.clone()), codes, &[]);
        let text = mcp.ok("exec", json!({"code": "counted()"})).text;
        let line = text.lines().find_map(|l| l.strip_prefix("READS"));
        let reads: Value = serde_json::from_str(line.unwrap()).unwrap();
        (out, reads)
    };
    let kinds = |out: &Outcome| -> Vec<(Value, Value, usize)> {
        let groups = out.data["lod_groups"].as_array().unwrap().iter();
        groups
            .map(|g| {
                let p = &g["blender_parent"];
                let children = g["children"].as_array().unwrap().len();
                (p["name"].clone(), p["fbx_type"].clone(), children)
            })
            .collect()
    };

    for (character, kept) in [("T", 64), ("\u{8a9e}", 21), ("\u{1f4e6}", 16)] {
        let (out, reads) = check(
            &format!(
                "e = empty('Crate', '{character}' * (32 * 1024))\nfor i in range(24):\n    mesh(f'Crate_LOD{{i:02}}', e)"
            ),
            &["parent_left_out"],
        );
        assert_eq!(reads, json!([["Crate", false, 1]]));
        let cut = character.repeat(kept) + "…";
        assert_eq!(kinds(&out), [(json!("Crate"), json!(cut), 24)]);
    }
    // Two parents whose levels take turns.
    let both = ["parent_left_out", "parent_left_out"];
    let (out, reads) = check(
        "two = empty('Crate', 'LodGroup'), empty('Decoy', 'Other')\nfor i in range(24):\n    mesh(f'Crate_LOD{i:02}', two[i % 2])",
        &both,
    );
    assert_eq!(reads, json!([["Crate", false, 1], ["Decoy", false, 1]]));
    assert_eq!(
        kinds(&out),
        [
            (json!("Crate"), json!("LodGroup"), 12),
            (json!("Decoy"), json!("Other"), 12)
        ]
    );
    // A linked and a local parent: with the same name in Blender, and with
    // the same name for the exporter.
    for local in ["Crate", "Crate_L_library.blend"] {
        let (out, reads) = check(
            &format!(
                "e = empty('Crate', 'LodGroup')\nfor i in range(0, 24, 2):\n    mesh(f'Crate_LOD{{i:02}}', e)\nD.libraries.write({0:?}, set(D.objects))\nwipe()\nwith D.libraries.load({0:?}, link=True) as (have, get):\n    get.objects = have.objects\nfor o in get.objects:\n    C.scene.collection.objects.link(o)\ne = empty('{local}', 'Other')\nfor i in range(1, 24, 2):\n    mesh(f'Crate_LOD{{i:02}}', e)",
                library.to_str().unwrap()
            ),
            &both,
        );
        let mut want = [json!(["Crate", true, 1]), json!([local, false, 1])];
        want.sort_by_key(Value::to_string);
        assert_eq!(reads, json!(want));
        assert_eq!(
            kinds(&out),
            [
                (json!("Crate"), json!("LodGroup"), 12),
                (json!(local), json!("Other"), 12)
            ]
        );
    }

    // The same cut for a type that is in the file.
    let build = "e = empty('Crate', 'xx' + '\u{1f4e6}' * 1000)\nmesh('Crate_LOD0', e)";
    let kind = format!("xx{}…", "\u{1f4e6}".repeat(15));
    let says = [&*format!("of type '{kind}' in the file")];
    let out = lod_case(&mut mcp, &path, (build, json!({})), &["wrong_type"], &says);
    assert_eq!(lod_group(&out, json!("Crate")).0["type"], kind);

    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Decimate compares the shape before and after the reduction: per loose
/// part, how far the old surface lies from the new one, plus silhouettes and
/// stray vertices. One ratio collapses small closed boxes on one mesh and
/// leaves a finely divided block intact on another, so the warning must come
/// from the geometry, not from the triangle ratio. Part volumes, measured
/// separately with bmesh, confirm which reduction lost shape. A clean result
/// never promises the shape was kept: it says no loss was detected above the
/// check thresholds, and that small welded details can still be lost.
#[test]
#[ignore = "needs Blender installed"]
fn decimate_warns_about_shape_loss_but_not_on_a_benign_reduction() {
    const FIXTURES: &str = r#"
import bpy, bmesh, math
import numpy as np
from mathutils import Matrix
def make(name, build, loc=(0, 0, 0)):
    bm = bmesh.new()
    build(bm)
    me = bpy.data.meshes.new(name)
    bm.to_mesh(me)
    bm.free()
    o = bpy.data.objects.new(name, me)
    o.location = loc
    bpy.context.scene.collection.objects.link(o)
    return o
def cube(bm, size, at):
    bmesh.ops.create_cube(bm, size=size, matrix=Matrix.Translation(at))
def bolts(bm):
    cube(bm, 1.0, (0, 0, 0))
    bmesh.ops.bevel(bm, geom=list(bm.edges), offset=0.02, segments=2, affect='EDGES')
    for sx in (-1, 1):
        for sy in (-1, 1):
            for sz in (-1, 1):
                cube(bm, 0.04, (0.51 * sx, 0.3 * sy, 0.3 * sz))
def brackets(bm):
    cube(bm, 1.0, (0, 0, 0))
    bmesh.ops.subdivide_edges(bm, edges=list(bm.edges), cuts=7, use_grid_fill=True)
    for i in range(6):
        a = i * math.pi / 3
        cube(bm, 0.08, (0.62 * math.cos(a), 0.62 * math.sin(a), 0.3))
def ball(bm):
    bmesh.ops.create_uvsphere(bm, u_segments=32, v_segments=16, radius=1.0)
def block(bm):
    cube(bm, 1.0, (0, 0, 0))
    bmesh.ops.subdivide_edges(bm, edges=list(bm.edges), cuts=3, use_grid_fill=True)
def nan_ball(bm):
    ball(bm)
    bm.verts.ensure_lookup_table()
    bm.verts[3].co.x = float('nan')
def flat(bm):
    vs = [bm.verts.new((0, 0, 0)) for _ in range(30)]
    for i in range(0, 30, 3):
        bm.faces.new(vs[i:i + 3])
make('E2E_Bolts', bolts)
make('E2E_Brackets', brackets, (4, 0, 0))
o = make('E2E_Ball', ball, (40, -25, 7))
o.rotation_euler = (0.5, 0.8, 0.2)
o.scale = (2.0, 1.0, 0.5)
make('E2E_LoneBox', lambda bm: cube(bm, 0.1, (0, 0, 0)), (0, 4, 0))
make('E2E_Block', block, (0, 8, 0))
make('E2E_TargetBall', ball, (0, 12, 0))
make('E2E_NanBall', nan_ball, (0, 16, 0))
make('E2E_Flat', flat, (0, 20, 0))
bpy.ops.mesh.primitive_cube_add(size=1, location=(0, 24, 0))
o = bpy.context.object
o.name = 'E2E_Block2'
m = o.modifiers.new('s', 'SUBSURF')
m.levels = 2
m.subdivision_type = 'SIMPLE'
with bpy.context.temp_override(object=o, active_object=o):
    bpy.ops.object.modifier_apply(modifier='s')
def sparse(bm):
    import random
    rnd = random.Random(1)
    for _ in range(40):
        at = (rnd.uniform(-50, 50), rnd.uniform(-50, 50), rnd.uniform(-50, 50))
        bmesh.ops.create_uvsphere(bm, u_segments=16, v_segments=8, radius=0.05,
                                  matrix=Matrix.Translation(at))
make('E2E_Sparse', sparse, (0, 28, 0))
# The lone box again, a million metres out on every axis.
make('E2E_FarBox', lambda bm: cube(bm, 0.1, (0, 0, 0)), (1e6, 1e6, 1e6))
# A thin disc: a low ratio facets its rim, a loss only the silhouette sees.
bpy.ops.mesh.primitive_cylinder_add(vertices=64, radius=1.0, depth=0.02, location=(0, 32, 0))
bpy.context.object.name = 'E2E_Disc'
# Over 60000 surface points: sampled, so never reported as fully checked.
make('E2E_Dense', lambda bm: bmesh.ops.create_uvsphere(bm, u_segments=256, v_segments=128, radius=1.0), (0, 36, 0))
def soup(bm):
    for i in range(400):
        x, y = i % 20, i // 20
        vs = [bm.verts.new((x + dx, y + dy, 0)) for dx, dy in ((0, 0), (0.8, 0), (0, 0.8))]
        bm.faces.new(vs)
make('E2E_Soup', soup, (0, 40, 0))
o = make('E2E_Smooth', ball, (0, 64, 0))
for p in o.data.polygons:
    p.use_smooth = True
o.data.normals_split_custom_set([(0, 0, 1)] * len(o.data.loops))
make('E2E_Multi1', ball, (0, 68, 0))
make('E2E_Multi2', ball, (0, 72, 0))
# Many thin rods: a long silhouette outline that pixel noise could trip.
def rods(bm):
    for i in range(24):
        bmesh.ops.create_cone(bm, cap_ends=True, segments=16, radius1=0.03, radius2=0.03,
                              depth=1.5, matrix=Matrix.Translation((i / 12 - 1, 0, 0)))
make('E2E_Rods', rods, (0, 76, 0))
# Four small bolts welded onto a cube: one loose part, below the thresholds.
bpy.ops.mesh.primitive_cube_add(size=1, location=(0, 80, 0))
o = bpy.context.object
o.name = 'E2E_Welded'
for sx in (-1, 1):
    for sy in (-1, 1):
        bpy.ops.mesh.primitive_cube_add(size=0.06, location=(0.52 * sx, 80 + 0.3 * sy, 0.3))
        b = bpy.context.object
        m = o.modifiers.new('u', 'BOOLEAN')
        m.object = b
        m.operation = 'UNION'
        with bpy.context.temp_override(object=o, active_object=o):
            bpy.ops.object.modifier_apply(modifier='u')
        bpy.data.objects.remove(b, do_unlink=True)
# One triangle and six million loose vertices: over the vertex budget.
me = bpy.data.meshes.new('E2E_Loose')
me.vertices.add(6000003)
me.vertices.foreach_set('co', np.random.default_rng(1).uniform(-1, 1, 6000003 * 3).astype(np.float32))
me.loops.add(3)
me.loops.foreach_set('vertex_index', np.array([0, 1, 2], np.int32))
me.polygons.add(1)
me.polygons.foreach_set('loop_start', np.array([0], np.int32))
me.update()
bpy.context.scene.collection.objects.link(bpy.data.objects.new('E2E_Loose', me))
import numpy as np
n = 1002
x, y = np.meshgrid(np.linspace(0, 1, n), np.linspace(0, 1, n))
co = np.stack([x.ravel(), y.ravel(), np.zeros(n * n)], 1)
i = (np.arange(n - 1)[:, None] * n + np.arange(n - 1)[None, :]).ravel()
quads = np.stack([i, i + 1, i + n + 1, i + n], 1)
me = bpy.data.meshes.new('E2E_Huge')
me.vertices.add(n * n)
me.vertices.foreach_set('co', co.ravel())
me.loops.add(quads.size)
me.loops.foreach_set('vertex_index', quads.ravel().astype(np.int32))
me.polygons.add(len(quads))
me.polygons.foreach_set('loop_start', np.arange(0, quads.size, 4, dtype=np.int32))
me.update()
bpy.context.scene.collection.objects.link(bpy.data.objects.new('E2E_Huge', me))
"#;
    // Enclosed volume of each loose part, smallest first.
    const VOLUMES: &str = r#"
import bmesh, json
def part_volumes(name):
    o = D.objects[name]
    bm = bmesh.new(); bm.from_mesh(o.data); bm.transform(o.matrix_world)
    seen, out = set(), []
    for f in bm.faces:
        if f in seen: continue
        stack, vol = [f], 0.0
        seen.add(f)
        while stack:
            g = stack.pop()
            vs = [v.co for v in g.verts]
            for i in range(1, len(vs) - 1):
                vol += vs[0].dot(vs[i].cross(vs[i + 1])) / 6.0
            for e in g.edges:
                for h in e.link_faces:
                    if h not in seen:
                        seen.add(h); stack.append(h)
        out.append(abs(vol))
    bm.free()
    return sorted(out)
print('VOL', json.dumps(part_volumes(NAME)))
"#;
    fn volumes(mcp: &mut Mcp, name: &str) -> Vec<f64> {
        let code = format!("NAME = {}\n{VOLUMES}", json!(name));
        let out = mcp
            .ok("exec", json!({"code": code, "read_only": true}))
            .text;
        let line = out
            .lines()
            .find_map(|l| l.trim().strip_prefix("VOL "))
            .unwrap_or_else(|| panic!("no volumes in {out}"));
        serde_json::from_str(line).unwrap()
    }
    fn decimate(mcp: &mut Mcp, name: &str, args: Value) -> (Outcome, Value) {
        let mut a = json!({"objects": [name], "op": "decimate"});
        a.as_object_mut()
            .unwrap()
            .extend(args.as_object().unwrap().clone());
        let out = mcp.ok("mesh_edit", a);
        let shape = out.data["objects"][0]["shape"].clone();
        (out, shape)
    }
    fn silhouettes(shape: &Value) -> Vec<f64> {
        shape["silhouette_change"]
            .as_array()
            .unwrap_or_else(|| panic!("no silhouettes in {shape}"))
            .iter()
            .map(|v| v.as_f64().unwrap_or_else(|| panic!("{shape}")))
            .collect()
    }
    let counts =
        json!({"code": "print('COUNTS', len(D.objects), len(D.meshes))", "read_only": true});

    let mut mcp = Mcp::start();
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    mcp.ok("exec", json!({"code": FIXTURES}));
    let scene = mcp.ok("exec", counts.clone()).text;

    // Damaged: the eight small bolt boxes collapse at ratio 0.3.
    let before = volumes(&mut mcp, "E2E_Bolts");
    let (out, shape) = decimate(&mut mcp, "E2E_Bolts", json!({"ratio": 0.3}));
    let after = volumes(&mut mcp, "E2E_Bolts");
    assert_eq!((before.len(), after.len()), (9, 9), "{before:?} {after:?}");
    assert!(after[0] < 0.5 * before[0], "{before:?} {after:?}");
    assert_eq!(shape["checked"], true, "{shape}");
    assert_eq!(shape["lost"], true, "{shape}");
    assert_eq!(shape["complete"], true, "{shape}");
    assert_eq!(shape["parts"], 9, "{shape}");
    // Which bolts collapse is the decimator's choice: most of them do.
    let damaged = shape["damaged_parts"].as_u64().unwrap();
    assert!((6..=9).contains(&damaged), "{shape}");
    assert!(
        shape["max_part_deviation"].as_f64().unwrap() > 0.2,
        "{shape}"
    );
    assert!(
        out.text.contains("WARNING: shape lost")
            && out
                .text
                .contains(&format!("{damaged} loose parts of 9 moved")),
        "{}",
        out.text
    );
    // The warning's advice holds: undo brings the parts back.
    mcp.ok("undo", json!({}));
    let undone = volumes(&mut mcp, "E2E_Bolts");
    assert_eq!(undone.len(), 9, "{undone:?}");
    for (b, u) in before.iter().zip(&undone) {
        assert!((u - b).abs() < 1e-9, "{before:?} {undone:?}");
    }

    // Benign at the same ratio: the brackets keep their volume and the reply
    // reports no loss above the thresholds.
    let before = volumes(&mut mcp, "E2E_Brackets");
    let (out, shape) = decimate(&mut mcp, "E2E_Brackets", json!({"ratio": 0.3}));
    let after = volumes(&mut mcp, "E2E_Brackets");
    assert!(
        out.data["objects"][0]["after"]["tris"].as_u64().unwrap()
            < out.data["objects"][0]["before"]["tris"].as_u64().unwrap() / 2,
        "{}",
        out.text
    );
    assert_eq!(before.len(), 7);
    for (b, a) in before.iter().zip(&after) {
        assert!((a - b).abs() < 0.01 * b, "{before:?} {after:?}");
    }
    assert_eq!(shape["checked"], true, "{shape}");
    assert_eq!(shape["lost"], false, "{shape}");
    assert_eq!(shape["complete"], true, "{shape}");
    assert_eq!(shape["gaps"], json!([]), "{shape}");
    assert_eq!(shape["parts"], 7, "{shape}");
    assert_eq!(shape["damaged_parts"], 0, "{shape}");
    assert!(silhouettes(&shape).iter().all(|s| *s <= 0.02), "{shape}");
    // Clean, complete, and still no promise that the shape was kept.
    let clean = "no shape loss detected above the check thresholds";
    let caveat = "small welded details can still be lost";
    assert!(
        out.text.contains(clean) && out.text.contains(caveat),
        "{}",
        out.text
    );
    assert!(!out.text.contains("shape kept"), "{}", out.text);
    assert!(!out.text.contains("WARNING"), "{}", out.text);

    // Benign on a rotated, non-uniformly scaled object far from the origin.
    let (out, shape) = decimate(&mut mcp, "E2E_Ball", json!({"ratio": 0.5}));
    assert_eq!(shape["lost"], false, "{}", out.text);
    assert!(
        shape["max_part_deviation"].as_f64().unwrap() < 0.02,
        "{shape}"
    );

    // A lone small box: its silhouette changes.
    let (out, shape) = decimate(&mut mcp, "E2E_LoneBox", json!({"ratio": 0.5}));
    assert_eq!(shape["lost"], true, "{}", out.text);
    assert!(silhouettes(&shape).iter().any(|s| *s > 0.02), "{shape}");
    assert!(out.text.contains("silhouette"), "{}", out.text);
    // The same box a million metres out gets the same measurements.
    let (out, far) = decimate(&mut mcp, "E2E_FarBox", json!({"ratio": 0.5}));
    assert_eq!(far["lost"], true, "{}", out.text);
    let near = |k: &str, tol: f64| {
        assert!(
            (far[k].as_f64().unwrap() - shape[k].as_f64().unwrap()).abs() <= tol,
            "{k}: {far} vs {shape}"
        )
    };
    near("max_part_deviation", 1e-3);
    near("spike", 1e-3);
    for (f, s) in silhouettes(&far).iter().zip(silhouettes(&shape)) {
        assert!((f - s).abs() <= 0.01, "{far} vs {shape}");
    }

    // A silhouette-only loss: the rim of a thin disc is faceted while every
    // point stays within the part limit.
    let (out, shape) = decimate(&mut mcp, "E2E_Disc", json!({"ratio": 0.15}));
    assert_eq!(shape["lost"], true, "{}", out.text);
    assert_eq!(shape["damaged_parts"], 0, "{shape}");
    assert!(shape["spike"].as_f64().unwrap() <= 0.05, "{shape}");
    assert!(silhouettes(&shape).iter().any(|s| *s > 0.02), "{shape}");
    assert!(out.text.contains("the silhouette along"), "{}", out.text);

    // Loose triangles that collapse away are counted as disappeared parts.
    let (out, shape) = decimate(&mut mcp, "E2E_Soup", json!({"ratio": 0.5}));
    assert_eq!(shape["lost"], true, "{}", out.text);
    assert_eq!(shape["parts"], 400, "{shape}");
    assert!(shape["parts_after"].as_u64().unwrap() < 400, "{shape}");
    assert!(out.text.contains("of 400 disappeared"), "{}", out.text);

    // A benign reduction too large to read in full is reported as partial,
    // never as "shape kept".
    let (out, shape) = decimate(&mut mcp, "E2E_Dense", json!({"ratio": 0.5}));
    assert_eq!(shape["lost"], false, "{}", out.text);
    assert_eq!(shape["complete"], false, "{shape}");
    assert!(
        shape["sampled_points"].as_u64().unwrap() < shape["points"].as_u64().unwrap(),
        "{shape}"
    );
    assert!(
        out.text.contains("no shape loss found in what was checked")
            && out.text.contains("old surface points sampled")
            && !out.text.contains("shape kept"),
        "{}",
        out.text
    );

    // The planar (angle) and target_tris routes are checked too.
    let (out, shape) = decimate(&mut mcp, "E2E_Block", json!({"angle": 5.0}));
    assert_eq!(
        (shape["checked"].clone(), shape["lost"].clone()),
        (json!(true), json!(false)),
        "{}",
        out.text
    );
    assert!(out.text.contains("-> "), "{}", out.text);
    let (out, shape) = decimate(&mut mcp, "E2E_TargetBall", json!({"target_tris": 400}));
    assert_eq!(shape["lost"], false, "{}", out.text);
    // Ratio 1 leaves the mesh as it is, and says so.
    let (out, shape) = decimate(&mut mcp, "E2E_TargetBall", json!({"ratio": 1.0}));
    assert_eq!(shape["unchanged"], true, "{}", out.text);
    assert!(out.text.contains("shape unchanged"), "{}", out.text);

    // With preserve_normals the check sees the object, not the temporary copy.
    let (out, shape) = decimate(
        &mut mcp,
        "E2E_Smooth",
        json!({"ratio": 0.5, "preserve_normals": true}),
    );
    assert_eq!(
        out.data["objects"][0]["custom_normals_preserved"], true,
        "{}",
        out.text
    );
    assert_eq!(
        (shape["lost"].clone(), shape["complete"].clone()),
        (json!(false), json!(true)),
        "{}",
        out.text
    );

    // Every object of one call gets its own report.
    let multi = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Multi1", "E2E_Multi2"], "op": "decimate", "ratio": 0.5}),
    );
    for row in multi.data["objects"].as_array().unwrap() {
        assert_eq!(row["shape"]["checked"], true, "{}", multi.text);
        assert_eq!(row["shape"]["lost"], false, "{}", multi.text);
    }
    assert_eq!(multi.data["objects"].as_array().unwrap().len(), 2);

    // Inputs it cannot judge are reported as not checked, not as kept.
    let (out, shape) = decimate(&mut mcp, "E2E_NanBall", json!({"ratio": 0.5}));
    assert_eq!(shape["checked"], false, "{}", out.text);
    assert!(
        shape["reason"]
            .as_str()
            .unwrap()
            .ends_with("vertex position(s) are not finite"),
        "{shape}"
    );
    assert!(out.text.contains("shape not checked"), "{}", out.text);
    let (out, shape) = decimate(&mut mcp, "E2E_Flat", json!({"ratio": 0.5}));
    assert_eq!(shape["checked"], false, "{}", out.text);
    assert!(
        shape["reason"].as_str().unwrap().contains("no extent"),
        "{shape}"
    );

    // A shape-preserving reduction of a flat-sided block: rays that graze its
    // edges must not read as a changed silhouette.
    let (out, shape) = decimate(&mut mcp, "E2E_Block2", json!({"ratio": 0.1}));
    assert_eq!(shape["lost"], false, "{}", out.text);
    assert!(silhouettes(&shape).iter().all(|s| *s <= 0.02), "{shape}");

    // The welded bolts shrink visibly, yet every measurement stays under
    // its threshold: the reply must not claim the shape was kept, and
    // the data names the silhouette limit among what goes undetected.
    let reach = json!({"code": "print('REACH', max(abs(v.co.x) for v in D.objects['E2E_Welded'].data.vertices))", "read_only": true});
    let reach_of = |t: String| -> f64 {
        t.lines()
            .find_map(|l| l.trim().strip_prefix("REACH "))
            .unwrap_or_else(|| panic!("{t}"))
            .parse()
            .unwrap()
    };
    let before = reach_of(mcp.ok("exec", reach.clone()).text);
    let (out, shape) = decimate(&mut mcp, "E2E_Welded", json!({"ratio": 0.3}));
    let after = reach_of(mcp.ok("exec", reach.clone()).text);
    assert!(before > 0.545 && after < 0.53, "{before} -> {after}");
    assert_eq!(
        (
            shape["lost"].clone(),
            shape["complete"].clone(),
            shape["parts"].clone()
        ),
        (json!(false), json!(true), json!(1)),
        "{}",
        out.text
    );
    assert!(
        out.text.contains(clean) && out.text.contains(caveat),
        "{}",
        out.text
    );
    assert!(!out.text.contains("shape kept"), "{}", out.text);
    let blind = shape["not_detected"].as_str().unwrap();
    assert!(
        blind.contains("welded") && blind.contains("below the 2.0% silhouette limit"),
        "{blind}"
    );

    // Loose vertices count against the budget too: six million of them are
    // not read, even with a single triangle.
    let (out, shape) = decimate(&mut mcp, "E2E_Loose", json!({"ratio": 0.5}));
    assert_eq!(
        shape,
        json!({"checked": false, "reason": "6000003 vertices is over the 6000000 the check reads"}),
        "{}",
        out.text
    );

    // Faceting 24 thin rods moves their outlines by a fraction of a pixel:
    // not a loss.
    let (out, shape) = decimate(&mut mcp, "E2E_Rods", json!({"ratio": 0.6}));
    assert_eq!(shape["lost"], false, "{}", out.text);
    assert_eq!(shape["complete"], true, "{shape}");

    // Parts far below one silhouette pixel leave the views unjudged instead
    // of reading pixel noise as a change.
    let (out, shape) = decimate(&mut mcp, "E2E_Sparse", json!({"ratio": 0.5}));
    assert_eq!(shape["lost"], false, "{}", out.text);
    assert_eq!(shape["complete"], false, "{shape}");
    assert_eq!(shape["parts"], 40, "{shape}");
    assert_eq!(
        shape["silhouette_change"],
        json!([null, null, null]),
        "{shape}"
    );
    assert!(
        out.text.contains("silhouette along X, Y, Z not judged")
            && !out.text.contains("shape kept"),
        "{}",
        out.text
    );

    // The check leaves nothing behind, and other ops carry no shape report.
    assert_eq!(mcp.ok("exec", counts.clone()).text, scene);
    let tri = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Block"], "op": "triangulate"}),
    );
    assert!(tri.data["objects"][0]["shape"].is_null(), "{}", tri.text);
    assert!(!tri.text.contains("shape"), "{}", tri.text);

    // Over the triangle budget the mesh is not read at all (ratio 1 leaves
    // the mesh as it is, so this costs no reduction).
    let (out, shape) = decimate(&mut mcp, "E2E_Huge", json!({"ratio": 1.0}));
    assert_eq!(
        shape,
        json!({"checked": false, "reason": "2004002 triangles is over the 2000000 the check reads"}),
        "{}",
        out.text
    );
    mcp.ok(
        "object",
        json!({"action": "delete", "objects": ["E2E_Huge", "E2E_Loose"]}),
    );

    mcp.ok("session", json!({"action": "close"}));
}

/// The Python source of the shape check, to run it with a clock or a mesh of
/// the test's own.
fn shape_helper() -> &'static str {
    include_str!("../../bridge/src/ops/mesh_edit.rs")
        .split_once("const SHAPE: &CStr = cr#\"")
        .and_then(|(_, rest)| rest.split_once("\"#;"))
        .expect("the shape helper")
        .0
}

/// The check shares one time limit over the request. Out of time it says so,
/// keeps the edit and never reports a clean result.
#[test]
#[ignore = "needs Blender installed"]
fn decimate_shape_check_stops_at_its_time_limit() {
    let mut mcp = Mcp::start_with(&["--exec", "full"]);
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    // Coincident triangles make every lookup visit the whole tree.
    mcp.ok(
        "exec",
        json!({"code": r#"
import bpy
def add(name, me):
    bpy.context.scene.collection.objects.link(bpy.data.objects.new(name, me))
n = 22000
me = bpy.data.meshes.new('E2E_Stack')
me.from_pydata([(0, 0, 0), (1, 0, 0), (0, 1, 0)] * n, [], [(i, i + 1, i + 2) for i in range(0, 3 * n, 3)])
add('E2E_Stack', me)
bpy.ops.mesh.primitive_uv_sphere_add()
bpy.context.object.name = 'E2E_Next'
"#}),
    );
    let start = std::time::Instant::now();
    let out = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Stack", "E2E_Next"], "op": "decimate", "ratio": 0.5}),
    );
    let took = start.elapsed().as_secs_f64();
    for row in out.data["objects"].as_array().unwrap() {
        assert_eq!(
            row["shape"],
            json!({"checked": false, "reason": "the check reached its time limit of 5 s"}),
            "{took} s: {}",
            out.text
        );
        let tris = |k: &str| row[k]["tris"].as_u64().unwrap();
        assert!(tris("after") <= tris("before") / 2, "{row}");
    }
    assert!(took < 10.0, "{took} s: {}", out.text);

    // With a clock that stands still and then races, wherever time runs out
    // the answer is the same, and every lookup and ray reads the clock.
    let code = format!(
        "SHAPE = {}\n{}",
        json!(shape_helper()),
        r#"
import bpy
bpy.ops.mesh.primitive_uv_sphere_add()
old = bpy.context.object
bpy.ops.mesh.primitive_uv_sphere_add(segments=16, ring_count=8)
new = bpy.context.object
def check(stop, **other):
    g, reads = {}, [0]
    exec(SHAPE, g)
    g.update(other)
    def clock():
        reads[0] += 1
        return max(0.0, reads[0] - stop) * 1e9
    g['CLOCK'] = clock
    r = g['compare'](g['snapshot'](old), g['snapshot'](new, False), 0.05)
    return r, reads[0], g
r, total, g = check(float('inf'))
lookups = check(float('inf'), silhouettes=lambda *_: [None] * 3)[1]
assert r['checked'] and lookups > r['sampled'] + r['sampled_after'], (r, lookups)
assert total - lookups > 4 * g['RAYS'], (total, lookups)
for stop in [*range(1, 40), *range(40, total - 10, total // 9)]:
    r = check(stop)[0]
    assert r == {'checked': False, 'reason': 'the check reached its time limit of 5 s'}, (stop, total, r)
print('STOPS OK')
"#
    );
    let out = mcp.ok("exec", json!({"code": code}));
    assert!(out.text.contains("STOPS OK"), "{}", out.text);
    mcp.ok("session", json!({"action": "close"}));
}

/// A cancel during the shape check ends the call: it is not taken for a check
/// that failed. Nothing stays edited, neither the object being checked nor
/// the others, whether the check was reading the mesh before the edit or
/// comparing it afterwards.
#[test]
#[ignore = "needs Blender installed"]
fn decimate_cancelled_during_the_shape_check_changes_nothing() {
    let mut mcp = Mcp::start_with(&["--exec", "full"]);
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    mcp.ok(
        "exec",
        json!({"code": r#"
import bpy
n = 1000
me = bpy.data.meshes.new('E2E_Stack')
me.from_pydata([(0, 0, 0), (1, 0, 0), (0, 1, 0)] * n, [], [(i, i + 1, i + 2) for i in range(0, 3 * n, 3)])
bpy.context.scene.collection.objects.link(bpy.data.objects.new('E2E_Stack', me))
bpy.ops.mesh.primitive_uv_sphere_add()
bpy.context.object.name = 'E2E_Next'
"#}),
    );
    let meshes = json!({"read_only": true, "code": r#"
import hashlib
import numpy as np
def state(name):
    me = D.objects[name].data
    co = np.empty(len(me.vertices) * 3, np.float32)
    me.vertices.foreach_get('co', co)
    return name, len(me.vertices), len(me.polygons), hashlib.sha256(co.tobytes()).hexdigest()
[state('E2E_Stack'), state('E2E_Next')]
"#});
    let before = mcp.ok("exec", meshes.clone()).text;
    let decimate = json!({"objects": ["E2E_Stack", "E2E_Next"], "op": "decimate", "ratio": 0.5});
    let marker = std::env::temp_dir().join(format!("bmcp_e2e_check_{}", std::process::id()));
    // The check reads its clock at every step. This clock stands still until
    // the named function of the check reads it, acts there once, and then has
    // run far past the time limit. wait() returns only after the cancel.
    let clock = |step: &str, act: &str| {
        json!({"read_only": true, "code": format!(
            r#"
import sys, time
real = time.perf_counter
now = [0.0]
marker = {}
def note(text):
    with open(marker, 'w') as f:
        f.write(text)
def spin():
    note('')
    end = real() + 60
    while real() < end: pass
    note('no cancel within 60 s')
def wait():
    # A try around the loop itself can miss it (Python 3.13).
    try:
        spin()
    except KeyboardInterrupt:
        note('cancelled')
        raise
def drop():
    try:
        wait()
    except KeyboardInterrupt:
        pass
class Told(ValueError):
    def __str__(self):
        wait()
        return 'no cancel'
def fail(e):
    raise e
def clock():
    f = sys._getframe(1)
    if not now[0] and f.f_code.co_name == 'tick' and f.f_back.f_code.co_name == {step:?}:
        now[0] = 1e9
        time.perf_counter = real
        {act}
    return now[0]
time.perf_counter = clock
"#,
            json!(marker)
        )})
    };
    let mut wrong = Vec::new();
    let check = |mcp: &mut Mcp, wrong: &mut Vec<String>, case: String| {
        // Another call works, and finds the meshes as they were.
        let after = mcp.ok("exec", meshes.clone()).text;
        if after != before {
            wrong.push(format!("{case}: the meshes changed\n{before}{after}"));
            mcp.ok("undo", json!({}));
            assert_eq!(mcp.ok("exec", meshes.clone()).text, before, "{case}");
        }
    };

    // The client cancels once the check says where it is, and the check stays
    // there until the cancel arrives. The exception ends the check, or is
    // caught on the way, or is dropped while the text of another error is
    // made.
    for (step, act) in [
        ("snapshot", "wait()"),
        ("nearest", "wait()"),
        ("nearest", "drop()"),
        ("nearest", "fail(Told)"),
    ] {
        let _ = std::fs::remove_file(&marker);
        mcp.ok("exec", clock(step, act));
        let id = mcp.next;
        mcp.next += 1;
        mcp.send(&json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "mesh_edit", "arguments": decimate}
        }));
        let sent = Instant::now();
        while !marker.exists() {
            assert!(
                sent.elapsed() < Duration::from_secs(60),
                "{step}, {act}: not reached"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        mcp.send(&json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}
        }));
        check(&mut mcp, &mut wrong, format!("cancelled in {step}, {act}"));
        let seen = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(seen, "cancelled", "{step}, {act}: {wrong:?}");
        std::fs::remove_file(&marker).unwrap();
    }

    // A client never sees the bridge's reply to a request it cancelled, so
    // that is read by raising the same exception without a client cancel.
    let setup = json!({"read_only": true, "code": r#"
import sys
real = sys.modules['time']
class Time:
    @property
    def perf_counter(self):
        sys.modules['time'] = real
        raise KeyboardInterrupt
sys.modules['time'] = Time()
"#});
    for (step, code) in [
        ("set-up", setup),
        ("snapshot", clock("snapshot", "fail(KeyboardInterrupt)")),
        ("nearest", clock("nearest", "fail(KeyboardInterrupt)")),
    ] {
        mcp.ok("exec", code);
        let out = mcp.call("mesh_edit", decimate.clone());
        check(&mut mcp, &mut wrong, format!("interrupted in {step}"));
        if !out.error || !out.text.starts_with("Cancelled: interrupted") {
            wrong.push(format!("interrupted in {step}: {}", out.text));
        }
    }

    // Any other failure of the check still leaves the edit in place.
    mcp.ok("exec", clock("nearest", "fail(ValueError('no luck'))"));
    let out = mcp.ok("mesh_edit", decimate);
    assert_eq!(
        out.data["objects"][0]["shape"],
        json!({"checked": false, "reason": "the check failed: ValueError: no luck"}),
        "{}",
        out.text
    );
    let kept = mcp.ok("exec", meshes).text;
    for row in out.data["objects"].as_array().unwrap() {
        let (v, f) = (&row["after"]["verts"], &row["after"]["faces"]);
        assert_ne!(row["after"], row["before"], "{row}");
        assert!(
            kept.contains(&format!("{}, {v}, {f},", row["name"]).replace('"', "'")),
            "{row} {kept}"
        );
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    mcp.ok("session", json!({"action": "close"}));
}

/// A mesh over a limit is turned away by its counts, before the step that
/// cannot be interrupted: triangulating it.
#[test]
#[ignore = "needs Blender installed"]
fn decimate_shape_check_counts_before_it_triangulates() {
    let mut mcp = Mcp::start_with(&["--exec", "full"]);
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    let code = format!(
        "SHAPE = {}\n{}",
        json!(shape_helper()),
        r#"
class Items:
    def __init__(self, n, corners=0):
        self.n, self.corners = n, corners
    def __len__(self):
        return self.n
    def foreach_get(self, name, out):
        out[:] = self.corners
class Mesh:
    def __init__(self, faces, corners):
        self.vertices = Items(4)
        self.polygons = Items(faces, corners)
        self.loops = Items(faces * corners)
    def calc_loop_triangles(self):
        raise AssertionError('triangulated a mesh over the limit')
class Object:
    def __init__(self, *mesh):
        self.data = Mesh(*mesh)
g = {}
exec(SHAPE, g)
for args, spent, reason in [
    ((1000001, 4), 0, '2000002 triangles is over the 2000000 the check reads'),
    ((1, 400000), 0, 'faces with up to 400000 corners take too long to triangulate'),
    ((40, 50000), 0, 'faces with up to 50000 corners take too long to triangulate'),
    ((10, 4), g['REQUEST_TRIS'], 'this request already used its check budget of'),
]:
    g['SPENT'][0] = spent
    r = g['snapshot'](Object(*args))
    assert isinstance(r, str) and r.startswith(reason), r
print('COUNTS OK')
"#
    );
    let out = mcp.ok("exec", json!({"code": code}));
    assert!(out.text.contains("COUNTS OK"), "{}", out.text);
    mcp.ok("session", json!({"action": "close"}));
}

/// The pixels that differ from the corner pixel (the background): mask,
/// count and box (width, height).
struct KeyedPoseShape {
    mask: Vec<bool>,
    n: usize,
    size: (u32, u32),
}

fn keyed_pose_silhouette(path: &std::path::Path) -> KeyedPoseShape {
    let Ok(img) = image::open(path) else {
        return KeyedPoseShape {
            mask: Vec::new(),
            n: 0,
            size: (0, 0),
        };
    };
    let img = img.to_rgb8();
    let bg = *img.get_pixel(0, 0);
    let (mut n, mut b) = (0, [u32::MAX, u32::MAX, 0, 0]);
    let mut mask = Vec::new();
    for (x, y, p) in img.enumerate_pixels() {
        let on = (0..3).any(|c| p[c].abs_diff(bg[c]) > 12);
        mask.push(on);
        if on {
            n += 1;
            b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
        }
    }
    let size = if n == 0 {
        (0, 0)
    } else {
        (b[2] - b[0] + 1, b[3] - b[1] + 1)
    };
    KeyedPoseShape { mask, n, size }
}

impl KeyedPoseShape {
    /// Same silhouette within anti-aliasing: at most 3% of it differs.
    fn same(&self, other: &Self) -> bool {
        let diff = self
            .mask
            .iter()
            .zip(&other.mask)
            .filter(|(a, b)| a != b)
            .count();
        self.n > 50 && self.mask.len() == other.mask.len() && diff * 100 <= 3 * self.n.max(other.n)
    }
    /// Long side at least three times the short side.
    fn wide(&self) -> bool {
        self.n > 50 && self.size.0 > 3 * self.size.1
    }
    fn tall(&self) -> bool {
        self.n > 50 && self.size.1 > 3 * self.size.0
    }
    /// Turned 45 degrees: a square box.
    fn diagonal(&self) -> bool {
        self.n > 50 && self.size.0.abs_diff(self.size.1) <= 2
    }
}

/// Runs in the editor and in render workers. Notes each comparison (the only
/// reader of frame_current_final) in scans.txt and fails it while a file
/// fail_scan exists; registers properties whose getters note each read in
/// reads.txt, one more on cameras (shape_keys.txt) and a pointer whose group
/// notes each time it is made (made.txt).
const KEYED_POSE_HOOK: &str = r#"
import bpy, os
here = os.environ['BLENDER_USER_RESOURCES']
def note(name):
    with open(os.path.join(here, name), 'a') as f:
        f.write('1\n')
def read(value, name='reads.txt'):
    def get(self):
        note(name)
        return value
    return get
class KeyedPoseItem(bpy.types.PropertyGroup):
    name: bpy.props.StringProperty(get=read('x'))
    v: bpy.props.FloatProperty()
class KeyedPoseGroup(bpy.types.PropertyGroup):
    v: bpy.props.FloatProperty()
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        note('made.txt')
def register():
    bpy.utils.register_class(KeyedPoseItem)
    bpy.utils.register_class(KeyedPoseGroup)
    bpy.types.Object.kp_ptr = bpy.props.PointerProperty(type=KeyedPoseGroup)
    bpy.types.Camera.shape_keys = bpy.props.FloatProperty(get=read(1.0, 'shape_keys.txt'))
    bpy.types.Object.kp_read = bpy.props.FloatProperty(get=read(2.0), set=lambda self, v: None)
    bpy.types.Object.kp_items = bpy.props.CollectionProperty(type=KeyedPoseItem)
    base = bpy.types.Scene.__getattribute__
    def hook(self, name):
        if name == 'frame_current_final':
            note('scans.txt')
            if os.path.exists(os.path.join(here, 'fail_scan')):
                raise RuntimeError('forced failure')
        return base(self, name)
    bpy.types.Scene.__getattribute__ = hook
def unregister():
    pass
"#;

/// Server and headless Blender with an own, otherwise empty user folder
/// (default settings, also in render workers), and a new folder for this
/// run's files.
fn keyed_pose_session(tag: &str) -> (Mcp, std::path::PathBuf) {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bmcp_e2e_keyed_pose_{tag}_{}_{stamp}",
        std::process::id()
    ));
    let startup = dir.join("scripts").join("startup");
    std::fs::create_dir_all(&startup).expect("a new folder for this run");
    std::fs::write(startup.join("scan_hook.py"), KEYED_POSE_HOOK).unwrap();
    // Full exec: one test saves copies of the file to compare them.
    let mut mcp = Mcp::start_env(
        &["--exec", "full"],
        &[("BLENDER_USER_RESOURCES", dir.to_str().unwrap())],
    );
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    (mcp, dir)
}

/// Prints, per object, curves, keys, muted curves, NLA tracks and drivers.
const KEYED_POSE_PRELUDE_CURVES: &str = r#"
def report(n):
    ob = D.objects[n]
    ad = ob.animation_data
    if hasattr(ad, 'action_slot'):
        from bpy_extras import anim_utils
        b = anim_utils.action_get_channelbag_for_slot(ad.action, ad.action_slot)
    else:
        b = ad.action
    print('curves', n, len(b.fcurves), sum(len(f.keyframe_points) for f in b.fcurves), sum(f.mute for f in b.fcurves), len(ad.nla_tracks), len(ad.drivers))
"#;

/// Python shared by the scenes: an empty scene, a mesh maker and the curves
/// of an object's action in either action layout.
const KEYED_POSE_PRELUDE: &str = r#"
import bmesh, math
for o in list(D.objects):
    D.objects.remove(o)
sc = C.scene
sc.render.engine = 'BLENDER_WORKBENCH'
sc.frame_set(1)
def mesh(name):
    me = D.meshes.new(name)
    bm = bmesh.new()
    bmesh.ops.create_cube(bm, size=1.0)
    bm.to_mesh(me)
    bm.free()
    ob = D.objects.new(name, me)
    sc.collection.objects.link(ob)
    return ob
def bag(ob):
    ad = ob.animation_data
    if hasattr(ad, 'action_slot'):
        from bpy_extras import anim_utils
        return anim_utils.action_get_channelbag_for_slot(ad.action, ad.action_slot)
    return ad.action
def camera(name, x):
    cd = D.cameras.new(name)
    cd.type = 'ORTHO'
    cd.ortho_scale = 3.0
    cam = D.objects.new(name, cd)
    sc.collection.objects.link(cam)
    cam.location = (x, 0, 6)
    return cam
"#;

fn keyed_pose_wait_job(mcp: &mut Mcp, job_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut job = json!({});
    while Instant::now() < deadline {
        job = mcp
            .ok("render", json!({"action": "status", "job_id": job_id}))
            .data;
        if job["state"] != "running" {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    job
}

/// Named checks: `engine_*` record what Blender does and hold before and
/// after the change; the others are the warning's. All run, then the test
/// fails listing every failed name.
#[derive(Default)]
struct KeyedPoseChecks {
    passed: Vec<String>,
    failed: Vec<String>,
}

impl KeyedPoseChecks {
    fn check(&mut self, name: &str, ok: bool, detail: impl std::fmt::Display) {
        if ok {
            self.passed.push(name.into());
        } else {
            self.failed.push(format!("{name}: {detail}"));
        }
    }
    fn finish(self, test: &str) {
        println!(
            "KEYED_POSE_CHECKS {}",
            json!({"test": test, "passed": self.passed, "failed": self.failed})
        );
        assert!(self.failed.is_empty(), "failed checks: {:#?}", self.failed);
    }
}

#[test]
#[ignore = "needs Blender installed"]
fn render_keyed_pose_warns_when_keys_replace_an_unkeyed_pose() {
    let (mut mcp, dir) = keyed_pose_session("still");
    let png = |name: &str| dir.join(name).to_string_lossy().replace('\\', "/");
    let exec = |mcp: &mut Mcp, code: &str| mcp.ok("exec", json!({"code": code})).text;
    let mut c = KeyedPoseChecks::default();

    // A long thin bar seen from above: its keys hold it flat (0 degrees).
    // Off camera: a shape key (a datablock other than the object), a muted
    // curve and a change too small to matter; an object with NLA tracks and
    // a curve on a text property cannot be compared and say so.
    let scene = r#"
bar = mesh('Bar')
bar.scale = (2.0, 0.2, 0.2)
cd = D.cameras.new('Cam')
cd.type = 'ORTHO'
cd.ortho_scale = 3.0
cam = D.objects.new('Cam', cd)
sc.collection.objects.link(cam)
cam.location = (0, 0, 5)
sc.camera = cam
bar.keyframe_insert('rotation_euler', index=2, frame=1)
bar.keyframe_insert('rotation_euler', index=2, frame=10)
aux = mesh('Aux')
aux.location = (100.0, 0.0, 0.0)
aux.shape_key_add(name='Basis')
lift = aux.shape_key_add(name='Lift')
lift.value = 0.0
lift.keyframe_insert('value', frame=1)
aux.keyframe_insert('location', index=0, frame=1)
aux.keyframe_insert('scale', index=0, frame=1)
aux.pass_index = 2
aux.keyframe_insert('pass_index', frame=1)
aux.keyframe_insert('hide_render', frame=1)
bag(aux).fcurves.find('location', index=0).mute = True
mode = bag(aux).fcurves.new('rotation_mode')
mode.keyframe_points.insert(1, 0.0)
nla = D.objects.new('Nla', None)
sc.collection.objects.link(nla)
nla.location = (200.0, 0.0, 0.0)
nla.keyframe_insert('location', index=1, frame=1)
track = nla.animation_data.nla_tracks.new()
track.strips.new('hold', 1, nla.animation_data.action)
sc.frame_set(1)
"#;
    exec(&mut mcp, &format!("{KEYED_POSE_PRELUDE}{scene}"));
    let still = |mcp: &mut Mcp, name: &str| {
        mcp.ok(
            "render",
            json!({"engine": "WORKBENCH", "resolution": [64, 64], "preview_size": 0,
                   "file_format": "png", "output": png(name)}),
        )
    };
    let warned = |o: &Outcome| o.text.contains("keyed animation");

    // Keyed baseline: nothing to warn about, and what could not be compared
    // is listed, not left out.
    let base = still(&mut mcp, "base.png");
    let pose = base.data["keyed_pose"].clone();
    c.check("base_not_warned", !warned(&base), &base.text);
    c.check("base_frame", pose["frame"] == json!(1.0), &pose);
    c.check("base_differs_empty", pose["differs"] == json!([]), &pose);
    c.check("base_complete", pose["complete"] == json!(true), &pose);
    c.check("base_muted_count", pose["muted"] == json!(1), &pose);
    // Bar rotation z; Aux scale x, pass index, render visibility; the shape
    // key: compared values.
    c.check("base_checked_count", pose["checked"] == json!(5), &pose);
    let unchecked = pose["unchecked"].as_array().cloned().unwrap_or_default();
    c.check("base_unchecked_count", unchecked.len() == 2, &pose);
    let reason = |u: &Value, part: &str| u["reason"].as_str().is_some_and(|r| r.contains(part));
    c.check(
        "base_unchecked_nla",
        unchecked
            .iter()
            .any(|u| u["id"] == "Nla" && reason(u, "NLA")),
        &pose,
    );
    c.check(
        "base_unchecked_summary",
        base.text.contains(
            "2 animated channel(s) or datablock(s) could not be compared with their keys",
        ),
        &base.text,
    );
    c.check(
        "base_unchecked_text_property",
        unchecked.iter().any(|u| {
            u["id"] == "Aux" && u["data_path"] == "rotation_mode" && reason(u, "not a number")
        }),
        &pose,
    );

    // Unkeyed changes: the bar turned 45 degrees, the shape key fully on, an
    // integer and a boolean, a muted channel and a 1e-5 change. Inspection
    // (the evaluated scene) shows the turned bar.
    exec(
        &mut mcp,
        "import math\nb = D.objects['Bar']\nb.rotation_euler[2] = math.radians(45)\na = D.objects['Aux']\na.data.shape_keys.key_blocks['Lift'].value = 1.0\na.location[0] = 101.0\na.scale[0] = 1.00001\na.pass_index = 3\na.hide_render = True",
    );
    let inspected = exec(
        &mut mcp,
        "print('m00', round(D.objects['Bar'].evaluated_get(C.evaluated_depsgraph_get()).matrix_world[0][0], 4))",
    );
    c.check(
        "engine_inspection_shows_override",
        inspected.contains("m00 1.4142"),
        &inspected,
    );
    let over = still(&mut mcp, "override.png");
    c.check("override_warned", warned(&over), &over.text);
    c.check(
        "override_text_bar",
        over.text.contains(
            "Object \"Bar\": rotation_euler[2] is 0.785 here, but its keyed animation gives 0 at frame 1",
        ),
        &over.text,
    );
    c.check(
        "override_text_shape_key",
        over.text
            .contains("Key \"Key\" (object \"Aux\"): key_blocks[\"Lift\"].value is 1 here"),
        &over.text,
    );
    let differs = over.data["keyed_pose"]["differs"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    c.check(
        "override_text_int_and_bool",
        over.text.contains(
            "Object \"Aux\": pass_index is 3 here, but its keyed animation gives 2 at frame 1",
        ) && over.text.contains(
            "Object \"Aux\": hide_render is True here, but its keyed animation gives False at frame 1",
        ),
        &over.text,
    );
    c.check(
        "override_differs_count",
        differs.len() == 4,
        format!("{differs:?}"),
    );
    let by_id = |id: &str| {
        differs
            .iter()
            .find(|d| d["id"] == id)
            .cloned()
            .unwrap_or(Value::Null)
    };
    let bar = by_id("Bar");
    c.check(
        "override_bar_fields",
        (
            &bar["id_type"],
            &bar["objects"],
            &bar["data_path"],
            &bar["index"],
            &bar["frame"],
        ) == (
            &json!("OBJECT"),
            &json!(["Bar"]),
            &json!("rotation_euler"),
            &json!(2),
            &json!(1.0),
        ) && bar["keyed"] == json!(0.0)
            && bar["current"]
                .as_f64()
                .is_some_and(|v| (v - std::f64::consts::FRAC_PI_4).abs() < 1e-5),
        &bar,
    );
    let key = by_id("Key");
    c.check(
        "override_shape_key_fields",
        (
            &key["id_type"],
            &key["objects"],
            &key["data_path"],
            &key["current"],
            &key["keyed"],
        ) == (
            &json!("KEY"),
            &json!(["Aux"]),
            &json!("key_blocks[\"Lift\"].value"),
            &json!(1.0),
            &json!(0.0),
        ),
        &key,
    );
    c.check(
        "override_muted_and_tiny_not_flagged",
        !over.text.contains("location[0]") && !over.text.contains("scale[0]"),
        &over.text,
    );
    // Independent of the warning: the render shows the keyed (flat) bar, and
    // Blender put the keyed value back into the property.
    let base_shape = keyed_pose_silhouette(&dir.join("base.png"));
    let over_shape = keyed_pose_silhouette(&dir.join("override.png"));
    c.check("engine_bar_in_view", base_shape.wide(), base_shape.n);
    c.check(
        "engine_override_render_equals_keyed_baseline",
        base_shape.same(&over_shape),
        format!("{:?} vs {:?}", base_shape.size, over_shape.size),
    );
    let after = exec(
        &mut mcp,
        "print('rot_z', round(D.objects['Bar'].rotation_euler[2], 4))",
    );
    c.check(
        "engine_render_puts_keyed_value_back",
        after.contains("rot_z 0.0"),
        &after,
    );

    // Keyed control: the same turn, keyed, renders turned and is not flagged.
    exec(
        &mut mcp,
        "import math\nb = D.objects['Bar']\nb.rotation_euler[2] = math.radians(45)\nb.keyframe_insert('rotation_euler', index=2, frame=1)\nk = D.objects['Aux'].data.shape_keys.key_blocks['Lift']\nk.value = 1.0\nk.keyframe_insert('value', frame=1)",
    );
    let keyed = still(&mut mcp, "keyed.png");
    c.check("keyed_not_warned", !warned(&keyed), &keyed.text);
    c.check(
        "keyed_differs_empty",
        keyed.data["keyed_pose"]["differs"] == json!([]),
        &keyed.data,
    );
    let keyed_shape = keyed_pose_silhouette(&dir.join("keyed.png"));
    c.check(
        "engine_keyed_turn_renders_turned",
        keyed_shape.diagonal() && !keyed_shape.same(&base_shape),
        format!("flat {:?}, turned {:?}", base_shape.size, keyed_shape.size),
    );

    // An error inside the comparison is said; the render goes ahead.
    exec(&mut mcp, "D.objects['Bar'].rotation_euler[2] = 0.0");
    std::fs::write(dir.join("fail_scan"), "").unwrap();
    let failed = mcp.call(
        "render",
        json!({"engine": "WORKBENCH", "resolution": [64, 64], "preview_size": 0,
               "file_format": "png", "output": png("failed.png")}),
    );
    c.check(
        "scan_error_does_not_stop_the_render",
        !failed.error
            && dir.join("failed.png").is_file()
            && failed.data["keyed_pose"].is_null()
            && failed.data["warnings"].as_array().is_some_and(|w| {
                w.len() == 1
                    && w[0].as_str().is_some_and(|w| {
                        w.contains("could not check for unkeyed changes")
                            && w.contains("forced failure")
                    })
            }),
        &failed.text,
    );
    std::fs::remove_file(dir.join("fail_scan")).unwrap();

    // Animations and background jobs warn too.
    exec(&mut mcp, "D.objects['Bar'].rotation_euler[2] = 0.0");
    let frames = mcp.ok(
        "render",
        json!({"engine": "WORKBENCH", "resolution": [64, 64], "preview_size": 0,
               "frames": [1, 1, 1], "output": png("frames_")}),
    );
    c.check(
        "frames_warned",
        frames.text.contains(
            "Object \"Bar\": rotation_euler[2] is 0 here, but its keyed animation gives 0.785 at frame 1",
        ),
        &frames.text,
    );

    // With skip_existing a verified file may be kept: the text and the
    // effect say what a new render would do. A kept still, a range with one
    // kept frame, then a job.
    for (name, args) in [
        ("still", json!({"output": png("keyed.png")})),
        (
            "range",
            json!({"output": png("frames_"), "frames": [1, 2, 1]}),
        ),
    ] {
        exec(&mut mcp, "D.objects['Bar'].rotation_euler[2] = 0.0");
        let mut a = json!({"engine": "WORKBENCH", "resolution": [64, 64], "preview_size": 0,
                           "file_format": "png", "skip_existing": true});
        a.as_object_mut()
            .unwrap()
            .extend(args.as_object().unwrap().clone());
        let kept = mcp.ok("render", a);
        c.check(
            &format!("skip_existing_{name}_is_conditional"),
            kept.text.to_lowercase().contains("skipped")
                && kept.text.contains("a new render would use the keyed value")
                && !kept.text.contains("the render uses")
                && kept.data["keyed_pose"]["differs"][0]["effect"] == "would_render_keyed",
            format!("{} {}", kept.text, kept.data["keyed_pose"]["differs"]),
        );
    }
    exec(&mut mcp, "D.objects['Bar'].rotation_euler[2] = 0.0");
    let noted = |file: &str| {
        std::fs::read_to_string(dir.join(file))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let scans_before = noted("scans.txt");
    let started = mcp.ok(
        "render",
        json!({"action": "start", "engine": "WORKBENCH", "resolution": [64, 64],
               "file_format": "png", "skip_existing": true, "output": png("job.png")}),
    );
    c.check(
        "job_start_warned",
        started.data["warnings"]
            .to_string()
            .contains("Object \\\"Bar\\\": rotation_euler[2] is 0 here"),
        &started.data,
    );
    let job_id = started.data["job_id"].as_str().expect("job_id").to_string();
    let job = keyed_pose_wait_job(&mut mcp, &job_id);
    c.check("engine_job_succeeded", job["state"] == "succeeded", &job);
    c.check(
        "job_warned",
        job["warnings"].as_array().is_some_and(|w| {
            w.iter().any(|w| {
                w.as_str()
                    .is_some_and(|w| w.contains("Object \"Bar\": rotation_euler[2] is 0 here"))
            })
        }),
        &job,
    );
    let compared = noted("scans.txt") - scans_before;
    c.check("job_compares_once", compared == 1, compared);
    let job_text = job["warnings"].to_string();
    c.check(
        "job_text_is_conditional",
        job_text.contains("a new render would use the keyed value")
            && !job_text.contains("the render uses"),
        &job_text,
    );
    c.check(
        "job_text_names_no_missing_field",
        job_text.contains("could not be compared with their keys")
            && !job_text.contains("keyed_pose"),
        &job_text,
    );
    let job_shape = keyed_pose_silhouette(&dir.join("job.png"));
    c.check(
        "engine_job_renders_keyed_turn",
        job_shape.same(&keyed_shape),
        format!("{:?}", job_shape.size),
    );

    // Nothing was keyed, cleared or muted by the checks.
    let curves = exec(
        &mut mcp,
        &format!("{KEYED_POSE_PRELUDE_CURVES}for n in ('Bar', 'Aux', 'Nla'):\n    report(n)"),
    );
    c.check(
        "animation_untouched",
        curves.contains("curves Bar 1 2 0 0 0")
            && curves.contains("curves Aux 5 5 1 0 0")
            && curves.contains("curves Nla 1 1 0 1 0"),
        &curves,
    );

    // Values as Blender applies them, in a new scene: clamped to the range of
    // a built-in and a shape key value; a custom property's limits are not
    // read, and the text says so; a curve without keys is skipped unless a
    // modifier gives it values.
    let scene = r#"
e = mesh('Edge')
e['p'] = 1.0
e.id_properties_ui('p').update(min=0.0, max=2.0)
e.shape_key_add(name='Basis')
k = e.shape_key_add(name='K')
k.slider_max = 3.0
def key(owner, path, y, index=-1):
    owner.keyframe_insert(path, index=index, frame=1)
    f = bag(owner).fcurves.find(path, index=max(index, 0))
    f.keyframe_points[0].co.y = y
    f.update()
    return f
key(e, 'pass_index', -4)
key(e, '["p"]', 9)
key(k.id_data, 'key_blocks["K"].value', 5)
key(e, 'location', 0, 1).keyframe_points.clear()
f = key(e, 'location', 0, 2)
f.keyframe_points.clear()
f.modifiers.new('GENERATOR')
e.kp_items.add()
key(e, 'kp_read', 2)
key(e, 'kp_items[0].v', 0).data_path = 'kp_items["x"].v'
key(e, 'kp_ptr.v', 0)
sc.frame_set(1)
e.location = (0.0, 5.0, 7.0)
sc.camera = camera('Cam', 0.0)
"#;
    exec(&mut mcp, &format!("{KEYED_POSE_PRELUDE}{scene}"));
    let edge = still(&mut mcp, "edge.png");
    let differs = edge.data["keyed_pose"]["differs"].to_string();
    c.check(
        "keyed_values_are_clamped",
        !["pass_index", "key_blocks"]
            .iter()
            .any(|p| differs.contains(p))
            && edge.data["keyed_pose"]["checked"] == json!(4),
        &edge.data["keyed_pose"],
    );
    c.check(
        "custom_property_text_says_limits_are_not_applied",
        edge.text.contains(
            "[\"p\"] is 2 here, but its keyed animation gives 9 at frame 1, before any limit set on this custom property; the render uses",
        ),
        &edge.text,
    );
    c.check(
        "empty_curve_is_skipped",
        !edge.text.contains("location[1]"),
        &edge.text,
    );
    c.check(
        "curve_with_only_a_modifier_is_compared",
        edge.text
            .contains("location[2] is 7 here, but its keyed animation gives 1 at"),
        &edge.text,
    );
    let applied = exec(
        &mut mcp,
        "e = D.objects['Edge']\nprint('applied', e.pass_index, e['p'], e.data.shape_keys.key_blocks['K'].value, *e.location)",
    );
    c.check(
        "engine_applies_clamped_and_skips_empty",
        applied.contains("applied 0 2.0 3.0 0.0 5.0 1.0"),
        &applied,
    );

    // Registered properties can run Python when read, also to find an item
    // by name: a refused render, which evaluates nothing, must not run it.
    c.check(
        "registered_properties_are_unchecked",
        edge.text.contains("3 x runtime property"),
        &edge.text,
    );
    let reads_before = noted("reads.txt");
    let refused = mcp.call("render", json!({"engine": "NOPE"}));
    let reads = noted("reads.txt") - reads_before;
    c.check(
        "refused_render_runs_no_getter",
        refused.error && reads_before > 0 && reads == 0,
        format!("{reads} read(s), {reads_before} before"),
    );
    // Nor look into a registered pointer (which makes its group), read a
    // property registered under a name other types have built in, or create
    // UI data for a custom property. After each, the same is done on purpose
    // to show that it would have been seen.
    exec(
        &mut mcp,
        "e = D.objects['Edge']\ne['raw'] = 3.0\ne.keyframe_insert('[\"raw\"]', frame=1)",
    );
    let save = |mcp: &mut Mcp, name: &str| {
        let path = dir.join(name);
        let code = format!(
            "bpy.ops.wm.save_as_mainfile(filepath={:?}, copy=True, compress=False)",
            path.to_str().unwrap()
        );
        exec(mcp, &code);
        std::fs::metadata(&path).unwrap().len()
    };
    let size = save(&mut mcp, "before.blend");
    let (made, shape_keys) = (noted("made.txt"), noted("shape_keys.txt"));
    let refused = mcp.call("render", json!({"engine": "NOPE"}));
    let made_by_scan = noted("made.txt") - made;
    let shape_keys_by_scan = noted("shape_keys.txt") - shape_keys;
    let size_after = save(&mut mcp, "after.blend");
    let (made, shape_keys) = (noted("made.txt"), noted("shape_keys.txt"));
    exec(
        &mut mcp,
        "e = D.objects['Edge']\ne.kp_ptr.v\nsc = C.scene.camera.data.shape_keys\ne.id_properties_ui('raw').as_dict()",
    );
    let (made, shape_keys) = (
        noted("made.txt") - made,
        noted("shape_keys.txt") - shape_keys,
    );
    let size_with_ui = save(&mut mcp, "ui.blend");
    c.check(
        "refused_render_makes_no_registered_group",
        refused.error && made_by_scan == 0 && made > 0,
        format!("{made_by_scan} made by the render, {made} on purpose"),
    );
    c.check(
        "refused_render_reads_no_registered_shape_keys",
        refused.error && shape_keys_by_scan == 0 && shape_keys > 0,
        format!("{shape_keys_by_scan} read(s) by the render, {shape_keys} on purpose"),
    );
    c.check(
        "refused_render_creates_no_ui_data",
        refused.error && size_after == size && size_with_ui > size,
        format!("{size} bytes before, {size_after} after, {size_with_ui} with UI data"),
    );
    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
    c.finish("still");
}

#[test]
#[ignore = "needs Blender installed"]
fn render_keyed_pose_follows_frames_drivers_bones_and_viewpoints() {
    let (mut mcp, dir) = keyed_pose_session("frames");
    let png = |name: &str| dir.join(name).to_string_lossy().replace('\\', "/");
    let exec = |mcp: &mut Mcp, code: &str| mcp.ok("exec", json!({"code": code})).text;
    let mut c = KeyedPoseChecks::default();

    // The bar is keyed flat at frame 1 and upright (90 degrees) at frame 10.
    // A rig at x=50 holds a bar on its bone, seen by RigCam. Off camera: an
    // empty keyed and driven on location x (keyed only on y), one whose NLA
    // track is muted, and one with ten keyed custom properties.
    let scene = r#"
bar = mesh('Bar')
bar.scale = (2.0, 0.2, 0.2)
cam = camera('Cam', 0.0)
sc.camera = cam
cam.keyframe_insert('location', index=2, frame=1)
bar.keyframe_insert('rotation_euler', index=2, frame=1)
bar.rotation_euler[2] = math.pi / 2
bar.keyframe_insert('rotation_euler', index=2, frame=10)
drv = D.objects.new('Drv', None)
sc.collection.objects.link(drv)
drv.location = (300.0, 0.0, 0.0)
drv.keyframe_insert('location', index=0, frame=1)
drv.keyframe_insert('location', index=1, frame=1)
drv.driver_add('location', 0).driver.expression = '305.0'
nm = D.objects.new('NlaMuted', None)
sc.collection.objects.link(nm)
nm.location = (400.0, 0.0, 0.0)
nm.keyframe_insert('location', index=2, frame=1)
track = nm.animation_data.nla_tracks.new()
track.strips.new('hold', 1, nm.animation_data.action)
track.mute = True
many = D.objects.new('Many', None)
sc.collection.objects.link(many)
many.location = (500.0, 0.0, 0.0)
for i in range(10):
    many['p%d' % i] = 0.0
    many.keyframe_insert('["p%d"]' % i, frame=1)
arm = D.armatures.new('Rig')
rig = D.objects.new('Rig', arm)
sc.collection.objects.link(rig)
rig.location = (50.0, 0.0, 0.0)
C.view_layer.objects.active = rig
bpy.ops.object.mode_set(mode='EDIT')
bone = arm.edit_bones.new('Bone')
bone.head = (0.0, 0.0, 0.0)
bone.tail = (0.0, 0.0, 1.0)
bpy.ops.object.mode_set(mode='OBJECT')
pb = rig.pose.bones['Bone']
pb.rotation_mode = 'XYZ'
pb.keyframe_insert('rotation_euler', index=1, frame=1)
held = mesh('Held')
held.scale = (2.0, 0.2, 0.2)
held.parent = rig
held.parent_type = 'BONE'
held.parent_bone = 'Bone'
camera('RigCam', 50.0)
sc.frame_set(1)
print('scene ready', len(D.objects))
"#;
    let ready = exec(&mut mcp, &format!("{KEYED_POSE_PRELUDE}{scene}"));
    c.check("scene_ready", ready.contains("scene ready 8"), &ready);
    mcp.ok(
        "stage",
        json!({"viewpoint_action": "save", "viewpoint": "Top"}),
    );
    let render = |mcp: &mut Mcp, extra: Value| {
        let mut args = json!({"engine": "WORKBENCH", "resolution": [64, 64],
                              "preview_size": 0, "file_format": "png"});
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        mcp.ok("render", args)
    };
    let claims = |o: &Outcome| o.text.contains("the render uses the keyed value");
    let bar_turn = |mcp: &mut Mcp, deg: &str| {
        exec(
            mcp,
            &format!("D.objects['Bar'].rotation_euler[2] = math.radians({deg})"),
        )
    };
    let read = |mcp: &mut Mcp, expr: &str| exec(mcp, &format!("print('value', {expr})"));

    // Keyed references, nothing edited: frame 1 flat, frame 10 upright.
    let base = render(&mut mcp, json!({"output": png("ref1.png")}));
    let pose = base.data["keyed_pose"].clone();
    c.check("base_no_claim", !claims(&base), &base.text);
    c.check("base_differs_empty", pose["differs"] == json!([]), &pose);
    // Bar, Cam, Drv y, NlaMuted (muted track), Many x10, the pose bone.
    c.check("base_checked_count", pose["checked"] == json!(15), &pose);
    c.check("base_driven_count", pose["driven"] == json!(1), &pose);
    c.check(
        "base_driver_unchecked",
        pose["unchecked"].as_array().is_some_and(|u| {
            u.len() == 1
                && u[0]["id"] == "Drv"
                && u[0]["data_path"] == "location"
                && u[0]["index"] == json!(0)
                && u[0]["reason"]
                    .as_str()
                    .is_some_and(|r| r.contains("driver"))
        }),
        &pose,
    );
    c.check(
        "base_coverage_reported",
        pose["complete"] == json!(true) && pose["covered"] == json!(false),
        &pose,
    );
    render(&mut mcp, json!({"frame": 10, "output": png("ref10.png")}));
    let ref1 = keyed_pose_silhouette(&dir.join("ref1.png"));
    let ref10 = keyed_pose_silhouette(&dir.join("ref10.png"));
    c.check(
        "engine_keys_flat_then_upright",
        ref1.wide() && ref10.tall(),
        format!("{:?} {:?}", ref1.size, ref10.size),
    );

    // An unkeyed 45 degree turn at frame 1, rendered at frame 10: the
    // render shows frame 10's keys and Blender resets the edit. That is the
    // frame asked for, not the keys replacing the pose being rendered.
    bar_turn(&mut mcp, "45");
    let f10 = render(&mut mcp, json!({"frame": 10, "output": png("f10.png")}));
    c.check("frame10_no_claim", !claims(&f10), &f10.text);
    c.check(
        "frame10_reset_text",
        f10.text.contains(
            "Object \"Bar\": rotation_euler[2] is 0.785 at frame 1 without a key (its keys give 0 there); rendering frame 10 uses the keys there (1.571), not this edit",
        ),
        &f10.text,
    );
    let d = f10.data["keyed_pose"]["differs"]
        .as_array()
        .and_then(|d| d.iter().find(|d| d["id"] == "Bar").cloned())
        .unwrap_or(Value::Null);
    c.check(
        "frame10_fields",
        d["effect"] == "not_rendered"
            && d["render_frame"] == json!(10)
            && d["frame"] == json!(1.0)
            && d["keyed_at_render"]
                .as_f64()
                .is_some_and(|k| (k - std::f64::consts::FRAC_PI_2).abs() < 1e-4),
        &d,
    );
    let f10_shape = keyed_pose_silhouette(&dir.join("f10.png"));
    c.check(
        "engine_frame10_renders_its_keys",
        f10_shape.same(&ref10),
        format!("{:?}", f10_shape.size),
    );
    let after = read(
        &mut mcp,
        "C.scene.frame_current, round(D.objects['Bar'].rotation_euler[2], 4)",
    );
    c.check(
        "engine_other_frame_resets_edit",
        after.contains("value 1 0.0"),
        &after,
    );

    // The edit already matches frame 10: nothing is said about frame 1's
    // keys replacing what is rendered.
    bar_turn(&mut mcp, "90");
    let ahead = render(&mut mcp, json!({"frame": 10, "output": png("ahead.png")}));
    c.check("frame_ahead_no_claim", !claims(&ahead), &ahead.text);
    c.check(
        "frame_ahead_reset_text",
        ahead
            .text
            .contains("rendering frame 10 uses the keys there (1.571), not this edit"),
        &ahead.text,
    );

    // Ranges: without the current frame the edit is reset; with it, frame 1
    // renders the keyed value.
    bar_turn(&mut mcp, "45");
    let later = render(
        &mut mcp,
        json!({"frames": [10, 11, 1], "output": png("later_")}),
    );
    c.check(
        "range_later_reset_text",
        !claims(&later)
            && later
                .text
                .contains("rendering frames 10-11 uses the keys of each frame, not this edit"),
        &later.text,
    );
    bar_turn(&mut mcp, "45");
    let from1 = render(
        &mut mcp,
        json!({"frames": [1, 2, 1], "output": png("from1_")}),
    );
    c.check(
        "range_with_current_claims",
        from1.text.contains(
            "Object \"Bar\": rotation_euler[2] is 0.785 here, but its keyed animation gives 0 at frame 1; the render uses the keyed value",
        ),
        &from1.text,
    );
    let from1_shape = keyed_pose_silhouette(&dir.join("from1_0001.png"));
    c.check(
        "engine_range_frame1_renders_keys",
        from1_shape.same(&ref1),
        format!("{:?}", from1_shape.size),
    );

    // Drivers win over keys; a muted NLA track adds nothing; many changes
    // are listed eight at a time.
    exec(
        &mut mcp,
        "d = D.objects['Drv']\nd.location[0] = 3.0\nd.location[1] = 7.0\nD.objects['NlaMuted'].location[2] = 9.0\nm = D.objects['Many']\nfor i in range(10):\n    m['p%d' % i] = 1.0",
    );
    let many = render(&mut mcp, json!({"output": png("many.png")}));
    c.check(
        "driver_channel_not_flagged",
        !many.text.contains("location[0] is 3"),
        &many.text,
    );
    c.check(
        "driver_other_index_flagged",
        many.text.contains(
            "Object \"Drv\": location[1] is 7 here, but its keyed animation gives 0 at frame 1",
        ),
        &many.text,
    );
    c.check(
        "muted_nla_track_compared",
        many.text
            .contains("Object \"NlaMuted\": location[2] is 9 here")
            || many.data["keyed_pose"]["differs"]
                .as_array()
                .is_some_and(|d| d.iter().any(|d| d["id"] == "NlaMuted")),
        &many.data["keyed_pose"],
    );
    c.check(
        "many_overflow_line",
        many.data["keyed_pose"]["differs_total"] == json!(12)
            && many
                .text
                .contains("4 more unkeyed changes differ from their keys")
            && many.text.matches("but its keyed animation gives").count() == 8,
        &many.text,
    );
    let driven = read(&mut mcp, "round(D.objects['Drv'].location[0], 3)");
    c.check(
        "engine_driver_controls_value",
        driven.contains("value 305.0"),
        &driven,
    );

    // A pose bone: the unkeyed turn is not rendered, the keyed one is.
    let rig_ref = render(
        &mut mcp,
        json!({"camera": "RigCam", "output": png("rig_ref.png")}),
    );
    c.check("rig_ref_no_claim", !claims(&rig_ref), &rig_ref.text);
    exec(
        &mut mcp,
        "D.objects['Rig'].pose.bones['Bone'].rotation_euler[1] = math.radians(45)",
    );
    let rig = render(
        &mut mcp,
        json!({"camera": "RigCam", "output": png("rig_edit.png")}),
    );
    c.check(
        "pose_bone_text",
        rig.text.contains(
            "Object \"Rig\": pose.bones[\"Bone\"].rotation_euler[1] is 0.785 here, but its keyed animation gives 0 at frame 1",
        ),
        &rig.text,
    );
    let rig_ref_shape = keyed_pose_silhouette(&dir.join("rig_ref.png"));
    let rig_shape = keyed_pose_silhouette(&dir.join("rig_edit.png"));
    c.check(
        "engine_pose_bone_edit_not_rendered",
        (rig_ref_shape.wide() || rig_ref_shape.tall()) && rig_shape.same(&rig_ref_shape),
        format!("{:?} {:?}", rig_ref_shape.size, rig_shape.size),
    );
    exec(
        &mut mcp,
        "pb = D.objects['Rig'].pose.bones['Bone']\npb.rotation_euler[1] = math.radians(45)\npb.keyframe_insert('rotation_euler', index=1, frame=1)",
    );
    let rig_keyed = render(
        &mut mcp,
        json!({"camera": "RigCam", "output": png("rig_keyed.png")}),
    );
    c.check(
        "pose_bone_keyed_not_flagged",
        !rig_keyed.text.contains("pose.bones"),
        &rig_keyed.text,
    );
    let rig_keyed_shape = keyed_pose_silhouette(&dir.join("rig_keyed.png"));
    c.check(
        "engine_pose_bone_keyed_renders_turned",
        rig_keyed_shape.diagonal(),
        format!("{:?}", rig_keyed_shape.size),
    );

    // A viewpoint detaches its camera's keys: an unkeyed camera move is not
    // replaced there, but is in a plain render from the camera.
    exec(&mut mcp, "D.objects['Cam'].location[2] = 7.0");
    let plain = render(&mut mcp, json!({"output": png("cam.png")}));
    c.check(
        "camera_edit_flagged",
        plain.text.contains("Object \"Cam\": location[2] is 7 here"),
        &plain.text,
    );
    exec(&mut mcp, "D.objects['Cam'].location[2] = 7.0");
    let vp = render(
        &mut mcp,
        json!({"viewpoints": ["Top"], "output": png("vp")}),
    );
    c.check(
        "viewpoint_camera_not_flagged",
        !vp.text.contains("Object \"Cam\"")
            && vp.data["keyed_pose"]["viewpoint_cameras"] == json!(["Cam"])
            && vp.data["keyed_pose"]["unchecked"]
                .as_array()
                .is_some_and(|u| {
                    u.iter()
                        .any(|u| u["id"] == "Cam" && u["code"] == "viewpoint camera")
                }),
        format!("{} {}", vp.text, vp.data["keyed_pose"]),
    );

    // A background job at frame 10 says the same as the blocking render.
    exec(&mut mcp, "C.scene.frame_set(1)");
    bar_turn(&mut mcp, "45");
    let started = mcp.ok(
        "render",
        json!({"action": "start", "engine": "WORKBENCH", "resolution": [64, 64],
               "frame": 10, "file_format": "png", "output": png("job10.png")}),
    );
    c.check(
        "job_start_frame10_text",
        started.data["warnings"]
            .to_string()
            .contains("rendering frame 10 uses the keys there (1.571), not this edit"),
        &started.data,
    );
    let job_id = started.data["job_id"].as_str().expect("job_id").to_string();
    let job = keyed_pose_wait_job(&mut mcp, &job_id);
    let job_text = job["warnings"].to_string();
    c.check(
        "job_frame10_reset_text",
        job_text.contains("rendering frame 10 uses the keys there (1.571), not this edit")
            && !job_text.contains("the render uses the keyed value")
            && !job_text.contains("reset in the scene"),
        &job,
    );
    let job_shape = keyed_pose_silhouette(&dir.join("job10.png"));
    c.check(
        "engine_job_frame10_renders_its_keys",
        job["state"] == "succeeded" && job_shape.same(&ref10),
        format!("{} {:?}", job["state"], job_shape.size),
    );

    // Bounded reports: a shape key shared by 2000 objects names eight of
    // them, and 302 differences (the job's unkeyed turn of the bar, the
    // shape key, 300 properties) keep 200 entries with the total.
    exec(
        &mut mcp,
        r#"
import bmesh
me = D.meshes.new('Shared')
bm = bmesh.new()
bmesh.ops.create_cube(bm, size=1.0)
bm.to_mesh(me)
bm.free()
users = []
for i in range(2000):
    o = D.objects.new('S%04d' % i, me)
    o.location = (1000.0, 0.0, 0.0)
    C.scene.collection.objects.link(o)
    users.append(o)
users[0].shape_key_add(name='Basis')
k = users[0].shape_key_add(name='K')
k.value = 0.0
k.keyframe_insert('value', frame=1)
big = D.objects.new('Big', None)
C.scene.collection.objects.link(big)
big.location = (2000.0, 0.0, 0.0)
for i in range(300):
    big['q%d' % i] = 0.0
    big.keyframe_insert('["q%d"]' % i, frame=1)
k.value = 1.0
for i in range(300):
    big['q%d' % i] = 1.0
"#,
    );
    let stress = render(&mut mcp, json!({"output": png("stress.png")}));
    let kp = &stress.data["keyed_pose"];
    let differs = kp["differs"].as_array().cloned().unwrap_or_default();
    let shared = differs
        .iter()
        .find(|d| d["id_type"] == "KEY")
        .cloned()
        .unwrap_or(Value::Null);
    c.check(
        "stress_entries_capped",
        kp["differs_total"] == json!(302) && differs.len() == 200,
        format!("{} {}", kp["differs_total"], differs.len()),
    );
    c.check(
        "stress_users_capped",
        shared["object_count"] == json!(2000)
            && shared["objects"].as_array().is_some_and(|o| o.len() == 8)
            && stress
                .text
                .contains("\"S0007\" and 1992 more): key_blocks[\"K\"].value is 1 here"),
        format!("{shared} {}", stress.text),
    );
    c.check(
        "stress_overflow_line",
        stress
            .text
            .contains("294 more unkeyed changes differ from their keys"),
        &stress.text,
    );

    // Nothing was cleared or muted by the checks (the bone key at frame 1
    // was replaced by the keyed control, not added).
    let curves = exec(
        &mut mcp,
        &format!(
            "{KEYED_POSE_PRELUDE_CURVES}for n in ('Bar', 'Cam', 'Drv', 'NlaMuted', 'Many', 'Rig'):\n    report(n)"
        ),
    );
    c.check(
        "animation_untouched",
        [
            "curves Bar 1 2 0 0 0",
            "curves Cam 1 1 0 0 0",
            "curves Drv 2 2 0 0 1",
            "curves NlaMuted 1 1 0 1 0",
            "curves Many 10 10 0 0 0",
            "curves Rig 1 1 0 0 0",
        ]
        .iter()
        .all(|l| curves.contains(l)),
        &curves,
    );
    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
    c.finish("frames");
}

#[test]
#[ignore = "needs Blender installed"]
fn render_keyed_pose_maps_time_and_reports_what_it_cannot_compare() {
    let (mut mcp, dir) = keyed_pose_session("mapped");
    let png = |name: &str| dir.join(name).to_string_lossy().replace('\\', "/");
    let exec = |mcp: &mut Mcp, code: &str| mcp.ok("exec", json!({"code": code})).text;
    let mut c = KeyedPoseChecks::default();

    // The bar is keyed flat at frame 1 and upright at frame 10. Off camera:
    // an empty whose action was pushed down to an NLA strip (no active
    // action), and a second camera object sharing the camera's data, whose
    // lens is keyed.
    let scene = r#"
bar = mesh('Bar')
bar.scale = (2.0, 0.2, 0.2)
cam = camera('Cam', 0.0)
sc.camera = cam
cam.keyframe_insert('location', index=2, frame=1)
bar.keyframe_insert('rotation_euler', index=2, frame=1)
bar.rotation_euler[2] = math.pi / 2
bar.keyframe_insert('rotation_euler', index=2, frame=10)
pushed = D.objects.new('Pushed', None)
sc.collection.objects.link(pushed)
pushed.location = (300.0, 3.0, 0.0)
pushed.keyframe_insert('location', index=1, frame=1)
ad = pushed.animation_data
ad.nla_tracks.new().strips.new('pushed', 1, ad.action)
ad.action = None
twin = D.objects.new('Cam2', cam.data)
sc.collection.objects.link(twin)
twin.location = (400.0, 0.0, 6.0)
cam.data.keyframe_insert('lens', frame=1)
sc.frame_set(1)
print('scene ready', len(D.objects))
"#;
    let ready = exec(&mut mcp, &format!("{KEYED_POSE_PRELUDE}{scene}"));
    c.check("scene_ready", ready.contains("scene ready 4"), &ready);
    mcp.ok(
        "stage",
        json!({"viewpoint_action": "save", "viewpoint": "Top"}),
    );
    let render = |mcp: &mut Mcp, extra: Value| {
        let mut args = json!({"engine": "WORKBENCH", "resolution": [64, 64],
                              "preview_size": 0, "file_format": "png"});
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        mcp.ok("render", args)
    };
    let claims = |o: &Outcome| o.text.contains("the render uses the keyed value");
    let read = |mcp: &mut Mcp, expr: &str| exec(mcp, &format!("print('value', {expr})"));
    let unchecked = |o: &Outcome, id: &str, code: &str| {
        o.data["keyed_pose"]["unchecked"]
            .as_array()
            .is_some_and(|u| u.iter().any(|u| u["id"] == id && u["code"] == code))
    };

    // A pushed-down action still animates through its NLA strip: it cannot
    // be compared and says so; Blender renders the strip and drops the edit.
    exec(&mut mcp, "D.objects['Pushed'].location[1] = 5.0");
    let nla = render(&mut mcp, json!({"output": png("nla.png")}));
    c.check(
        "pushed_nla_unchecked",
        unchecked(&nla, "Pushed", "NLA")
            && nla.data["keyed_pose"]["covered"] == json!(false)
            && nla
                .text
                .contains("could not be compared with their keys: 1 x NLA"),
        format!("{} {}", nla.text, nla.data["keyed_pose"]),
    );
    let pushed = read(&mut mcp, "D.objects['Pushed'].location[1]");
    c.check(
        "engine_pushed_nla_drops_edit",
        pushed.contains("value 3.0"),
        &pushed,
    );
    c.check(
        "visited_reported",
        nla.data["keyed_pose"]["visited"].as_u64().is_some_and(|v| {
            v >= nla.data["keyed_pose"]["checked"]
                .as_u64()
                .unwrap_or(u64::MAX)
        }),
        &nla.data["keyed_pose"],
    );

    // Frame mapping (old 100, new 200): scene frame 5 evaluates the keys at
    // animation time 2.5. Rendering scene frame 5 replaces the edit with
    // the keys; frame 10 renders keys at time 5, not given as a number.
    exec(
        &mut mcp,
        "r = C.scene.render\nr.frame_map_old = 100\nr.frame_map_new = 200\nC.scene.frame_set(5)",
    );
    render(
        &mut mcp,
        json!({"frames": [5, 5, 1], "output": png("mapref_")}),
    );
    exec(
        &mut mcp,
        "D.objects['Bar'].rotation_euler[2] = math.radians(45)",
    );
    let mapped = render(
        &mut mcp,
        json!({"frames": [5, 5, 1], "output": png("mapped_")}),
    );
    c.check(
        "mapped_range_claims",
        claims(&mapped)
            && mapped.text.contains(
                "Object \"Bar\": rotation_euler[2] is 0.785 here, but its keyed animation gives",
            )
            && mapped.text.contains("at frame 5 (animation time 2.5)"),
        &mapped.text,
    );
    // The keyed value reported is the one Blender wrote back while
    // rendering: the keys at animation time 2.5, not at frame 5.
    let written = read(&mut mcp, "D.objects['Bar'].rotation_euler[2]");
    let reported = mapped.data["keyed_pose"]["differs"]
        .as_array()
        .and_then(|d| d.iter().find(|d| d["id"] == "Bar"))
        .and_then(|d| d["keyed"].as_f64());
    let written_value = written
        .split_whitespace()
        .skip_while(|w| *w != "value")
        .nth(1)
        .and_then(|v| v.parse::<f64>().ok());
    c.check(
        "engine_mapped_keyed_value_matches_render",
        matches!((reported, written_value), (Some(r), Some(w)) if (r - w).abs() < 1e-4 && w < 0.5),
        format!("reported {reported:?}, written {written}"),
    );
    let mapref = keyed_pose_silhouette(&dir.join("mapref_0005.png"));
    let mapped_shape = keyed_pose_silhouette(&dir.join("mapped_0005.png"));
    c.check(
        "engine_mapped_frame_renders_keys",
        mapped_shape.same(&mapref) && !mapped_shape.diagonal(),
        format!("{:?} {:?}", mapref.size, mapped_shape.size),
    );
    exec(
        &mut mcp,
        "D.objects['Bar'].rotation_euler[2] = math.radians(45)",
    );
    let later = render(
        &mut mcp,
        json!({"frame": 10, "output": png("mapped10.png")}),
    );
    let d = later.data["keyed_pose"]["differs"]
        .as_array()
        .and_then(|d| d.iter().find(|d| d["id"] == "Bar").cloned())
        .unwrap_or(Value::Null);
    c.check(
        "mapped_other_frame_no_number",
        !claims(&later)
            && later
                .text
                .contains("rendering frame 10 uses its keys there, not this edit")
            && d["keyed_at_render"].is_null()
            && d["frame"] == json!(5.0)
            && d["time"] == json!(2.5),
        format!("{} {d}", later.text),
    );
    exec(
        &mut mcp,
        "r = C.scene.render\nr.frame_map_old = 100\nr.frame_map_new = 100\nC.scene.frame_set(1)",
    );

    // A subframe is not the whole frame a render sets.
    exec(
        &mut mcp,
        "C.scene.frame_set(1, subframe=0.5)\nD.objects['Bar'].rotation_euler[2] = math.radians(45)",
    );
    let sub = render(&mut mcp, json!({"frame": 1, "output": png("sub.png")}));
    c.check(
        "subframe_not_rendered_frame",
        !claims(&sub)
            && sub
                .text
                .contains("Object \"Bar\": rotation_euler[2] is 0.785 at frame 1.5 without a key"),
        &sub.text,
    );
    exec(&mut mcp, "C.scene.frame_set(1)");

    // Viewpoints: their camera (object and data, even when another object
    // shares the data) is not compared, at the current frame or another.
    exec(
        &mut mcp,
        "D.objects['Cam'].data.lens = 80.0\nD.objects['Cam'].location[2] = 7.0",
    );
    let vp = render(
        &mut mcp,
        json!({"viewpoints": ["Top"], "output": png("vp")}),
    );
    c.check(
        "viewpoint_shared_data_not_claimed",
        !vp.text.contains("Camera \"Cam\"")
            && !vp.text.contains("Object \"Cam\"")
            && unchecked(&vp, "Cam", "viewpoint camera")
            && vp.data["keyed_pose"]["unchecked"]
                .as_array()
                .is_some_and(|u| {
                    u.iter()
                        .any(|u| u["id_type"] == "CAMERA" && u["code"] == "viewpoint camera")
                }),
        format!("{} {}", vp.text, vp.data["keyed_pose"]),
    );
    exec(
        &mut mcp,
        "D.objects['Cam'].data.lens = 80.0\nD.objects['Cam'].location[2] = 7.0",
    );
    let vp10 = render(
        &mut mcp,
        json!({"viewpoints": ["Top"], "frame": 10, "output": png("vp10")}),
    );
    c.check(
        "viewpoint_other_frame_uncertain",
        !vp10.text.contains("\"Cam\"") && unchecked(&vp10, "Cam", "viewpoint camera"),
        format!("{} {}", vp10.text, vp10.data["keyed_pose"]),
    );

    // Reasons are grouped by kind: 300 actions blended over empty NLA tracks
    // at 300 influences give one bucket, 200 entries and the total.
    exec(
        &mut mcp,
        r#"
for i in range(300):
    o = D.objects.new('Blend%03d' % i, None)
    C.scene.collection.objects.link(o)
    o.location = (500.0, 0.0, 0.0)
    o.keyframe_insert('location', index=0, frame=1)
    ad = o.animation_data
    ad.nla_tracks.new()
    ad.action_influence = 0.5 + i * 0.001
"#,
    );
    let many = render(&mut mcp, json!({"output": png("blends.png")}));
    let summary = many
        .text
        .split("; ")
        .find(|l| l.contains("could not be compared with their keys"))
        .map(|l| l.rsplit("Warnings: ").next().unwrap_or(l))
        .unwrap_or("")
        .to_string();
    c.check(
        "reasons_bucketed",
        summary.contains("300 x action blended over NLA")
            && summary.len() < 300
            && many.data["keyed_pose"]["unchecked_total"] == json!(301)
            && many.data["keyed_pose"]["unchecked"]
                .as_array()
                .is_some_and(|u| u.len() == 200),
        format!("{summary} {}", many.data["keyed_pose"]["unchecked_total"]),
    );

    // A background job: the start reply already carries the warning, and it
    // does not claim the editing scene is reset.
    exec(
        &mut mcp,
        "D.objects['Bar'].rotation_euler[2] = math.radians(45)",
    );
    let started = mcp.ok(
        "render",
        json!({"action": "start", "engine": "WORKBENCH", "resolution": [64, 64],
               "frame": 10, "file_format": "png", "output": png("job.png")}),
    );
    let start_text = started.data["warnings"].to_string();
    c.check(
        "job_start_warning",
        start_text.contains("rendering frame 10 uses the keys there (1.571), not this edit")
            && !start_text.contains("reset in the scene"),
        &started.data,
    );
    let job_id = started.data["job_id"].as_str().expect("job_id").to_string();
    let job = keyed_pose_wait_job(&mut mcp, &job_id);
    c.check("engine_job_succeeded", job["state"] == "succeeded", &job);
    let kept = read(&mut mcp, "round(D.objects['Bar'].rotation_euler[2], 4)");
    c.check(
        "engine_job_keeps_editing_scene",
        kept.contains("value 0.7854"),
        &kept,
    );

    // Nothing was cleared, muted or re-assigned by the checks.
    let state = exec(
        &mut mcp,
        "p = D.objects['Pushed'].animation_data\nc = D.objects['Cam'].data.animation_data\nprint('state', p.action, len(p.nla_tracks), len(p.nla_tracks[0].strips), c.action is not None, D.objects['Cam'].animation_data.action is not None)",
    );
    c.check(
        "animation_untouched",
        state.contains("state None 1 1 True True"),
        &state,
    );
    mcp.ok("session", json!({"action": "close"}));
    std::fs::remove_dir_all(&dir).unwrap();
    c.finish("mapped");
}

/// Starts Blender with rig(name, bones), body(name, keys, rig, ...) and
/// wipe() for the exec calls that follow. Bones are (name, parent, deform).
fn rig_session(tag: &str) -> (Mcp, std::path::PathBuf) {
    let mut mcp = Mcp::start_with(&["--exec", "full"]);
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    mcp.ok(
        "exec",
        json!({"code": r#"
import builtins
def wipe():
    for coll in (D.objects, D.meshes, D.armatures, D.actions, D.libraries):
        D.batch_remove(list(coll))
def rig(name='Rig', bones=(('root', None, True), ('tip', 'root', True))):
    a = D.armatures.new(name)
    o = D.objects.new(name, a)
    C.scene.collection.objects.link(o)
    C.view_layer.objects.active = o
    bpy.ops.object.mode_set(mode='EDIT')
    for i, (bone, parent, deform) in enumerate(bones):
        e = a.edit_bones.new(bone)
        e.head, e.tail, e.use_deform = (0, 0, i), (0, 0, i + 1), deform
        if parent:
            e.parent = a.edit_bones[parent]
    bpy.ops.object.mode_set(mode='OBJECT')
    return o
def body(name='Body', keys=('Smile',), arm=None, triangulate=False, basis='Basis'):
    me = D.meshes.new(name)
    me.from_pydata([(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)], [], [(0, 1, 2, 3)])
    o = D.objects.new(name, me)
    C.scene.collection.objects.link(o)
    if keys:
        o.shape_key_add(name=basis)
    for i, key in enumerate(keys):
        o.shape_key_add(name=key).points[i % 4].co.z = 1
    if triangulate:
        o.modifiers.new('Tri', 'TRIANGULATE')
    if arm:
        for bone in arm.data.bones:
            o.vertex_groups.new(name=bone.name).add([0, 1, 2, 3], 0.5, 'REPLACE')
        o.modifiers.new('Arm', 'ARMATURE').object = arm
    return o
for f in (wipe, rig, body):
    setattr(builtins, f.__name__, f)
wipe()
"#}),
    );
    let dir = std::env::temp_dir().join(format!("bmcp_rig_{tag}_{}", std::process::id()));
    (mcp, dir)
}

/// The reply of a verified export that the shape key and bone check failed:
/// the geometry still matches, parity does not.
fn rig_failure(out: &Outcome, status: &str) -> Value {
    let verify = &out.data["verify"];
    assert_eq!(
        verify["match"],
        json!({"objects": true, "triangles": true, "materials": true}),
        "{}",
        out.text
    );
    assert_eq!(verify["parity"], false, "{}", out.text);
    assert_eq!(verify["rig"]["status"], status, "{}", out.text);
    assert_eq!(verify["leftovers"], 0, "{}", out.text);
    verify["rig"].clone()
}

#[test]
#[ignore = "needs Blender installed"]
fn fbx_verify_names_lost_shape_keys() {
    let (mut mcp, dir) = rig_session("lost");
    let path = dir.join("lost.fbx");
    // Modifiers before the Armature make the exporter drop the shape keys.
    // Body.001 is a name of its own, and keeps them.
    mcp.ok(
        "exec",
        json!({"code": "a = rig()\nbody('Body', ('Smile',), a, triangulate=True)\nbody('Body.001', ('Smile', 'Frown'), a)"}),
    );
    for options in [json!({}), json!({"bake_anim": false})] {
        let out = unreal_export(
            &mut mcp,
            &path,
            json!({"verify_reimport": true, "options": options}),
        );
        let found = rig_failure(&out, "lost");
        assert_eq!(
            found["shape_keys"],
            json!({"expected": 3, "lost_count": 1, "lost": [{"object": "Body", "name": "Smile"}]}),
            "{}",
            out.text
        );
        assert_eq!(found["bones"]["expected"], 2, "{}", out.text);
        assert_eq!(found["bones"]["lost_count"], 0, "{}", out.text);
        assert!(
            out.text.contains(
                "\nShape keys and bones (read from the FBX records): MISMATCH, so parity is false. \
                 Lost shape keys: Body: Smile. \
                 Animation clips are not checked: use verify_fbx_anim from the blender-export-pipelines skill."
            ),
            "{}",
            out.text
        );
    }
    // A long list is cut and counted.
    mcp.ok(
        "exec",
        json!({"code": "wipe()\nbody('Many', [f'k{i:03}' for i in range(130)], triangulate=True)\nD.objects['Many'].modifiers.new('Arm', 'ARMATURE')"}),
    );
    let out = unreal_export(&mut mcp, &path, json!({"verify_reimport": true}));
    let found = rig_failure(&out, "lost");
    assert_eq!(found["shape_keys"]["lost_count"], 130, "{}", out.text);
    assert_eq!(found["shape_keys"]["lost"].as_array().unwrap().len(), 100);
    assert!(
        out.text.contains(
            "Lost shape keys: Many: k000, k001, k002, k003, k004, k005, k006, k007; 122 more."
        ),
        "{}",
        out.text
    );
    // A rig result always says the clips were not compared, also with no
    // armature and no animation.
    assert!(
        out.text
            .contains("122 more. Animation clips are not checked: use verify_fbx_anim"),
        "{}",
        out.text
    );
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn fbx_verify_passes_kept_keys_and_bones() {
    let (mut mcp, dir) = rig_session("kept");
    let path = dir.join("kept.fbx");
    // The reference key is whichever comes first, not the one named Basis.
    // The scene already holds every name the re-import brings in.
    mcp.ok(
        "exec",
        json!({"code": "a = rig()\nbody('Head', ('Smile', 'Basis'), a, basis='Neutral')\nbody('Head.001', ('Smile',), a)"}),
    );
    for options in [
        json!({}),
        json!({"bake_anim": false, "add_leaf_bones": true}),
    ] {
        let out = unreal_export(
            &mut mcp,
            &path,
            json!({"verify_reimport": true, "options": options}),
        );
        let verify = &out.data["verify"];
        assert_eq!(verify["parity"], true, "{}", out.text);
        assert_eq!(
            verify["rig"],
            json!({"status": "match", "animation_clips": "not checked",
                   "shape_keys": {"expected": 3, "lost_count": 0, "lost": []},
                   "bones": {"expected": 2, "lost_count": 0, "lost": [],
                             "reparented_count": 0, "reparented": []},
                   "not_verified_count": 0, "not_verified": []}),
            "{}",
            out.text
        );
        assert_eq!(verify["leftovers"], 0, "{}", out.text);
        assert!(
            out.text.contains(
                "\nShape keys and bones (read from the FBX records): match (3 shape key(s), 2 bone(s)). \
                 Animation clips are not checked: use verify_fbx_anim from the blender-export-pipelines skill."
            ),
            "{}",
            out.text
        );
    }

    // Nothing to check adds nothing, for keys that are only a reference too.
    mcp.ok(
        "exec",
        json!({"code": "wipe()\nbody('Plain', ())\nbody('Base', ()).shape_key_add(name='Basis')"}),
    );
    let out = unreal_export(&mut mcp, &path, json!({"verify_reimport": true}));
    assert!(out.data["verify"].get("rig").is_none(), "{}", out.data);
    assert!(
        !out.text.contains("Shape keys") && !out.text.contains("clips"),
        "{}",
        out.text
    );
    // Animation alone: nothing to compare, but the clips are pointed out.
    mcp.ok(
        "exec",
        json!({"code": "D.objects['Plain'].keyframe_insert('location', frame=1)\nD.objects['Plain'].location.x = 1\nD.objects['Plain'].keyframe_insert('location', frame=9)"}),
    );
    let out = unreal_export(&mut mcp, &path, json!({"verify_reimport": true}));
    assert!(out.data["verify"].get("rig").is_none(), "{}", out.data);
    assert!(
        out.text
            .contains("\nAnimation clips are not checked: use verify_fbx_anim"),
        "{}",
        out.text
    );
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn fbx_verify_expects_the_bones_and_objects_the_export_keeps() {
    let (mut mcp, dir) = rig_session("filters");
    let path = dir.join("filters.fbx");
    // root and mid do not deform, but hold the deforming hand.
    mcp.ok(
        "exec",
        json!({"code": "a = rig(bones=(('root', None, False), ('mid', 'root', False), ('hand', 'mid', True), ('ik', 'root', False), ('pole', None, False)))\nbody('Body', ('Smile',), a)\nbody('Broken', ('Lost',), a, triangulate=True)"}),
    );
    let verified = |mcp: &mut Mcp, extra: Value| {
        let mut args = json!({"verify_reimport": true});
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        unreal_export(mcp, &path, args)
    };
    let out = verified(
        &mut mcp,
        json!({"objects": ["Rig", "Body"], "options": {"use_armature_deform_only": true}}),
    );
    let verify = &out.data["verify"];
    assert_eq!(verify["parity"], true, "{}", out.text);
    assert_eq!(verify["rig"]["bones"]["expected"], 3, "{}", out.text);
    assert_eq!(verify["rig"]["shape_keys"]["expected"], 1, "{}", out.text);
    let out = verified(&mut mcp, json!({"objects": ["Rig", "Body"]}));
    assert_eq!(
        out.data["verify"]["rig"]["bones"]["expected"], 5,
        "{}",
        out.text
    );
    assert_eq!(out.data["verify"]["parity"], true, "{}", out.text);
    // Only the selection; the armature left out has no bones to compare.
    mcp.ok(
        "exec",
        json!({"code": "for o in C.view_layer.objects:\n    o.select_set(o.name == 'Body')"}),
    );
    let out = verified(&mut mcp, json!({"selected": true}));
    assert_eq!(out.data["verify"]["parity"], true, "{}", out.text);
    assert_eq!(
        out.data["verify"]["rig"]["bones"]["expected"], 0,
        "{}",
        out.text
    );
    // Hidden objects and types the export leaves out are not losses.
    mcp.ok(
        "exec",
        json!({"code": "D.objects['Broken'].hide_set(True)"}),
    );
    let out = verified(&mut mcp, json!({"options": {"use_visible": true}}));
    assert_eq!(out.data["verify"]["rig"]["status"], "match", "{}", out.text);
    assert_eq!(
        out.data["verify"]["rig"]["shape_keys"]["expected"], 1,
        "{}",
        out.text
    );
    // Without ARMATURE in object_types there are no bones to expect. The
    // exporter then applies the Armature modifier like any other, and that
    // does lose the shape key.
    let out = verified(
        &mut mcp,
        json!({"objects": ["Rig", "Body"], "options": {"object_types": ["MESH"]}}),
    );
    let found = rig_failure(&out, "lost");
    assert_eq!(found["bones"]["expected"], 0, "{}", out.text);
    assert_eq!(
        found["shape_keys"]["lost"],
        json!([{"object": "Body", "name": "Smile"}]),
        "{}",
        out.text
    );

    // An exporter that loses bones: they are named, and so is a bone that
    // arrives under another parent.
    mcp.ok(
        "exec",
        json!({"code": "from io_scene_fbx import fbx_utils\nimport builtins\nbuiltins.whole = fbx_utils.ObjectWrapper.bones\nfbx_utils.ObjectWrapper.bones = property(lambda self: tuple(b for b in whole.fget(self) if b.bdata.name != 'mid'))"}),
    );
    let out = verified(&mut mcp, json!({"objects": ["Rig", "Body"]}));
    let found = rig_failure(&out, "lost");
    assert_eq!(
        found["bones"],
        json!({"expected": 5, "lost_count": 2,
               "lost": [{"armature": "Rig", "name": "mid"}, {"armature": "Rig", "name": "hand"}],
               "reparented_count": 0, "reparented": []}),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("Lost bones: Rig: mid, hand."),
        "{}",
        out.text
    );
    mcp.ok(
        "exec",
        json!({"code": "from io_scene_fbx import fbx_utils\nfbx_utils.ObjectWrapper.bones = whole\nup = fbx_utils.ObjectWrapper.parent\nfbx_utils.ObjectWrapper.parent = property(lambda self: up.fget(up.fget(self)) if self.is_bone and self.bdata.name == 'ik' else up.fget(self))"}),
    );
    let out = verified(&mut mcp, json!({"objects": ["Rig", "Body"]}));
    let found = rig_failure(&out, "lost");
    assert_eq!(
        found["bones"]["reparented"],
        json!([{"armature": "Rig", "name": "ik", "parent": "root", "found_parent": null}]),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("Bones under another parent: Rig: ik (under the armature, not root)."),
        "{}",
        out.text
    );
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn fbx_verify_does_not_guess_between_objects_of_one_name() {
    let (mut mcp, dir) = rig_session("ambiguous");
    let path = dir.join("two.fbx");
    // Written as LIMBNODE, an armature cannot be told from its own bone of
    // the same name. The geometry matches, and parity is still false.
    mcp.ok(
        "exec",
        json!({"code": "a = rig('root')\nbody('Body', ('Smile',), a)"}),
    );
    let out = unreal_export(
        &mut mcp,
        &path,
        json!({"verify_reimport": true, "options": {"armature_nodetype": "LIMBNODE"}}),
    );
    let found = rig_failure(&out, "not_verified");
    assert_eq!(found["bones"]["lost_count"], 0, "{}", out.text);
    assert_eq!(
        found["not_verified"],
        json!([{"owner": "root", "reason": "the file holds 2 armature or bone records named 'root'"}]),
        "{}",
        out.text
    );
    assert!(
        out.text.contains(
            "\nShape keys and bones (read from the FBX records): NOT VERIFIED, so parity is false. \
             Not verified: root (the file holds 2 armature or bone records named 'root')."
        ),
        "{}",
        out.text
    );

    // A linked object is written as Name_L_library, which is also the name
    // of a local object here. Neither is passed, and neither is called lost.
    let lib = dir.join("lib.blend");
    let code = format!(
        "wipe()\nlib = {:?}\nD.libraries.write(lib, {{body('Body', ('Smile',))}})\nwipe()\nwith D.libraries.load(lib, link=True) as (have, take):\n    take.objects = ['Body']\nC.scene.collection.objects.link(take.objects[0])\nbody('Body_L_lib.blend', ('Smile',))",
        lib.to_str().unwrap()
    );
    mcp.ok("exec", json!({"code": code}));
    let out = unreal_export(&mut mcp, &path, json!({"verify_reimport": true}));
    let verify = &out.data["verify"];
    assert_eq!(verify["parity"], false, "{}", out.text);
    assert_eq!(verify["rig"]["status"], "not_verified", "{}", out.text);
    assert_eq!(verify["rig"]["shape_keys"]["lost_count"], 0, "{}", out.text);
    assert!(
        out.text.contains(
            "Not verified: Body (lib.blend), Body_L_lib.blend (2 exported objects are written as 'Body_L_lib.blend')."
        ),
        "{}",
        out.text
    );
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn fbx_verify_leaves_the_scene_alone_and_other_formats_unchanged() {
    let (mut mcp, dir) = rig_session("scene");
    let path = dir.join("scene.fbx");
    mcp.ok(
        "exec",
        json!({"code": "a = rig()\nb = body('Body', ('Smile',), a, triangulate=True)\nfor f, x in ((1, 0), (9, 1)):\n    a.pose.bones['tip'].location.x = x\n    a.pose.bones['tip'].keyframe_insert('location', frame=f)\n    b.data.shape_keys.key_blocks['Smile'].value = x\n    b.data.shape_keys.key_blocks['Smile'].keyframe_insert('value', frame=f)\nsc = C.scene\nsc.frame_start, sc.frame_end, sc.render.fps = 5, 200, 48\nsc.frame_set(7)\nb.select_set(True)\nC.view_layer.objects.active = b"}),
    );
    let census = json!({"code": "sc = C.scene\nprint(sorted((c, len(getattr(D, c))) for c in ('objects', 'meshes', 'shape_keys', 'armatures', 'actions', 'collections', 'materials', 'images', 'libraries')), (sc.frame_start, sc.frame_end, sc.frame_current, sc.render.fps), sorted(o.name for o in C.view_layer.objects if o.select_get()), C.view_layer.objects.active.name, C.view_layer.active_layer_collection.name)", "read_only": true});
    let before = mcp.ok("exec", census.clone()).text;
    let out = unreal_export(&mut mcp, &path, json!({"verify_reimport": true}));
    rig_failure(&out, "lost");
    assert_eq!(mcp.ok("exec", census.clone()).text, before);

    let out = mcp.ok(
        "file",
        json!({"action": "export", "path": dir.join("scene.glb"), "objects": ["Body"],
               "verify_reimport": true, "options": {"export_apply": false}}),
    );
    let verify = out.data["verify"].as_object().unwrap();
    assert_eq!(
        verify.keys().collect::<Vec<_>>(),
        ["expected", "imported", "match", "parity", "leftovers"],
        "{}",
        out.data
    );
    assert!(
        out.text
            .ends_with("The scratch import was removed; the scene is unchanged."),
        "{}",
        out.text
    );
    assert_eq!(mcp.ok("exec", census).text, before);
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn fbx_verify_takes_a_collection_as_the_exporter_does() {
    let (mut mcp, dir) = rig_session("collection");
    let path = dir.join("collection.fbx");
    // The collection is excluded from the view layer, and the exporter still
    // writes it. Elsewhere is not in it.
    mcp.ok(
        "exec",
        json!({"code": "c = D.collections.new('Out')\nC.scene.collection.children.link(c)\na = rig()\nb = body('Body', ('Smile',), a, triangulate=True)\nfor o in (a, b):\n    c.objects.link(o)\n    C.scene.collection.objects.unlink(o)\nC.view_layer.layer_collection.children['Out'].exclude = True\nbody('Elsewhere', ('Frown',), triangulate=True)"}),
    );
    let out = unreal_export(
        &mut mcp,
        &path,
        json!({"verify_reimport": true, "options": {"collection": "Out", "bake_anim": false}}),
    );
    let verify = &out.data["verify"];
    assert_eq!(verify["parity"], false, "{}", out.text);
    assert_eq!(
        verify["rig"]["shape_keys"],
        json!({"expected": 1, "lost_count": 1, "lost": [{"object": "Body", "name": "Smile"}]}),
        "{}",
        out.text
    );
    assert_eq!(verify["rig"]["bones"]["expected"], 2, "{}", out.text);
    // The master collection, as the active one, holds excluded objects too.
    mcp.ok(
        "exec",
        json!({"code": "C.view_layer.active_layer_collection = C.view_layer.layer_collection"}),
    );
    let out = unreal_export(
        &mut mcp,
        &path,
        json!({"verify_reimport": true, "options": {"use_active_collection": true, "bake_anim": false}}),
    );
    assert_eq!(
        out.data["verify"]["rig"]["shape_keys"]["lost"],
        json!([{"object": "Body", "name": "Smile"}, {"object": "Elsewhere", "name": "Frown"}]),
        "{}",
        out.text
    );
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn fbx_verify_expects_no_type_or_instance_the_exporter_skips() {
    let (mut mcp, dir) = rig_session("types");
    let path = dir.join("types.fbx");
    // Kit is in no scene: it is only instanced, by an empty.
    mcp.ok(
        "exec",
        json!({"code": "a = rig()\no = body('Inst', ('Smile',), a)\nkit = D.collections.new('Kit')\nfor x in (a, o):\n    kit.objects.link(x)\n    C.scene.collection.objects.unlink(x)\ne = D.objects.new('Spawn', None)\nC.scene.collection.objects.link(e)\ne.instance_type, e.instance_collection = 'COLLECTION', kit\nbody('Actual', ('Frown',))"}),
    );
    // Instances of meshes are written and not compared, with the preset's
    // types and with the exporter's own default. Armatures are never written.
    for preset in [json!("unreal"), Value::Null] {
        let mut args = json!({"action": "export", "path": path, "verify_reimport": true});
        if !preset.is_null() {
            args["preset"] = preset;
        }
        let out = mcp.ok("file", args);
        assert_eq!(
            out.data["verify"]["rig"]["not_verified"],
            json!([{"owner": "Inst", "reason": "instanced by 'Spawn', and instances are not compared"}]),
            "{}",
            out.text
        );
    }
    // Without EMPTY the instancer is left out, and its instances with it.
    let out = unreal_export(
        &mut mcp,
        &path,
        json!({"verify_reimport": true, "options": {"object_types": ["MESH"]}}),
    );
    assert_eq!(out.data["verify"]["rig"]["status"], "match", "{}", out.text);
    assert_eq!(
        out.data["verify"]["rig"]["shape_keys"]["expected"], 1,
        "{}",
        out.text
    );
    // An empty list takes nothing at all.
    mcp.ok(
        "exec",
        json!({"code": "wipe()\nbody('Body', ('Smile',), rig())"}),
    );
    let out = unreal_export(
        &mut mcp,
        &path,
        json!({"verify_reimport": true, "options": {"object_types": []}}),
    );
    assert!(out.data["verify"].get("rig").is_none(), "{}", out.data);
    assert!(
        !out.text.contains("Shape keys") && !out.text.contains("clips"),
        "{}",
        out.text
    );
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn fbx_verify_passes_only_records_an_importer_would_load() {
    let (mut mcp, dir) = rig_session("records");
    let path = dir.join("records.fbx");
    // Every export is altered on its way to disk by alter(objects, links).
    mcp.ok(
        "exec",
        json!({"code": r#"
import builtins
from io_scene_fbx import encode_bin, fbx_utils
real = encode_bin.write
def write(path, root, version):
    part = {e.id: e for e in root.elems}
    alter(part[b'Objects'], part[b'Connections'])
    real(path, root, version)
encode_bin.write = write
def uid(objs, name, cls=b'Model'):
    return next(e.props[0] for e in objs.elems if e.id == cls and e.props[1][4:].split(b'\0')[0] == name)
def cut(links, child):
    links.elems[:] = [e for e in links.elems if e.props[1] != child]
def join(links, child, parent):
    e = fbx_utils.elem_data_single_string(links, b'C', b'OO')
    e.add_int64(1)
    e.add_int64(1)
    e.props[1:] = child, parent
for f in (uid, cut, join):
    setattr(builtins, f.__name__, f)
e = D.objects.new('Holder', None)
C.scene.collection.objects.link(e)
a = rig()
a.parent = e
body('Body', ('Smile',), a)
"#}),
    );
    let mut altered = |alter: &str| {
        let code = format!(
            "def alter(objs, links):\n    {alter}\nimport builtins\nbuiltins.alter = alter"
        );
        mcp.ok("exec", json!({"code": code}));
        unreal_export(
            &mut mcp,
            &path,
            json!({"verify_reimport": true, "options": {"bake_anim": false}}),
        )
    };
    let line = |rest: &str| {
        format!(
            "\nShape keys and bones (read from the FBX records): {rest} \
             Animation clips are not checked: use verify_fbx_anim from the blender-export-pipelines skill."
        )
    };
    let out = altered("pass");
    assert_eq!(out.data["verify"]["parity"], true, "{}", out.text);
    // A channel with no shape under it holds no key.
    let out = altered("cut(links, uid(objs, b'Smile', b'Geometry'))");
    assert!(
        out.text.contains(&line(
            "MISMATCH, so parity is false. Lost shape keys: Body: Smile."
        )),
        "{}",
        out.text
    );
    assert_eq!(out.data["verify"]["parity"], false, "{}", out.text);
    // Models that no chain of parents joins to the root are not loaded.
    for alter in [
        "cut(links, uid(objs, b'Rig'))",
        "cut(links, uid(objs, b'Holder'))",
    ] {
        let out = altered(alter);
        assert!(
            out.text.contains(&line(
                "MISMATCH, so parity is false. Lost bones: Rig: root, tip."
            )),
            "{}",
            out.text
        );
        assert_eq!(out.data["verify"]["parity"], false, "{}", out.text);
    }
    let out = altered("cut(links, uid(objs, b'Body'))");
    assert_eq!(
        out.data["verify"]["rig"]["shape_keys"]["lost_count"], 1,
        "{}",
        out.text
    );
    // A bone with two parents, and one that closes a loop back to itself.
    for (alter, bone) in [
        ("join(links, uid(objs, b'tip'), uid(objs, b'Rig'))", "tip"),
        ("join(links, uid(objs, b'root'), uid(objs, b'tip'))", "root"),
    ] {
        let out = altered(alter);
        assert!(
            out.text.contains(&line(&format!(
                "NOT VERIFIED, so parity is false. Not verified: Rig (bone '{bone}' has 2 parent connections)."
            ))),
            "{}",
            out.text
        );
        assert_eq!(out.data["verify"]["parity"], false, "{}", out.text);
    }
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn fbx_verify_passes_ordinary_hierarchies() {
    let (mut mcp, dir) = rig_session("ordinary");
    let path = dir.join("ordinary.fbx");
    let lib = dir.join("lib.blend");
    std::fs::create_dir_all(&dir).unwrap();
    let passes = |mcp: &mut Mcp, keys: u64, bones: u64, extra: Value| {
        let mut args = json!({"verify_reimport": true});
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        let out = unreal_export(mcp, &path, args);
        let rig = &out.data["verify"]["rig"];
        assert_eq!(rig["status"], "match", "{}", out.text);
        assert_eq!(rig["shape_keys"]["expected"], keys, "{}", out.text);
        assert_eq!(rig["bones"]["expected"], bones, "{}", out.text);
    };
    // Two armatures with the same bone names, one under an empty and one
    // under a mesh, and a mesh parented to a bone.
    mcp.ok(
        "exec",
        json!({"code": "e = D.objects.new('Holder', None)\nC.scene.collection.objects.link(e)\nfirst, second = rig('First'), rig('Second')\nfirst.parent = e\nsecond.parent = body('Base', ('Wide',))\nbody('Head', ('Smile',), first)\nhat = body('Hat', ('Tilt',))\nhat.parent, hat.parent_type, hat.parent_bone = second, 'BONE', 'tip'"}),
    );
    passes(&mut mcp, 3, 4, json!({}));
    // A selection leaves out what is hidden.
    mcp.ok(
        "exec",
        json!({"code": "for o in C.view_layer.objects:\n    o.select_set(o.name in {'Head', 'First', 'Hat'})\nD.objects['Hat'].hide_set(True)"}),
    );
    passes(&mut mcp, 1, 2, json!({"selected": true}));
    // Linked objects, then library overrides of them.
    let code = format!(
        "wipe()\nlib = {:?}\na = rig()\nb = body('Body', ('Smile',), a)\nD.libraries.write(lib, {{a, b}})\nwipe()\nwith D.libraries.load(lib, link=True) as (have, take):\n    take.objects = ['Body', 'Rig']\nfor o in take.objects:\n    C.scene.collection.objects.link(o)",
        lib.to_str().unwrap()
    );
    mcp.ok("exec", json!({"code": code}));
    passes(&mut mcp, 1, 2, json!({}));
    mcp.ok(
        "exec",
        json!({"code": "for name in ('Rig', 'Body'):\n    D.objects[name].override_create(remap_local_usages=True)"}),
    );
    passes(&mut mcp, 1, 2, json!({}));
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

/// A session of rig_session with cubes and collections that can be switched
/// off: cube() is 12 triangles, mirrored it is 24.
fn choice_session(tag: &str) -> (Mcp, std::path::PathBuf) {
    let (mut mcp, dir) = rig_session(tag);
    mcp.ok(
        "exec",
        json!({"code": r#"
import builtins, bmesh
def clear():
    wipe()
    for coll in (D.collections, D.curves, D.metaballs, D.materials, D.node_groups):
        D.batch_remove(list(coll))
def coll(name='Out'):
    c = D.collections.new(name)
    C.scene.collection.children.link(c)
    return c
def layer(name='Out'):
    return C.view_layer.layer_collection.children[name]
def off(name='Out'):
    layer(name).exclude = True
def cube(name, c=None, mirror=False):
    me = D.meshes.new(name)
    bm = bmesh.new()
    bmesh.ops.create_cube(bm, size=1)
    if mirror:
        bmesh.ops.translate(bm, verts=bm.verts, vec=(1, 0, 0))
    bm.to_mesh(me)
    bm.free()
    o = D.objects.new(name, me)
    (c or C.scene.collection).objects.link(o)
    if mirror:
        o.modifiers.new('Mirror', 'MIRROR')
    return o
def curve(name, c=None):
    cu = D.curves.new(name, 'CURVE')
    cu.dimensions, cu.bevel_depth, cu.bevel_resolution = '3D', 0.1, 0
    line = cu.splines.new('POLY')
    line.points.add(1)
    line.points[1].co = (1, 0, 0, 1)
    o = D.objects.new(name, cu)
    (c or C.scene.collection).objects.link(o)
    return o
for f in (clear, coll, layer, off, cube, curve):
    setattr(builtins, f.__name__, f)
"#}),
    );
    (mcp, dir)
}

/// What a verified export has to leave as it was, the switches included.
fn switches(mcp: &mut Mcp) -> String {
    mcp.ok(
        "exec",
        json!({"code": "sc, vl = C.scene, C.view_layer\nprint(sorted((c, len(getattr(D, c))) for c in ('objects', 'meshes', 'curves', 'armatures', 'collections', 'materials', 'actions')), [(c.name, c.exclude, c.hide_viewport, c.collection.hide_viewport, c.collection.hide_render) for c in vl.layer_collection.children], sorted((o.name, o.hide_viewport, o.hide_render, o.name in vl.objects and o.hide_get(), [(m.name, m.show_viewport, m.show_render) for m in o.modifiers]) for o in D.objects), sorted(o.name for o in vl.objects if o.select_get()), vl.objects.active and vl.objects.active.name, vl.active_layer_collection.name, sc.frame_current)", "read_only": true}),
    )
    .text
}

/// A verified export after the setup, which has to leave the scene alone.
/// Without a format in extra's "path" the unreal preset writes FBX.
fn switched(mcp: &mut Mcp, dir: &std::path::Path, ext: &str, setup: &str, extra: Value) -> Outcome {
    mcp.ok("exec", json!({"code": format!("clear()\n{setup}")}));
    let before = switches(mcp);
    let mut args =
        json!({"action": "export", "path": dir.join(format!("x.{ext}")), "verify_reimport": true});
    if ext == "fbx" {
        args["preset"] = json!("unreal");
    }
    for (k, v) in extra.as_object().unwrap() {
        args[k] = v.clone();
    }
    let out = mcp.ok("file", args);
    assert_eq!(switches(mcp), before, "{}", out.text);
    assert_eq!(out.data["verify"]["leftovers"], 0, "{}", out.text);
    out
}

/// A verified export whose written meshes, triangles and materials are the
/// expected ones, with nothing reported.
fn holds(out: &Outcome, objects: u64, triangles: u64, materials: u64) {
    let verify = &out.data["verify"];
    let counts = json!({"objects": objects, "triangles": triangles, "materials": materials});
    assert_eq!(verify["expected"], counts, "{}", out.text);
    assert_eq!(verify["imported"], counts, "{}", out.text);
    assert_eq!(verify["parity"], true, "{}", out.text);
    assert!(verify.get("lost_modifiers").is_none(), "{}", out.data);
    assert!(!out.text.contains("Modifiers not applied"), "{}", out.text);
    assert!(out.text.contains("): match. "), "{}", out.text);
}

/// A verified export that names the modifiers the file lacks. The counts
/// match, both being the object's own data, and the check does not pass.
fn lost(out: &Outcome, objects: Value) {
    let verify = &out.data["verify"];
    assert_eq!(verify["parity"], false, "{}", out.text);
    assert_eq!(
        verify["lost_modifiers"],
        json!({"count": objects.as_array().unwrap().len(), "objects": objects}),
        "{}",
        out.text
    );
    assert!(out.text.contains("): MISMATCH. "), "{}", out.text);
    let names: Vec<&str> = objects
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["object"].as_str().unwrap())
        .collect();
    let line = format!(
        "\nModifiers not applied: {}. Blender does not evaluate an object that is switched off, \
         so the file holds these meshes without their modifiers. Switch them on (enable their \
         collection in the view layer and clear Disable in Viewports) and export again.",
        names.join(", ")
    );
    assert!(out.text.contains(&line), "{}", out.text);
}

/// On an excluded cube: no alarm for a modifier that leaves the mesh as it
/// is, and one for the same modifier once it changes it.
fn inert_modifiers(mcp: &mut Mcp, dir: &std::path::Path, ext: &str) {
    let chosen = json!({"options": {"collection": "Out"}});
    let cube = "c = coll()\no = cube('Half', c)\noff()";
    for inert in [
        "o.modifiers.new('X', 'BEVEL').width = 0",
        "o.modifiers.new('X', 'DECIMATE')",
        "o.modifiers.new('X', 'BOOLEAN')",
        "m = o.modifiers.new('X', 'BOOLEAN')\nm.solver, m.operand_type = 'FLOAT', 'COLLECTION'",
        "o.modifiers.new('X', 'NODES')",
        "o.modifiers.new('X', 'ARRAY').count = 1",
    ] {
        let out = switched(mcp, dir, ext, &format!("{cube}\n{inert}"), chosen.clone());
        holds(&out, 1, 12, 0);
    }
    for active in [
        "o.modifiers.new('X', 'BEVEL').width = 0.1",
        "o.modifiers.new('X', 'DECIMATE').ratio = 0.5",
        "o.modifiers.new('X', 'BOOLEAN').object = cube('Cutter')",
        // The exact solver merges a mesh even against an empty operand.
        "m = o.modifiers.new('X', 'BOOLEAN')\nm.solver, m.operand_type = 'EXACT', 'COLLECTION'",
        "g = D.node_groups.new('G', 'GeometryNodeTree')\nfor way in ('INPUT', 'OUTPUT'):\n    g.interface.new_socket('Geometry', in_out=way, socket_type='NodeSocketGeometry')\ni, s, q = [g.nodes.new(n) for n in ('NodeGroupInput', 'GeometryNodeSubdivideMesh', 'NodeGroupOutput')]\ng.links.new(i.outputs[0], s.inputs[0])\ng.links.new(s.outputs[0], q.inputs[0])\no.modifiers.new('X', 'NODES').node_group = g",
        "o.modifiers.new('X', 'ARRAY').count = 2",
        "m = o.modifiers.new('X', 'ARRAY')\nm.count, m.end_cap = 1, cube('Cap')",
    ] {
        let out = switched(mcp, dir, ext, &format!("{cube}\n{active}"), chosen.clone());
        lost(&out, json!([{"object": "Half", "modifiers": ["X"]}]));
    }
}

#[test]
#[ignore = "needs Blender installed"]
fn fbx_verify_names_modifiers_a_switched_off_object_loses() {
    let (mut mcp, dir) = choice_session("lostmods");
    let mirrored = "c = coll()\ncube('Half', c, mirror=True)";
    let chosen = json!({"options": {"collection": "Out"}});
    let half = json!([{"object": "Half", "modifiers": ["Mirror"]}]);
    let excluded = format!("{mirrored}\noff()");

    let out = switched(&mut mcp, &dir, "fbx", &excluded, chosen.clone());
    lost(&out, half.clone());
    assert_eq!(
        out.data["verify"]["imported"]["triangles"], 12,
        "{}",
        out.text
    );
    let out = switched(&mut mcp, &dir, "fbx", mirrored, chosen.clone());
    holds(&out, 1, 24, 0);
    // The scene collection, when active, takes excluded objects too.
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        &excluded,
        json!({"options": {"use_active_collection": true}}),
    );
    lost(&out, half.clone());
    // Disabled in viewports: in the view layer, and not evaluated either.
    for hidden in [
        "c.hide_viewport = True",
        "D.objects['Half'].hide_viewport = True",
    ] {
        let out = switched(
            &mut mcp,
            &dir,
            "fbx",
            &format!("{mirrored}\n{hidden}"),
            json!({}),
        );
        lost(&out, half.clone());
    }
    // Hidden with the eye, Blender still evaluates it.
    for hidden in [
        "D.objects['Half'].hide_set(True)",
        "layer().hide_viewport = True",
    ] {
        let out = switched(
            &mut mcp,
            &dir,
            "fbx",
            &format!("{mirrored}\n{hidden}"),
            json!({}),
        );
        holds(&out, 1, 24, 0);
    }

    // Nothing is lost where no modifier would have changed the mesh.
    for none in [
        "D.objects['Half'].modifiers.clear()",
        "D.objects['Half'].modifiers['Mirror'].show_viewport = False",
        "D.objects['Half'].modifiers.clear()\nD.objects['Half'].modifiers.new('S', 'SUBSURF').levels = 0",
        "D.objects['Half'].modifiers.clear()\nD.objects['Half'].modifiers.new('C', 'COLLISION')",
    ] {
        let out = switched(
            &mut mcp,
            &dir,
            "fbx",
            &format!("{excluded}\n{none}"),
            chosen.clone(),
        );
        holds(&out, 1, 12, 0);
    }
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        &excluded,
        json!({"options": {"collection": "Out", "use_mesh_modifiers": false}}),
    );
    holds(&out, 1, 12, 0);
    // The exporter leaves Armature modifiers to the armature it writes.
    let skinned = "c = coll()\na = rig()\nb = body('Body', (), a)\nfor o in (a, b):\n    c.objects.link(o)\n    C.scene.collection.objects.unlink(o)\noff()";
    let out = switched(&mut mcp, &dir, "fbx", skinned, chosen.clone());
    holds(&out, 1, 2, 0);
    // Without the armature it applies them like any other.
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        skinned,
        json!({"options": {"collection": "Out", "object_types": ["MESH"]}}),
    );
    lost(&out, json!([{"object": "Body", "modifiers": ["Arm"]}]));
    // With use_subsurf the exporter writes the last subdivision as a
    // setting and applies it to no mesh.
    let smooth = format!(
        "{excluded}\nD.objects['Half'].modifiers.clear()\nD.objects['Half'].modifiers.new('S', 'SUBSURF')"
    );
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        &smooth,
        json!({"options": {"collection": "Out", "use_subsurf": true}}),
    );
    holds(&out, 1, 12, 0);

    inert_modifiers(&mut mcp, &dir, "fbx");

    // A curve is written as a mesh, and loses its modifiers the same way.
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        "c = coll()\ncurve('Pipe', c).modifiers.new('Row', 'ARRAY').count = 3\noff()",
        json!({"preset": null, "options": {"collection": "Out"}}),
    );
    lost(&out, json!([{"object": "Pipe", "modifiers": ["Row"]}]));

    // A long list is cut and counted.
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        "c = coll()\nfor i in range(105):\n    cube(f'm{i:03}', c, mirror=True)\noff()",
        chosen,
    );
    let found = &out.data["verify"]["lost_modifiers"];
    assert_eq!(found["count"], 105, "{}", out.text);
    assert_eq!(found["objects"].as_array().unwrap().len(), 100);
    assert!(
        out.text.contains("\nModifiers not applied: m000, m001, m002, m003, m004, m005, m006, m007; 97 more. Blender"),
        "{}",
        out.text
    );
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn gltf_verify_names_modifiers_a_switched_off_object_loses() {
    let (mut mcp, dir) = choice_session("lostgltf");
    let mirrored = "c = coll()\ncube('Half', c, mirror=True)";
    let excluded = format!("{mirrored}\noff()");
    let half = json!([{"object": "Half", "modifiers": ["Mirror"]}]);
    // glTF writes excluded objects in a whole-scene export too.
    for extra in [
        json!({}),
        json!({"options": {"collection": "Out"}}),
        json!({"options": {"use_renderable": true}}),
    ] {
        let out = switched(&mut mcp, &dir, "glb", &excluded, extra);
        lost(&out, half.clone());
    }
    let out = switched(&mut mcp, &dir, "gltf", &excluded, json!({}));
    lost(&out, half.clone());
    let unseen = format!("{mirrored}\nc.hide_viewport = True");
    let out = switched(&mut mcp, &dir, "glb", &unseen, json!({}));
    lost(&out, half.clone());
    let out = switched(&mut mcp, &dir, "glb", mirrored, json!({}));
    holds(&out, 1, 24, 0);
    let out = switched(
        &mut mcp,
        &dir,
        "glb",
        &excluded,
        json!({"options": {"export_apply": false}}),
    );
    holds(&out, 1, 12, 0);

    // An object the export leaves out loses nothing.
    let beside = format!("{excluded}\ncube('Else', coll('In'), mirror=True)");
    for extra in [
        json!({"options": {"collection": "In"}}),
        json!({"objects": ["Else"]}),
        json!({"options": {"use_visible": true}}),
    ] {
        let out = switched(&mut mcp, &dir, "glb", &beside, extra);
        assert!(
            out.data["verify"].get("lost_modifiers").is_none(),
            "{}",
            out.text
        );
    }
    // Skins are written apart; without them the Armature has to be applied.
    // (The glTF importer adds a mesh as the bones' shape, which the counts
    // do not allow for.)
    let skinned = "c = coll()\na = rig()\nb = body('Body', (), a)\nfor o in (a, b):\n    c.objects.link(o)\n    C.scene.collection.objects.unlink(o)\noff()";
    let out = switched(&mut mcp, &dir, "glb", skinned, json!({}));
    assert!(
        out.data["verify"].get("lost_modifiers").is_none(),
        "{}",
        out.text
    );
    let out = switched(
        &mut mcp,
        &dir,
        "glb",
        skinned,
        json!({"options": {"export_skins": false}}),
    );
    lost(&out, json!([{"object": "Body", "modifiers": ["Arm"]}]));
    inert_modifiers(&mut mcp, &dir, "glb");
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn fbx_verify_expects_what_a_partial_export_holds() {
    let (mut mcp, dir) = choice_session("partial");
    // Half is in Out, Else (12 triangles) is not.
    let beside = "c = coll()\ncube('Half', c, mirror=True)\ncube('Else')";
    let active = format!("{beside}\nC.view_layer.active_layer_collection = layer()");
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        beside,
        json!({"options": {"collection": "Out"}}),
    );
    holds(&out, 1, 24, 0);
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        &active,
        json!({"options": {"use_active_collection": true}}),
    );
    holds(&out, 1, 24, 0);
    let hidden = format!("{beside}\nD.objects['Else'].hide_set(True)");
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        &hidden,
        json!({"options": {"use_visible": true}}),
    );
    holds(&out, 1, 24, 0);
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        beside,
        json!({"options": {"object_types": ["EMPTY"]}}),
    );
    holds(&out, 0, 0, 0);
    let both = format!(
        "{beside}\nC.view_layer.update()\nfor o in C.view_layer.objects:\n    o.select_set(True)"
    );
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        &both,
        json!({"selected": true, "options": {"collection": "Out"}}),
    );
    holds(&out, 1, 24, 0);
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        beside,
        json!({"objects": ["Half", "Else"], "options": {"collection": "Out"}}),
    );
    holds(&out, 1, 24, 0);
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        &format!("{beside}\noff()"),
        json!({}),
    );
    holds(&out, 1, 12, 0);
    // Excluded, but evaluated for the sake of a constraint that reads it.
    let read = format!(
        "{beside}\ne = D.objects.new('Reader', None)\nC.scene.collection.objects.link(e)\ne.constraints.new('COPY_LOCATION').target = D.objects['Half']\noff()"
    );
    let out = switched(
        &mut mcp,
        &dir,
        "fbx",
        &read,
        json!({"options": {"collection": "Out"}}),
    );
    holds(&out, 1, 24, 0);

    // A linked and a local material of one name are two materials.
    let lib = dir.join("lib.blend");
    let namesakes = format!(
        "m = D.materials.new('M')\nD.libraries.write({lib:?}, {{m}}, fake_user=True)\nD.materials.remove(m)\nwith D.libraries.load({lib:?}, link=True) as (have, want):\n    want.materials = ['M']\ncube('A').data.materials.append(want.materials[0])\ncube('B').data.materials.append(D.materials.new('M'))"
    );
    let out = switched(&mut mcp, &dir, "fbx", &namesakes, json!({}));
    holds(&out, 2, 24, 2);

    // A file that lacks a mesh the exporter was given is still caught.
    mcp.ok(
        "exec",
        json!({"code": r#"
import builtins
from io_scene_fbx import encode_bin
builtins.real = real = encode_bin.write
def write(path, root, version):
    part = {e.id: e for e in root.elems}
    half = [e.props[0] for e in part[b'Objects'].elems if e.id == b'Model' and e.props[1][4:].startswith(b'Half')]
    links = part[b'Connections'].elems
    links[:] = [e for e in links if e.props[1] not in half]
    real(path, root, version)
encode_bin.write = write
"#}),
    );
    let out = switched(&mut mcp, &dir, "fbx", beside, json!({}));
    let verify = &out.data["verify"];
    assert_eq!(verify["expected"]["triangles"], 36, "{}", out.text);
    assert_eq!(verify["imported"]["triangles"], 12, "{}", out.text);
    assert_eq!(verify["parity"], false, "{}", out.text);
    assert!(out.text.contains("): MISMATCH. "), "{}", out.text);
    mcp.ok("exec", json!({"code": "from io_scene_fbx import encode_bin\nimport builtins\nencode_bin.write = real"}));
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn fbx_verify_expects_what_the_exporter_converts_and_instances() {
    let (mut mcp, dir) = choice_session("converted");
    // The exporter's own object types include curves, surfaces, texts and
    // metaballs, all written as meshes. The second metaball of a family is
    // written as an empty mesh.
    let converted = json!({"preset": null});
    for (setup, objects, triangles, materials) in [
        (
            "curve('Pipe').data.materials.append(D.materials.new('M'))",
            2,
            20,
            1,
        ),
        ("curve('Wire').data.bevel_depth = 0", 2, 12, 0),
        (
            "t = D.curves.new('T', 'FONT')\nt.body = ''\nC.scene.collection.objects.link(D.objects.new('Text', t))",
            2,
            12,
            0,
        ),
    ] {
        let out = switched(
            &mut mcp,
            &dir,
            "fbx",
            &format!("cube('Box')\n{setup}"),
            converted.clone(),
        );
        holds(&out, objects, triangles, materials);
    }
    for (setup, objects) in [
        (
            "t = D.curves.new('T', 'FONT')\nt.body = 'ab'\nC.scene.collection.objects.link(D.objects.new('Text', t))",
            2,
        ),
        ("bpy.ops.surface.primitive_nurbs_surface_sphere_add()", 2),
        (
            "bpy.ops.object.metaball_add()\nbpy.ops.object.metaball_add(location=(5, 0, 0))",
            3,
        ),
    ] {
        let out = switched(
            &mut mcp,
            &dir,
            "fbx",
            &format!("cube('Box')\n{setup}"),
            converted.clone(),
        );
        let verify = &out.data["verify"];
        assert_eq!(verify["expected"]["objects"], objects, "{}", out.text);
        assert!(
            verify["imported"]["triangles"].as_u64().unwrap() > 12,
            "{}",
            out.text
        );
        assert_eq!(verify["expected"], verify["imported"], "{}", out.text);
        assert_eq!(verify["parity"], true, "{}", out.text);
    }
    // Two empties instance a mirrored cube that is in no scene, and Geometry
    // Nodes instance a mesh object on the two points of another.
    let kit = "k = D.collections.new('Kit')\nb = cube('InKit', k, mirror=True)\nfor name in ('A', 'B'):\n    e = D.objects.new(name, None)\n    C.scene.collection.objects.link(e)\n    e.instance_type, e.instance_collection = 'COLLECTION', k";
    let out = switched(&mut mcp, &dir, "fbx", kit, json!({}));
    holds(&out, 2, 48, 0);
    let nodes = "b = cube('Stamp')\ng = D.node_groups.new('Scatter', 'GeometryNodeTree')\ng.interface.new_socket('Geometry', in_out='INPUT', socket_type='NodeSocketGeometry')\ng.interface.new_socket('Geometry', in_out='OUTPUT', socket_type='NodeSocketGeometry')\nn = g.nodes\ninp, out, put, info = n.new('NodeGroupInput'), n.new('NodeGroupOutput'), n.new('GeometryNodeInstanceOnPoints'), n.new('GeometryNodeObjectInfo')\ninfo.inputs['Object'].default_value = b\ng.links.new(inp.outputs[0], put.inputs['Points'])\ng.links.new(info.outputs['Geometry'], put.inputs['Instance'])\ng.links.new(put.outputs[0], out.inputs[0])\nme = D.meshes.new('Spots')\nme.from_pydata([(3, 0, 0), (6, 0, 0)], [], [])\no = D.objects.new('Spots', me)\nC.scene.collection.objects.link(o)\no.modifiers.new('G', 'NODES').node_group = g";
    let out = switched(&mut mcp, &dir, "fbx", nodes, json!({}));
    let verify = &out.data["verify"];
    assert_eq!(verify["expected"], verify["imported"], "{}", out.text);
    assert_eq!(verify["parity"], true, "{}", out.text);
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn indexed_key_preserves_other_components() {
    let mut mcp = Mcp::start_with(&["--factory-startup"]);
    mcp.ok("session", json!({"action":"launch","headless":true}));
    for (index, interpolation) in [(1, "CONSTANT"), (0, "LINEAR")] {
        mcp.ok(
            "animate",
            json!({"action":"key","target":"object:Cube","interpolation":interpolation,
            "keys":[{"path":"location","index":index,"frame":7,"value":3}]}),
        );
    }
    let result = mcp.ok("animate", json!({"action":"get","target":"object:Cube"}));
    mcp.ok("session", json!({"action":"close"}));
    assert!(result.text.contains("location[1]: 1 key(s) 7:3 (CONSTANT)"));
    assert!(result.text.contains("location[0]: 1 key(s) 7:3 (LINEAR)"));
}

/// The objects a .glb or .fbx file holds, by name and without bones, read
/// from the file itself.
fn held(mcp: &mut Mcp, path: &Value) -> Vec<String> {
    let out = mcp.ok(
        "exec",
        json!({"code": format!(r#"
import json, struct
path = {path}
if path.endswith('.glb'):
    with open(path, 'rb') as f:
        f.seek(12)
        size = struct.unpack('<I', f.read(4))[0]
        f.read(4)
        g = json.loads(f.read(size))
    bones = {{j for s in g.get('skins', []) for j in s['joints']}}
    names = [n['name'] for i, n in enumerate(g['nodes']) if i not in bones]
else:
    from io_scene_fbx import parse_fbx
    part = {{e.id: e.elems for e in parse_fbx.parse(path)[0].elems}}
    names = [e.props[1].split(b'\0')[0].decode() for e in part[b'Objects'] if e.id == b'Model' and e.props[2] != b'LimbNode']
print('HELD', json.dumps(sorted(names)))
"#), "read_only": true}),
    );
    let line = out.text.lines().find_map(|l| l.split_once("HELD "));
    serde_json::from_str(line.expect(&out.text).1).unwrap()
}

#[test]
#[ignore = "needs Blender installed"]
fn verified_export_reports_left_out_objects_and_losses_together() {
    let (mut mcp, dir) = choice_session("together");
    // Gone (24 triangles, 12 without its Mirror) is in an excluded
    // collection, Half is disabled in viewports, Body loses its shape key to
    // the modifier before the Armature, and Pipe (8 triangles), Text and Ball
    // are converted to meshes.
    let setup = "c = coll()\ncube('Gone', c, mirror=True)\noff()\ncube('Box')\ncube('Half', mirror=True).hide_viewport = True\nbody('Body', ('Smile',), rig(), triangulate=True)\ncurve('Pipe').data.materials.append(D.materials.new('M'))\nt = D.curves.new('T', 'FONT')\nt.body = 'ab'\nC.scene.collection.objects.link(D.objects.new('Text', t))\nbpy.ops.object.metaball_add(location=(5, 0, 0))\nC.object.name = 'Ball'\nfor name, data in (('Cam', D.cameras.new('Cam')), ('Sun', D.lights.new('Sun', 'SUN'))):\n    C.scene.collection.objects.link(D.objects.new(name, data))";
    let half = json!({"object": "Half", "modifiers": ["Mirror"]});
    let gone = json!({"object": "Gone", "modifiers": ["Mirror"]});

    let out = switched(&mut mcp, &dir, "fbx", setup, json!({"preset": null}));
    let verify = &out.data["verify"];
    assert_eq!(
        held(&mut mcp, &out.data["path"]),
        [
            "Ball", "Body", "Box", "Cam", "Half", "Pipe", "Rig", "Sun", "Text"
        ]
    );
    assert_eq!(out.data["objects"], 9, "{}", out.text);
    assert_eq!(
        out.data["left_out"],
        json!([{"name": "Gone", "reason": "in an excluded collection"}]),
        "{}",
        out.text
    );
    // Body, Box, Half, and the converted Ball, Pipe and Text.
    assert_eq!(verify["expected"]["objects"], 6, "{}", out.text);
    lost(&out, json!([half]));
    let rig = rig_failure(&out, "lost");
    assert_eq!(
        rig["shape_keys"]["lost"],
        json!([{"object": "Body", "name": "Smile"}]),
        "{}",
        out.text
    );
    for line in [
        "FBX leaves out 1 object(s): Gone (in an excluded collection).",
        "Lost shape keys: Body: Smile.",
    ] {
        assert!(out.text.contains(line), "{}", out.text);
    }

    // glTF writes the excluded object, and no mesh for the metaball.
    let out = switched(&mut mcp, &dir, "glb", setup, json!({}));
    let verify = &out.data["verify"];
    assert_eq!(
        held(&mut mcp, &out.data["path"]),
        ["Ball", "Body", "Box", "Gone", "Half", "Pipe", "Rig", "Text"]
    );
    assert_eq!(out.data["objects"], 8, "{}", out.text);
    assert_eq!(out.data["left_out"], json!([]), "{}", out.text);
    assert_eq!(verify["expected"]["objects"], 6, "{}", out.text);
    assert_eq!(
        verify["match"],
        json!({"objects": true, "triangles": true, "materials": true}),
        "{}",
        out.text
    );
    lost(&out, json!([gone, half]));

    // Whatever the options choose, the reply counts what the file holds and
    // the check expects no more.
    for (ext, extra, names) in [
        ("fbx", json!({}), json!(["Body", "Box", "Half", "Rig"])),
        (
            "fbx",
            json!({"preset": null, "options": {"collection": "Out"}}),
            json!(["Gone"]),
        ),
        (
            "glb",
            json!({"options": {"collection": "Out"}}),
            json!(["Gone"]),
        ),
        (
            "glb",
            json!({"options": {"use_visible": true}}),
            json!(["Ball", "Body", "Box", "Pipe", "Rig", "Text"]),
        ),
        (
            "glb",
            json!({"options": {"export_cameras": true, "export_lights": true}}),
            json!([
                "Ball", "Body", "Box", "Cam", "Gone", "Half", "Pipe", "Rig", "Sun", "Text"
            ]),
        ),
    ] {
        let out = switched(&mut mcp, &dir, ext, setup, extra);
        assert_eq!(json!(held(&mut mcp, &out.data["path"])), names);
        assert_eq!(
            out.data["objects"],
            names.as_array().unwrap().len(),
            "{}",
            out.text
        );
        assert_eq!(
            out.data["verify"]["match"],
            json!({"objects": true, "triangles": true, "materials": true}),
            "{}",
            out.text
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

/// choice_session() with instanced collections: kit() is a collection that no
/// scene links, holding a cube with a material, and inst() an empty that
/// instances one.
fn instance_session(tag: &str) -> (Mcp, std::path::PathBuf) {
    let (mut mcp, dir) = choice_session(tag);
    mcp.ok(
        "exec",
        json!({"code": r#"
import builtins
def group(name, parent=None):
    c = D.collections.new(name)
    if parent:
        parent.children.link(c)
    return c
def kit(mirror=False):
    c = group('Kit')
    cube('Crate', c, mirror).data.materials.append(D.materials.new('Wood'))
    return c
def add(name, data, c):
    o = D.objects.new(name, data)
    c.objects.link(o)
    return o
def inst(name, c, where=None):
    e = add(name, None, where or C.scene.collection)
    e.instance_type, e.instance_collection = 'COLLECTION', c
    return e
def select(*names):
    C.view_layer.update()
    for o in C.view_layer.objects:
        o.select_set(o.name in names)
def scatter(name, c):
    g = D.node_groups.new('Scatter', 'GeometryNodeTree')
    for way in ('INPUT', 'OUTPUT'):
        g.interface.new_socket('Geometry', in_out=way, socket_type='NodeSocketGeometry')
    n = g.nodes
    inp, out, put, stamp = [n.new(t) for t in ('NodeGroupInput', 'NodeGroupOutput', 'GeometryNodeInstanceOnPoints', 'GeometryNodeMeshCube')]
    g.links.new(inp.outputs[0], put.inputs['Points'])
    g.links.new(stamp.outputs['Mesh'], put.inputs['Instance'])
    g.links.new(put.outputs[0], out.inputs[0])
    o = cube(name, c)
    o.modifiers.new('G', 'NODES').node_group = g
    return o
for f in (group, kit, add, inst, select, scatter):
    setattr(builtins, f.__name__, f)
"#}),
    );
    (mcp, dir)
}

#[test]
#[ignore = "needs Blender installed"]
fn gltf_verify_expects_what_collection_instances_hold() {
    let (mut mcp, dir) = instance_session("instances");
    let mut checks = Checks::default();
    let skipped = |name: &str| json!([{"name": name, "reason": "instanced, and not in the exported collection itself"}]);
    let library = json!(dir.join("kit.blend"));
    let linked = format!(
        "k = kit(True)\nD.libraries.write({library}, {{k}})\nclear()\nwith D.libraries.load({library}, link=True) as (a, b):\n    b.collections = ['Kit']\ninst('A', b.collections[0])\ncube('Box').data.materials.append(D.materials.new('Wood'))"
    );
    // (name, setup, options, objects in the file, meshes, triangles and
    // materials, left out)
    for (name, setup, options, names, geometry, left_out) in [
        (
            "one",
            "inst('A', kit())",
            json!({}),
            json!(["A", "Crate"]),
            [1, 12, 1],
            json!([]),
        ),
        (
            "twice",
            "k = kit()\ninst('A', k)\ninst('B', k).location.x = 5",
            json!({}),
            json!(["A", "B", "Crate", "Crate"]),
            [2, 24, 1],
            json!([]),
        ),
        (
            "nested",
            "k, r = kit(), group('Room')\ninst('In1', k, r)\ninst('In2', k, r)\ncube('Table', r)\ninst('A', r)",
            json!({}),
            json!(["A", "Crate", "Crate", "In1", "In2", "Table"]),
            [3, 36, 1],
            json!([]),
        ),
        (
            "offset",
            "k = kit()\nk.instance_offset = (1, 2, 3)\ninst('A', k)",
            json!({}),
            json!(["A", "Crate"]),
            [1, 12, 1],
            json!([]),
        ),
        (
            "source_in_scene",
            "k = kit()\nC.scene.collection.children.link(k)\ninst('A', k)",
            json!({}),
            json!(["A", "Crate", "Crate"]),
            [2, 24, 1],
            json!([]),
        ),
        // The instance has Blender evaluate the source, excluded or not.
        (
            "source_excluded",
            "k = kit(True)\nC.scene.collection.children.link(k)\ninst('A', k)\noff('Kit')",
            json!({}),
            json!(["A", "Crate", "Crate"]),
            [2, 48, 1],
            json!([]),
        ),
        (
            "modifiers",
            "k = kit(True)\ninst('A', k)\ninst('B', k)",
            json!({}),
            json!(["A", "B", "Crate", "Crate"]),
            [2, 48, 1],
            json!([]),
        ),
        (
            "modifiers_not_applied",
            "inst('A', kit(True))",
            json!({"export_apply": false}),
            json!(["A", "Crate"]),
            [1, 12, 1],
            json!([]),
        ),
        (
            "modifiers_on_an_object_not_shown",
            "k = kit(True)\ninst('A', k)\nD.objects['Crate'].hide_viewport = True",
            json!({}),
            json!(["A", "Crate"]),
            [1, 24, 1],
            json!([]),
        ),
        (
            "modifiers_in_a_collection_not_shown",
            "k = kit(True)\nk.hide_viewport = True\ninst('A', k)",
            json!({}),
            json!(["A", "Crate"]),
            [1, 24, 1],
            json!([]),
        ),
        (
            "subcollection_and_child",
            "k = kit()\ncube('Part', group('Sub', k))\ncube('Lid', k).parent = D.objects['Crate']\ninst('A', k)",
            json!({}),
            json!(["A", "Crate", "Lid", "Part"]),
            [3, 36, 1],
            json!([]),
        ),
        // The instance decides what is selected, not the objects in it.
        (
            "selected",
            "k = kit()\ncube('Table', k)\ninst('A', k)\ninst('B', k)\nselect('A')",
            json!({"use_selection": true}),
            json!(["A", "Crate", "Table"]),
            [2, 24, 1],
            json!([]),
        ),
        (
            "selected_source",
            "k = kit()\nC.scene.collection.children.link(k)\ninst('A', k)\nselect('Crate')",
            json!({"use_selection": true}),
            json!(["Crate"]),
            [1, 12, 1],
            json!([]),
        ),
        (
            "selected_child_of_the_empty",
            "cube('Box').parent = inst('A', kit())\nselect('Box')",
            json!({"use_selection": true}),
            json!(["Box"]),
            [1, 12, 0],
            json!([]),
        ),
        (
            "visible",
            "k = kit()\ncube('Table', k).hide_viewport = True\ninst('A', k)\ninst('B', k).hide_set(True)",
            json!({"use_visible": true}),
            json!(["A", "Crate"]),
            [1, 12, 1],
            json!([]),
        ),
        (
            "renderable",
            "k = kit()\ncube('Table', k).hide_render = True\ns = group('Sub', k)\ncube('Part', s)\ns.hide_render = True\nr = group('Room')\nfor name in ('In1', 'In2'):\n    inst(name, k, r)\nD.objects['In2'].hide_render = True\ninst('A', r)",
            json!({"use_renderable": true}),
            json!(["A", "Crate", "In1"]),
            [1, 12, 1],
            json!([]),
        ),
        // The collection's objects only, and an instance's are not.
        (
            "collection_with_the_empty",
            "x = coll('X')\ncube('Box', x)\nk = kit()\nfor name in ('A', 'B'):\n    inst(name, k, x)",
            json!({"collection": "X"}),
            json!(["A", "B", "Box"]),
            [1, 12, 0],
            skipped("Crate"),
        ),
        (
            "active_collection_with_the_empty",
            "x = coll('X')\ncube('Box', x)\ninst('A', kit(), x)\nC.view_layer.active_layer_collection = layer('X')",
            json!({"use_active_collection": true}),
            json!(["A", "Box"]),
            [1, 12, 0],
            skipped("Crate"),
        ),
        (
            "collection_with_empty_and_source",
            "x = coll('X')\nk = kit()\nx.children.link(k)\ninst('A', k, x)",
            json!({"collection": "X"}),
            json!(["A", "Crate", "Crate"]),
            [2, 24, 1],
            json!([]),
        ),
        (
            "cameras_and_lights_off",
            "k = kit()\nadd('Cam', D.cameras.new('Cam'), k)\nadd('Sun', D.lights.new('Sun', 'SUN'), k)\ninst('A', k)",
            json!({}),
            json!(["A", "Crate"]),
            [1, 12, 1],
            json!([]),
        ),
        (
            "cameras_and_lights_on",
            "k = kit()\nadd('Cam', D.cameras.new('Cam'), k)\nadd('Sun', D.lights.new('Sun', 'SUN'), k)\ninst('A', k)\ninst('B', k)",
            json!({"export_cameras": true, "export_lights": true}),
            json!(["A", "B", "Cam", "Cam", "Crate", "Crate", "Sun", "Sun"]),
            [2, 24, 1],
            json!([]),
        ),
        (
            "rig",
            "k = group('Kit')\na = rig()\nb = body('Body', (), a)\nb.parent = a\nfor o in (a, b):\n    k.objects.link(o)\n    C.scene.collection.objects.unlink(o)\ninst('A', k)\ninst('B', k)",
            json!({}),
            json!(["A", "B", "Body", "Body", "Rig", "Rig"]),
            [2, 4, 0],
            json!([]),
        ),
        // One of the two materials called Wood comes from a library.
        (
            "linked",
            linked.as_str(),
            json!({}),
            json!(["A", "Box", "Crate"]),
            [2, 36, 2],
            json!([]),
        ),
        // One node stands for the three crates.
        (
            "gpu_instancing",
            "k = kit()\nfor n in range(2):\n    add('Crate', D.meshes['Crate'], k)\ninst('A', k)",
            json!({"export_gpu_instances": true}),
            json!(["A"]),
            [3, 36, 1],
            json!([]),
        ),
    ] {
        let out = switched(&mut mcp, &dir, "glb", setup, json!({"options": options}));
        let held = json!(held(&mut mcp, &out.data["path"]));
        let objects = match name {
            "gpu_instancing" => 4,
            _ => names.as_array().unwrap().len(),
        };
        let verify = &out.data["verify"];
        let counts =
            json!({"objects": geometry[0], "triangles": geometry[1], "materials": geometry[2]});
        checks.add(
            name,
            held == names
                && out.data["objects"] == objects
                && out.data["left_out"] == left_out
                && verify["expected"] == counts
                && verify["imported"] == counts
                && verify["parity"] == true
                && verify.get("lost_modifiers").is_none()
                && verify.get("instances").is_none(),
            format!("{held} {} {}", out.text, out.data),
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
    checks.finish("INSTANCE_CHECKS");
}

#[test]
#[ignore = "needs Blender installed"]
fn gltf_verify_fails_what_collection_instances_lose() {
    let (mut mcp, dir) = instance_session("instloss");
    let mut checks = Checks::default();
    let own =
        "makes instances of its own, or can: the exporter does not write those inside an instance";
    let whole = "export_hierarchy_full_collections can change what is written of it: export without that option";
    let astray = "it or its parent is not in the scene";
    let off = "it is switched off, so Blender may not have evaluated it";
    let twice = |a: &str, b: &str| {
        format!("'{a}' holds it in both '{a}' and '{b}': remove it from one of them")
    };
    let apart = |c: &str| {
        format!(
            "it, its parent and its children are not all in '{c}': move them into one collection"
        )
    };
    // (name, setup, options, objects in the file, objects counted, meshes and
    // triangles the instances hold, meshes and triangles in the file, findings)
    for (name, setup, options, names, count, expected, imported, findings) in [
        // The exporter goes by the first collection of an object.
        (
            "first_in_another_collection",
            "z = group('Another')\ncube('Crate', z)\nk = group('Kit')\nk.objects.link(D.objects['Crate'])\ninst('A', k)",
            json!({}),
            json!(["A"]),
            1,
            [1, 12],
            [0, 0],
            json!([[
                "Crate",
                "Blender lists it in 'Another' first, not in 'Kit': remove it from 'Another', or instance a separate copy of it"
            ]]),
        ),
        (
            "in_a_subcollection_too",
            "k = kit()\ngroup('Sub', k).objects.link(D.objects['Crate'])\ninst('A', k)",
            json!({}),
            json!(["A", "Crate", "Crate"]),
            1,
            [1, 12],
            [2, 24],
            json!([["Crate", twice("Kit", "Sub")]]),
        ),
        (
            "child_in_a_subcollection",
            "k = kit()\ncube('Lid', group('Sub', k)).parent = D.objects['Crate']\ninst('A', k)",
            json!({}),
            json!(["A", "Crate", "Lid", "Lid", "Lid"]),
            1,
            [2, 24],
            [4, 48],
            json!([["Crate", apart("Kit")], ["Lid", apart("Sub")]]),
        ),
        (
            "child_outside_the_collection",
            "k = kit()\ncube('Lid', group('Another')).parent = D.objects['Crate']\ninst('A', k)",
            json!({}),
            json!(["A", "Crate", "Lid"]),
            1,
            [1, 12],
            [2, 24],
            json!([["Crate", apart("Kit")]]),
        ),
        (
            "subcollection_reached_twice",
            "k = group('Kit')\ns = group('Sub', group('Left', k))\ngroup('Right', k).children.link(s)\ncube('Part', s)\ninst('A', k)",
            json!({}),
            json!(["A", "Part", "Part"]),
            1,
            [1, 12],
            [2, 24],
            json!([["Sub", "it is in 'Kit' twice, or has the same name"]]),
        ),
        // Part is written twice in Left and not in Right: the sums agree.
        (
            "loss_and_repeat_cancel_out",
            "a, b, r = group('Kit A'), group('Kit B'), group('Room')\np = cube('Part', a)\ngroup('Sub', a).objects.link(p)\nb.objects.link(p)\ninst('Left', a, r)\ninst('Right', b, r).location.x = 10\ninst('A', r)",
            json!({}),
            json!(["A", "Left", "Part", "Part", "Right"]),
            1,
            [2, 24],
            [2, 24],
            json!([["Part", twice("Kit A", "Sub")]]),
        ),
        // With the collection hierarchy, a subcollection's objects are not
        // seen as instanced, so nothing about an instance is certain.
        (
            "collection_hierarchy",
            "k = kit()\ncube('Part', group('Sub', k))\ninst('A', k)",
            json!({"export_hierarchy_full_collections": true}),
            json!(["A", "Crate", "Part", "Scene Collection", "Sub"]),
            1,
            [2, 24],
            [2, 24],
            json!([["A", whole]]),
        ),
        (
            "hierarchy_subcollection_visible",
            "k = kit()\ncube('Part', group('Sub', k))\ninst('A', k)",
            json!({"use_visible": true, "export_hierarchy_full_collections": true}),
            json!(["A", "Crate", "Scene Collection", "Sub"]),
            1,
            [2, 24],
            [1, 12],
            json!([["A", whole]]),
        ),
        // Extra leaks out of an instance that is left out, and Wanted is lost.
        (
            "hierarchy_instance_left_out",
            "k = group('Kit')\ncube('Extra', group('Sub', k))\ninst('A', k).hide_render = True\nz = group('AAA')\nw = cube('Wanted', z)\nw.parent = add('Top', None, z)\ncoll('ZZZ').objects.link(w)",
            json!({"use_renderable": true, "export_hierarchy_full_collections": true}),
            json!(["Extra", "Scene Collection", "Sub"]),
            1,
            [1, 12],
            [1, 12],
            json!([["Wanted", astray], ["A", whole]]),
        ),
        (
            "hierarchy_from_an_unlinked_collection",
            "r = group('Root')\nk = group('Kit', r)\ninst('A', k, r)\nz = group('AAA')\nw = cube('Wanted', z)\nw.parent = add('Top', None, z)\nk.objects.link(w)",
            json!({"collection": "Root", "export_hierarchy_full_collections": true}),
            json!(["A", "Root"]),
            0,
            [0, 0],
            [0, 0],
            json!([["Root", whole]]),
        ),
        (
            "camera_on_a_missing_bone",
            "k = kit()\na = rig()\nk.objects.link(a)\nC.scene.collection.objects.unlink(a)\nc = add('Cam', D.cameras.new('Cam'), k)\nc.parent, c.parent_type, c.parent_bone = a, 'BONE', 'Deleted'\ninst('A', k)",
            json!({"export_cameras": true}),
            json!(["A", "Crate", "Rig"]),
            1,
            [1, 12],
            [1, 12],
            json!([["Cam", "its parent bone does not exist"]]),
        ),
        // Both bodies are written on the first of the two rigs.
        (
            "armature_that_is_no_parent",
            "k = group('Kit')\na = rig()\nb = body('Body', (), a)\nfor o in (a, b):\n    k.objects.link(o)\n    C.scene.collection.objects.unlink(o)\ninst('A', k)\ninst('B', k).location.x = 5",
            json!({}),
            json!(["A", "B", "Body", "Body", "Rig", "Rig"]),
            2,
            [2, 4],
            [2, 4],
            json!([["Body", "its armature is not its parent, or is left out"]]),
        ),
        (
            "child_of_an_offset_instance",
            "k = kit()\nk.instance_offset.x = 2\ncube('Box').parent = inst('A', k)",
            json!({}),
            json!(["A", "Box", "Crate"]),
            2,
            [2, 24],
            [2, 24],
            json!([[
                "A",
                "it has children, which the offset of the collection it instances moves in the file"
            ]]),
        ),
        // Blender never gave Crate its position, so it is written at 0.
        (
            "position_of_an_instance_switched_off",
            "inst('A', kit()).hide_viewport = True\nD.objects['Crate'].location.x = 3",
            json!({}),
            json!(["A", "Crate"]),
            2,
            [1, 12],
            [1, 12],
            json!([["A", off], ["Crate", off]]),
        ),
        (
            "position_in_a_collection_not_shown",
            "k = kit()\nk.hide_viewport = True\ninst('A', k)\nD.objects['Crate'].location.x = 3",
            json!({}),
            json!(["A", "Crate"]),
            2,
            [1, 12],
            [1, 12],
            json!([["Crate", off]]),
        ),
        // Six stamps, on the faces of Ground, become one.
        (
            "faces_in_an_instance",
            "k = group('Kit')\ng = cube('Ground', k)\ng.instance_type = 'FACES'\ncube('Stamp', k).parent = g\ninst('A', k)\ninst('B', k)",
            json!({}),
            json!(["A", "B", "Ground", "Ground", "Stamp", "Stamp"]),
            2,
            [4, 48],
            [4, 48],
            json!([["Ground", own]]),
        ),
        (
            "geometry_nodes_in_an_instance",
            "k = kit()\nscatter('Spots', k)\ninst('A', k)",
            json!({"export_gn_mesh": true}),
            json!(["A", "Crate", "Spots"]),
            3,
            [1, 12],
            [1, 12],
            json!([["Spots", own]]),
        ),
        (
            "particles_in_an_instance",
            "k = kit()\nD.objects['Crate'].modifiers.new('P', 'PARTICLE_SYSTEM')\np = D.objects['Crate'].particle_systems[0].settings\np.type, p.count, p.render_type, p.instance_object = 'HAIR', 5, 'OBJECT', cube('Leaf', k)\ninst('A', k)",
            json!({}),
            json!(["A", "Crate", "Leaf"]),
            1,
            [2, 24],
            [2, 24],
            json!([["Crate", own]]),
        ),
    ] {
        let out = switched(&mut mcp, &dir, "glb", setup, json!({"options": options}));
        let held = json!(held(&mut mcp, &out.data["path"]));
        let verify = &out.data["verify"];
        let findings: Vec<Value> = findings
            .as_array()
            .unwrap()
            .iter()
            .map(|f| json!({"object": f[0], "reason": f[1]}))
            .collect();
        let counted = out.data.get("not_counted").is_none();
        checks.add(
            name,
            held == names
                && out.data["objects"] == count
                && counted != out.text.contains("Objects inside collection instances are not counted: ")
                && verify["expected"]["objects"] == expected[0]
                && verify["expected"]["triangles"] == expected[1]
                && verify["imported"]["objects"] == imported[0]
                && verify["imported"]["triangles"] == imported[1]
                && verify["parity"] == false
                && verify["instances"]
                    == json!({"status": "not_verified", "count": findings.len(), "objects": findings})
                && out.text.contains("\nCollection instances: NOT VERIFIED, so parity is false. ")
                && findings
                    .iter()
                    .all(|f| out.text.contains(f["reason"].as_str().unwrap())),
            format!("{held} {} {}", out.text, out.data),
        );
    }

    // An empty on the faces of an object is written many times over.
    let setup = "g = cube('Ground')\ng.instance_type = 'FACES'\ninst('A', kit()).parent = g";
    let out = switched(&mut mcp, &dir, "glb", setup, json!({}));
    let verify = &out.data["verify"];
    checks.add(
        "instance_on_faces",
        verify["parity"] == false
            && verify["instances"]["objects"] == json!([{"object": "Ground", "reason": own}]),
        format!("{} {}", out.text, out.data),
    );

    // Blender does not evaluate what only a switched-off empty instances.
    for (name, switch) in [
        ("empty_excluded", "off()"),
        ("empty_disabled", "D.objects['A'].hide_viewport = True"),
    ] {
        let setup = format!("inst('A', kit(True), coll())\n{switch}");
        let out = switched(&mut mcp, &dir, "glb", &setup, json!({}));
        let verify = &out.data["verify"];
        checks.add(
            name,
            verify["imported"]["triangles"] == 12
                && verify["parity"] == false
                && verify["lost_modifiers"]
                    == json!({"count": 1, "objects": [{"object": "Crate", "modifiers": ["Mirror"]}]}),
            format!("{} {}", out.text, out.data),
        );
    }

    // An exporter that drops a mesh inside an instance.
    let tree = "from io_scene_gltf2.blender.exp.tree import VExportTree as T\n";
    mcp.ok(
        "exec",
        json!({"code": format!("{tree}T.kept = T.node_filter_inheritable_is_kept\nT.node_filter_inheritable_is_kept = lambda self, uuid, in_instance=False: self.nodes[uuid].blender_object.name != 'Crate' and self.kept(uuid, in_instance)")}),
    );
    let setup = "k = kit()\ncube('Table', k)\ninst('A', k)";
    let out = switched(&mut mcp, &dir, "glb", setup, json!({}));
    let held = held(&mut mcp, &out.data["path"]);
    let verify = &out.data["verify"];
    checks.add(
        "dropped_by_the_exporter",
        held == ["A", "Table"]
            && verify["expected"] == json!({"objects": 2, "triangles": 24, "materials": 1})
            && verify["imported"] == json!({"objects": 1, "triangles": 12, "materials": 0})
            && verify["parity"] == false
            && out.text.contains("): MISMATCH. "),
        format!("{held:?} {} {}", out.text, out.data),
    );
    mcp.ok(
        "exec",
        json!({"code": format!("{tree}T.node_filter_inheritable_is_kept = T.kept")}),
    );
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
    checks.finish("INSTANCE_LOSS_CHECKS");
}

#[test]
#[ignore = "needs Blender installed"]
fn gltf_export_goes_through_with_an_instance_inside_itself() {
    let (mut mcp, dir) = instance_session("instcycle");
    // The parent of the empty is in the instance, with the empty as its child.
    let setup = "clear()\np = cube('Part', group('Kit'))\ninst('A', D.collections['Kit']).parent = p\ncube('Box')";
    mcp.ok("exec", json!({"code": setup}));
    let mut args = json!({"action": "export", "path": dir.join("x.glb")});
    let out = mcp.ok("file", args.clone());
    let note = "Objects inside collection instances are not counted: A (it or its parent is not in the scene)";
    assert_eq!(out.data["objects"], 2, "{}", out.text);
    assert!(out.text.contains(note), "{}", out.text);
    let data = out.data["not_counted"].as_str();
    assert!(data.is_some_and(|n| n.starts_with(note)), "{}", out.data);
    args["verify_reimport"] = json!(true);
    let verify = &mcp.ok("file", args).data["verify"];
    assert_eq!(verify["parity"], false, "{verify}");
    assert_eq!(verify["instances"]["status"], "not_verified", "{verify}");
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn gltf_verify_survives_geometry_nodes_switched_off() {
    let (mut mcp, dir) = instance_session("instnodes");
    let off = "it is switched off, so Blender may not have evaluated it";
    for apply in [true, false] {
        let setup =
            "scatter('Spots', group('Kit'))\ninst('A', D.collections['Kit']).hide_viewport = True";
        let extra = json!({"options": {"export_apply": apply}});
        let out = switched(&mut mcp, &dir, "glb", setup, extra);
        let verify = &out.data["verify"];
        assert_eq!(verify["parity"], false, "{verify}");
        assert_eq!(
            verify["instances"]["objects"],
            json!([{"object": "A", "reason": off}, {"object": "Spots", "reason": off}]),
            "{verify}"
        );
        let lost = json!({"count": 1, "objects": [{"object": "Spots", "modifiers": ["G"]}]});
        assert_eq!(
            verify.get("lost_modifiers"),
            apply.then_some(&lost),
            "{verify}"
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn gltf_verify_passes_once_its_advice_is_followed() {
    let (mut mcp, dir) = instance_session("instadvice");
    let mut checks = Checks::default();
    mcp.ok(
        "exec",
        json!({"code": r#"
import builtins
def slide(o):
    for frame, x in ((1, 0), (10, 7)):
        o.location.x = x
        o.keyframe_insert('location', frame=frame)
def offset_kit():
    c = kit()
    c.instance_offset.x = 1
    return c
def second():
    return D.scenes.new('Second').collection
for f in (slide, offset_kit, second):
    setattr(builtins, f.__name__, f)
"#}),
    );
    let misplaced = |option: &str| {
        format!(
            "{option} misplaces what it instances, by the offset of 'Kit': set that offset to 0, or switch the option off"
        )
    };
    let flatten = misplaced("export_hierarchy_flatten_objs");
    let animated = misplaced("export_animations");
    let first = "Blender lists it in 'AAA' first, not in 'Kit': remove it from 'AAA', or instance a separate copy of it".to_string();
    let twice = "'Kit' holds it in both 'Kit' and 'Sub': remove it from one of them".to_string();
    let apart =
        "it, its parent and its children are not all in 'Kit': move them into one collection"
            .to_string();
    let scenes = "it has collection instances, and only the active scene is counted and checked: export with use_active_scene=true".to_string();
    let sorted_first = "p = cube('Crate', group('Kit'))\ngroup('AAA').objects.link(p)\ninst('A', D.collections['Kit'])";
    let in_both = "k = kit()\ngroup('Sub', k).objects.link(D.objects['Crate'])\ninst('A', k)";
    let kits = "D.collections['Kit']";
    let zero = format!("{kits}.instance_offset = (0, 0, 0)");
    let none = json!({});
    let flat = json!({"export_hierarchy_flatten_objs": true});
    let still = json!({"export_animations": false});
    let all = json!({"use_active_scene": false});
    let all_cameras = json!({"use_active_scene": false, "export_cameras": true});
    // (name, setup, options, the object named, the reason, scene objects
    // counted, what following the advice changes, and the options then)
    for (name, setup, options, object, reason, count, fix, then) in [
        (
            "other_collection_removed",
            sorted_first,
            &none,
            "Crate",
            &first,
            1,
            "D.collections['AAA'].objects.unlink(D.objects['Crate'])".to_string(),
            &none,
        ),
        (
            "other_collection_copy",
            sorted_first,
            &none,
            "Crate",
            &first,
            1,
            format!(
                "p, k = D.objects['Crate'], {kits}\nk.objects.unlink(p)\nk.objects.link(p.copy())"
            ),
            &none,
        ),
        (
            "twice_removed_from_the_subcollection",
            in_both,
            &none,
            "Crate",
            &twice,
            1,
            "D.collections['Sub'].objects.unlink(D.objects['Crate'])".to_string(),
            &none,
        ),
        (
            "twice_removed_from_the_collection",
            in_both,
            &none,
            "Crate",
            &twice,
            1,
            format!("{kits}.objects.unlink(D.objects['Crate'])"),
            &none,
        ),
        (
            "child_moved_in",
            "k = kit()\ncube('Lid', group('Another')).parent = D.objects['Crate']\ninst('A', k)",
            &none,
            "Crate",
            &apart,
            1,
            format!(
                "p = D.objects['Lid']\nD.collections['Another'].objects.unlink(p)\n{kits}.objects.link(p)"
            ),
            &none,
        ),
        (
            "flattened_offset_cleared",
            "inst('A', offset_kit())",
            &flat,
            "A",
            &flatten,
            1,
            zero.clone(),
            &flat,
        ),
        (
            "flattened_option_off",
            "inst('A', offset_kit())",
            &flat,
            "A",
            &flatten,
            1,
            String::new(),
            &none,
        ),
        (
            "nested_flattened",
            "r = group('Room')\ninst('In', offset_kit(), r)\ninst('A', r)",
            &flat,
            "In",
            &flatten,
            1,
            zero.clone(),
            &flat,
        ),
        (
            "animated_offset_cleared",
            "slide(inst('A', offset_kit()))",
            &none,
            "A",
            &animated,
            1,
            zero.clone(),
            &none,
        ),
        (
            "animated_option_off",
            "slide(inst('A', offset_kit()))",
            &none,
            "A",
            &animated,
            1,
            String::new(),
            &still,
        ),
        (
            "nested_animated",
            "r = group('Room')\nslide(inst('In', offset_kit(), r))\ninst('A', r)",
            &none,
            "In",
            &animated,
            1,
            zero.clone(),
            &none,
        ),
        (
            "animated_parent",
            "p = add('Rail', None, C.scene.collection)\ninst('A', offset_kit()).parent = p\nslide(p)",
            &none,
            "A",
            &animated,
            2,
            zero.clone(),
            &none,
        ),
        (
            "another_scene",
            "k = kit()\ninst('A', k)\ninst('Z', k, second())",
            &all,
            "Second",
            &scenes,
            1,
            String::new(),
            &none,
        ),
        // The camera of the other scene is lost, which no mesh count shows.
        (
            "camera_lost_in_another_scene",
            "inst('A', kit())\nk = group('CamKit')\no = add('Cam', D.cameras.new('Cam'), k)\ngroup('AAA').objects.link(o)\ninst('Z', k, second())",
            &all_cameras,
            "Second",
            &scenes,
            1,
            String::new(),
            &none,
        ),
        (
            "only_another_scene",
            "cube('Box')\ninst('Z', kit(), second())",
            &all,
            "Second",
            &scenes,
            1,
            String::new(),
            &none,
        ),
        // The instances of another scene do not matter where it is not
        // exported, nor does another scene without any.
        (
            "another_scene_not_exported",
            "k = kit()\ninst('A', k)\ninst('Z', k, second())",
            &none,
            "",
            &scenes,
            2,
            String::new(),
            &none,
        ),
        (
            "another_scene_without_instances",
            "inst('A', kit())\nadd('Mark', None, second())",
            &all,
            "",
            &scenes,
            2,
            String::new(),
            &all,
        ),
    ] {
        let out = switched(&mut mcp, &dir, "glb", setup, json!({"options": options}));
        let verify = &out.data["verify"];
        let refused = json!({"status": "not_verified", "count": 1, "objects": [{"object": object, "reason": reason}]});
        let note =
            format!("Objects inside collection instances are not counted: {object} ({reason}).");
        let told = if object.is_empty() {
            verify["parity"] == true && out.data.get("not_counted").is_none()
        } else {
            verify["parity"] == false
                && verify["instances"] == refused
                && out.data["not_counted"] == note
        };
        checks.add(
            name,
            told && out.data["objects"] == count,
            format!("{} {}", out.text, out.data),
        );
        mcp.ok(
            "exec",
            json!({"code": format!("{fix}\nC.view_layer.update()")}),
        );
        let after = mcp.ok(
            "file",
            json!({"action": "export", "path": dir.join("y.glb"), "verify_reimport": true, "options": then}),
        );
        checks.add(
            &format!("{name}_then_verified"),
            after.data["verify"]["parity"] == true,
            format!("{} {}", after.text, after.data),
        );
        mcp.ok(
            "exec",
            json!({"code": "if 'Second' in D.scenes:\n    D.scenes.remove(D.scenes['Second'])"}),
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
    checks.finish("INSTANCE_ADVICE_CHECKS");
}

#[test]
#[ignore = "needs Blender installed"]
fn gltf_verify_matches_a_rig_with_bone_shapes() {
    let (mut mcp, dir) = choice_session("boneshape");
    let source = dir.join("source.glb");
    let rigged = "body('Body', (), rig())";
    mcp.ok("exec", json!({"code": format!("clear()\n{rigged}")}));
    mcp.ok("file", json!({"action": "export", "path": source}));
    let mut checks = Checks::default();
    for ext in ["glb", "gltf"] {
        // An import draws its bones with an icosphere that no export writes.
        mcp.ok("exec", json!({"code": "clear()"}));
        mcp.ok("file", json!({"action": "import", "path": source}));
        let shape = mcp.ok(
            "exec",
            json!({"code": "print('SHAPES', [len(D.collections['glTF_not_exported'].objects), sorted({b.custom_shape.type for o in D.objects if o.type == 'ARMATURE' for b in o.pose.bones})])", "read_only": true}),
        );
        assert!(
            shape.text.contains("SHAPES [1, ['MESH']]"),
            "{}",
            shape.text
        );
        for name in ["imported_rig", "authored_rig"] {
            if name == "authored_rig" {
                mcp.ok("exec", json!({"code": format!("clear()\n{rigged}")}));
            }
            let path = dir.join(format!("{name}.{ext}"));
            let out = mcp.ok(
                "file",
                json!({"action": "export", "path": path, "verify_reimport": true}),
            );
            let verify = &out.data["verify"];
            let one = json!({"objects": 1, "triangles": 2, "materials": 0});
            checks.add(
                &format!("{ext}_{name}"),
                out.data["objects"] == 2
                    && verify["expected"] == one
                    && verify["imported"] == one
                    && verify["parity"] == true
                    && verify["leftovers"] == 0,
                out.text,
            );
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
    checks.finish("BONE_SHAPE_CHECKS");
}

#[test]
#[ignore = "needs Blender installed"]
fn export_counts_follow_the_selection_the_options_set() {
    let (mut mcp, dir) = choice_session("scope");
    mcp.ok(
        "exec",
        json!({"code": "clear()\nc = coll()\ncube('Gone', c)\noff()\ncube('Box')\ncam = D.objects.new('Cam', D.cameras.new('Cam'))\nC.scene.collection.objects.link(cam)\ncam.select_set(True)"}),
    );
    let gone = json!([{"name": "Gone", "reason": "in an excluded collection"}]);
    let whole = json!({"use_selection": false, "object_types": ["MESH"]});
    let mut checks = Checks::default();
    // (name, format, arguments, objects in the file, meshes, left out)
    for (name, ext, args, names, meshes, left_out) in [
        (
            "selected_overridden",
            "fbx",
            json!({"selected": true, "options": whole}),
            json!(["Box"]),
            1,
            &gone,
        ),
        (
            "named_overridden",
            "fbx",
            json!({"objects": ["Cam"], "options": whole}),
            json!(["Box"]),
            1,
            &gone,
        ),
        (
            "scene_overridden",
            "fbx",
            json!({"options": {"use_selection": true}}),
            json!(["Cam"]),
            0,
            &json!([]),
        ),
        (
            "scene_overridden_to_no_object",
            "fbx",
            json!({"options": {"use_selection": true, "object_types": ["MESH"]}}),
            json!([]),
            0,
            &json!([]),
        ),
        (
            "named",
            "fbx",
            json!({"objects": ["Box"]}),
            json!(["Box"]),
            1,
            &json!([]),
        ),
        (
            "gltf_selected_overridden",
            "glb",
            json!({"selected": true, "options": {"use_selection": false}}),
            json!(["Box", "Gone"]),
            2,
            &json!([]),
        ),
        (
            "gltf_named_overridden",
            "glb",
            json!({"objects": ["Box"], "options": {"use_selection": false}}),
            json!(["Box", "Gone"]),
            2,
            &json!([]),
        ),
        (
            "gltf_scene_overridden",
            "glb",
            json!({"options": {"use_selection": true, "export_cameras": true}}),
            json!(["Cam"]),
            0,
            &json!([]),
        ),
    ] {
        let mut args = args;
        args["action"] = json!("export");
        args["path"] = json!(dir.join(format!("{name}.{ext}")));
        args["verify_reimport"] = json!(true);
        let out = mcp.call("file", args);
        let ok = !out.error
            && json!(held(&mut mcp, &out.data["path"])) == names
            && out.data["objects"] == names.as_array().unwrap().len()
            && out.data["left_out"] == *left_out
            && out.data["verify"]["expected"]["objects"] == meshes
            && out.data["verify"]["parity"] == true;
        checks.add(name, ok, format!("{} {}", out.text, out.data));
    }
    // The whole scene holds only what the exporter skips.
    mcp.ok(
        "exec",
        json!({"code": "D.objects.remove(D.objects['Box'])"}),
    );
    let path = dir.join("none.fbx");
    let none = mcp.call(
        "file",
        json!({"action": "export", "path": path, "selected": true, "options": whole}),
    );
    checks.add(
        "nothing_to_export",
        none.error
            && none.text.contains("nothing to export")
            && none.text.contains("Gone")
            && !path.exists(),
        format!("{} {}", none.text, none.data),
    );
    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
    checks.finish("SCOPE_CHECKS");
}

/// Defines box, tube, tray and angle: meshes for the boolean tests, linked
/// into an emptied scene.
const BOOLEAN_KIT: &str = r##"import bmesh
from mathutils import Euler, Matrix
for o in list(D.objects):
    D.objects.remove(o)
def link(name, bm, at, place):
    me = D.meshes.new(name)
    bm.to_mesh(me)
    bm.free()
    o = D.objects.new(name, me)
    C.scene.collection.objects.link(o)
    o.matrix_world = place @ Matrix.Translation(at)
    return o
def box(name, size, at=(0, 0, 0), place=Matrix(), inside_out=False):
    bm = bmesh.new()
    bmesh.ops.create_cube(bm, size=size)
    if inside_out:
        bmesh.ops.reverse_faces(bm, faces=bm.faces[:])
    return link(name, bm, at, place)
def tube(name, depth, at=(0, 0, 0), place=Matrix()):
    bm = bmesh.new()
    bmesh.ops.create_cone(bm, cap_ends=True, segments=24, radius1=0.03, radius2=0.03, depth=depth)
    return link(name, bm, at, place)
def tray(name, place=Matrix()):
    bm = bmesh.new()
    bmesh.ops.create_cube(bm, size=0.2)
    top = [f for f in bm.faces if f.calc_center_median().z > 0.05]
    bmesh.ops.delete(bm, geom=top, context='FACES')
    return link(name, bm, (0, 0, 0), place)
def angle(name, place=Matrix()):
    bm = bmesh.new()
    outline = [(-.1, -.1), (.1, -.1), (.1, 0), (0, 0), (0, .1), (-.1, .1)]
    f = bm.faces.new([bm.verts.new((x, y, -.1)) for x, y in outline])
    up = bmesh.ops.extrude_face_region(bm, geom=[f])['geom']
    bmesh.ops.translate(bm, verts=[v for v in up if isinstance(v, bmesh.types.BMVert)], vec=(0, 0, .2))
    bmesh.ops.recalc_face_normals(bm, faces=bm.faces[:])
    return link(name, bm, (0, 0, 0), place)
"##;

/// Runs a boolean with E2E_Tool on the targets, after building the scene.
fn boolean_case(mcp: &mut Mcp, scene: &str, targets: Value, mode: &str, more: Value) -> Outcome {
    mcp.ok("exec", json!({"code": format!("{BOOLEAN_KIT}{scene}")}));
    let mut args = json!({"objects": targets, "op": "boolean", "other": "E2E_Tool", "mode": mode});
    args.as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    mcp.call("mesh_edit", args)
}

fn has_object(mcp: &mut Mcp, name: &str) -> bool {
    let code = format!("D.objects.get('{name}') is not None");
    let out = mcp.ok("exec", json!({"code": code, "read_only": true}));
    out.text.contains("True")
}

/// What one closed target must report after a boolean.
struct Cut {
    name: &'static str,
    scene: &'static str,
    mode: &'static str,
    before: f64,
    after: f64,
    /// Solid pieces, sealed cavities and through-holes of the result.
    facts: [u64; 3],
    /// Part of the warning, or none; with one the cutter is kept.
    warning: &'static str,
}

impl Cut {
    /// The reply has the warning, or none at all when there is none to give.
    fn warned_in(&self, text: &str) -> bool {
        text.contains("WARNING") != self.warning.is_empty() && text.contains(self.warning)
    }
}

#[test]
#[ignore = "needs Blender installed"]
fn mesh_edit_boolean_reports_what_it_did_to_the_solid() {
    const MISSED: &str = "WARNING: the geometry did not change";
    let cut = |name, scene, mode, after, facts, warning| Cut {
        name,
        scene,
        mode,
        before: 0.008,
        after,
        facts,
        warning,
    };
    // A 0.2 m cube is 0.008 m3; the 24-sided tube of radius 0.03 takes
    // 0.000559 m3 out of it over its whole height.
    let mut cases = vec![
        cut(
            "missed_cut",
            "box('E2E_A', .2, place=P)\nbox('E2E_Tool', .1, (1, 0, 0), P)",
            "difference",
            0.008,
            [1, 0, 0],
            MISSED,
        ),
        cut(
            "touching_cut",
            "box('E2E_A', .2, place=P)\nbox('E2E_Tool', .1, (.15, 0, 0), P)",
            "difference",
            0.008,
            [1, 0, 0],
            MISSED,
        ),
        cut(
            "half_cut",
            "box('E2E_A', .2, place=P)\nbox('E2E_Tool', .4, (.2, 0, 0), P)",
            "difference",
            0.004,
            [1, 0, 0],
            "",
        ),
        cut(
            "split_cut",
            "box('E2E_A', .2, place=P)\nbox('E2E_Tool', .4, (0, 0, 0), P @ Matrix.Diagonal((.25, 1, 1, 1)))",
            "difference",
            0.004,
            [2, 0, 0],
            "",
        ),
        cut(
            "through_hole",
            "box('E2E_A', .2, place=P)\ntube('E2E_Tool', .5, place=P)",
            "difference",
            0.007441,
            [1, 0, 1],
            "",
        ),
        cut(
            "blind_hole",
            "box('E2E_A', .2, place=P)\ntube('E2E_Tool', .2, (0, 0, .1), P)",
            "difference",
            0.00772,
            [1, 0, 0],
            "",
        ),
        cut(
            "sealed_cavity",
            "box('E2E_A', .2, place=P)\nbox('E2E_Tool', .1, place=P)",
            "difference",
            0.007,
            [1, 1, 0],
            "",
        ),
        cut(
            "missed_union",
            "box('E2E_A', .2, place=P)\nbox('E2E_Tool', .1, (1, 0, 0), P)",
            "union",
            0.009,
            [2, 0, 0],
            "WARNING: the union left more solid pieces than before (1 -> 2)",
        ),
        cut(
            "joined_union",
            "box('E2E_A', .2, place=P)\nbox('E2E_Tool', .1, (.1, 0, 0), P)",
            "union",
            0.0085,
            [1, 0, 0],
            "",
        ),
        cut(
            "swallowed_union",
            "box('E2E_A', .2, place=P)\nbox('E2E_Tool', .1, place=P)",
            "union",
            0.008,
            [1, 0, 0],
            MISSED,
        ),
        cut(
            "kept_overlap",
            "box('E2E_A', .2, place=P)\nbox('E2E_Tool', .1, (.1, 0, 0), P)",
            "intersect",
            0.0005,
            [1, 0, 0],
            "",
        ),
    ];
    // The cutter sits in the notch of an L: inside its bounding box, but not
    // touching it.
    cases.push(Cut {
        before: 0.006,
        ..cut(
            "cut_in_the_notch",
            "angle('E2E_A', P)\nbox('E2E_Tool', .05, (.05, .05, 0), P)",
            "difference",
            0.006,
            [1, 0, 0],
            MISSED,
        )
    });
    // Moved, turned, stretched to 1.5 times the volume, and all of that
    // mirrored: the verdicts stay the same.
    let places = [
        ("at_origin", "P = Matrix()\n", 1.0),
        (
            "transformed",
            "P = Matrix.LocRotScale((3, -2, 1), Euler((.4, .7, -.3)), (1.5, .5, 2))\n",
            1.5,
        ),
        (
            "mirrored",
            "P = Matrix.LocRotScale((3, -2, 1), Euler((.4, .7, -.3)), (-1.5, .5, 2))\n",
            1.5,
        ),
    ];
    let near = |v: &Value, want: f64| v.as_f64().is_some_and(|v| (v - want).abs() < 2e-6);

    let mut checks = Checks::default();
    let mut mcp = Mcp::start_with(&["--factory-startup"]);
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    for solver in ["EXACT", "MANIFOLD"] {
        for (place, matrix, grown) in places {
            for c in &cases {
                let scene = format!("{matrix}{}", c.scene);
                let out = boolean_case(
                    &mut mcp,
                    &scene,
                    json!(["E2E_A"]),
                    c.mode,
                    json!({"solver": solver}),
                );
                let row = &out.data["objects"][0]["boolean"];
                let kept = has_object(&mut mcp, "E2E_Tool");
                let failed = !c.warning.is_empty();
                let ok = !out.error
                    && row["checked"] == true
                    && row["solver"] == solver
                    && row["changed"] == (c.warning != MISSED)
                    && near(&row["before"]["volume"], c.before * grown)
                    && near(&row["after"]["volume"], c.after * grown)
                    && row["after"]["pieces"] == c.facts[0]
                    && row["after"]["cavities"] == c.facts[1]
                    && row["after"]["through_holes"] == c.facts[2]
                    && c.warned_in(&out.text)
                    && kept == failed
                    && out.text.contains("Kept the cutter E2E_Tool: check E2E_A") == failed
                    && out.data["failed_targets"]
                        == if failed { json!(["E2E_A"]) } else { json!([]) }
                    && out.data["removed_cutter"]
                        == if failed {
                            Value::Null
                        } else {
                            json!("E2E_Tool")
                        };
                checks.add(
                    &format!("{}_{solver}_{place}", c.name),
                    ok,
                    format!("cutter kept: {kept}; {} {}", out.text, out.data),
                );

                // As a live modifier the same facts, against the mesh without
                // it, and the cutter always stays.
                let live = boolean_case(
                    &mut mcp,
                    &scene,
                    json!(["E2E_A"]),
                    c.mode,
                    json!({"solver": solver, "keep_modifier": true}),
                );
                let row_live = &live.data["objects"][0];
                let ok = !live.error
                    && row_live["modifier"] == "Boolean"
                    && row_live["before"] == row_live["after"]
                    && row_live["boolean"]["checked"] == true
                    && row_live["boolean"] == *row
                    && live.data["failed_targets"] == out.data["failed_targets"]
                    && c.warned_in(&live.text)
                    && has_object(&mut mcp, "E2E_Tool");
                checks.add(
                    &format!("{}_{solver}_{place}_modifier", c.name),
                    ok,
                    format!("{} {}", live.text, live.data),
                );
            }
        }

        // Two targets, one missed: the cutter stays and only that one is named.
        let two = boolean_case(
            &mut mcp,
            "box('E2E_A', .2)\nbox('E2E_B', .2, (2, 0, 0))\ntube('E2E_Tool', .5)",
            json!(["E2E_A", "E2E_B"]),
            "difference",
            json!({"solver": solver}),
        );
        let ok = !two.error
            && two.data["failed_targets"] == json!(["E2E_B"])
            && two.data["objects"][0]["boolean"]["changed"] == true
            && two.data["objects"][1]["boolean"]["changed"] == false
            && two.data["removed_cutter"].is_null()
            && two.text.contains("Kept the cutter E2E_Tool: check E2E_B.")
            && has_object(&mut mcp, "E2E_Tool");
        checks.add(
            &format!("two_targets_one_missed_{solver}"),
            ok,
            format!("{} {}", two.text, two.data),
        );
    }

    // An open target: no volume, but a miss is still seen. MANIFOLD refuses
    // open meshes, so nothing may change then.
    const TRAY_CUT: &str = "tray('E2E_A')\ntube('E2E_Tool', .3, (0, 0, -.1))";
    let open = boolean_case(
        &mut mcp,
        TRAY_CUT,
        json!(["E2E_A"]),
        "difference",
        json!({}),
    );
    let row = &open.data["objects"][0]["boolean"];
    let ok = !open.error
        && row["checked"] == false
        && row["changed"] == true
        && row["before"].is_null()
        && open.text.contains("volume and holes not checked")
        && !open.text.contains("WARNING")
        && open.data["removed_cutter"] == "E2E_Tool";
    checks.add(
        "open_target_EXACT",
        ok,
        format!("{} {}", open.text, open.data),
    );
    let missed = boolean_case(
        &mut mcp,
        "tray('E2E_A')\ntube('E2E_Tool', .3, (1, 0, 0))",
        json!(["E2E_A"]),
        "difference",
        json!({}),
    );
    let ok = !missed.error
        && missed.data["objects"][0]["boolean"]["changed"] == false
        && missed.text.contains(MISSED)
        && missed.text.contains("volume and holes not checked")
        && missed.data["failed_targets"] == json!(["E2E_A"])
        && has_object(&mut mcp, "E2E_Tool");
    checks.add(
        "open_target_missed_EXACT",
        ok,
        format!("{} {}", missed.text, missed.data),
    );
    let refused = boolean_case(
        &mut mcp,
        TRAY_CUT,
        json!(["E2E_A"]),
        "difference",
        json!({"solver": "MANIFOLD"}),
    );
    let left = mcp.ok(
        "exec",
        json!({"code": "len(D.objects['E2E_A'].data.polygons)", "read_only": true}),
    );
    checks.add(
        "open_target_MANIFOLD",
        refused.error && left.text.contains("=> 5") && has_object(&mut mcp, "E2E_Tool"),
        refused.text,
    );

    // A cutter with its normals inside out: MANIFOLD adds where it should
    // remove, and removes where it should add.
    for (mode, after, warning) in [
        (
            "difference",
            0.0085,
            "WARNING: the subtraction raised the volume",
        ),
        ("union", 0.0075, "WARNING: the union lowered the volume"),
    ] {
        let out = boolean_case(
            &mut mcp,
            "box('E2E_A', .2)\nbox('E2E_Tool', .1, (.1, 0, 0), inside_out=True)",
            json!(["E2E_A"]),
            mode,
            json!({"solver": "MANIFOLD"}),
        );
        let ok = !out.error
            && near(&out.data["objects"][0]["boolean"]["after"]["volume"], after)
            && out.text.contains(warning)
            && out.data["failed_targets"] == json!(["E2E_A"])
            && has_object(&mut mcp, "E2E_Tool");
        checks.add(
            &format!("wrong_way_{mode}"),
            ok,
            format!("{} {}", out.text, out.data),
        );
    }

    // Blender does not evaluate a target disabled in viewports: a live
    // modifier on it is not called a miss.
    let hidden = boolean_case(
        &mut mcp,
        "box('E2E_A', .2).hide_viewport = True\ntube('E2E_Tool', .5)",
        json!(["E2E_A"]),
        "difference",
        json!({"keep_modifier": true}),
    );
    let row = &hidden.data["objects"][0]["boolean"];
    let ok = !hidden.error
        && row["changed"].is_null()
        && row["checked"] == false
        && hidden.text.contains("result not checked")
        && !hidden.text.contains("WARNING");
    checks.add(
        "disabled_target_modifier",
        ok,
        format!("{} {}", hidden.text, hidden.data),
    );
    mcp.ok("session", json!({"action": "close"}));
    checks.finish("BOOLEAN_CHECKS");
}

#[test]
#[ignore = "needs Blender installed"]
fn mesh_edit_manifold_boolean_is_right_on_mirrored_objects() {
    let mut checks = Checks::default();
    let mut mcp = Mcp::start_with(&["--factory-startup"]);
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    for (mode, want) in [("difference", 0.007441), ("union", 0.008559)] {
        for (who, a, tool) in [
            ("neither", 1, 1),
            ("target", -1, 1),
            ("cutter", 1, -1),
            ("both", -1, -1),
        ] {
            for solver in ["MANIFOLD", "EXACT"] {
                // As much of the tube sticks out of the cube as is inside.
                let scene = format!(
                    "box('E2E_A', .2).scale.x = {a}\ntube('E2E_Tool', .4).scale.x = {tool}"
                );
                let out = boolean_case(
                    &mut mcp,
                    &scene,
                    json!(["E2E_A"]),
                    mode,
                    json!({"solver": solver}),
                );
                // Measured by Blender, not by the reply.
                let measured = mcp.ok(
                    "exec",
                    json!({"code": "import bmesh\nbm = bmesh.new()\nbm.from_mesh(D.objects['E2E_A'].data)\nv = bm.calc_volume()\nbm.free()\nround(v, 6)",
                           "read_only": true}),
                );
                let one_mirrored = a * tool < 0;
                let switched = solver == "MANIFOLD" && one_mirrored;
                let row = &out.data["objects"][0]["boolean"];
                let ok = !out.error
                    && measured.text.contains(&format!("=> {want}"))
                    && row["after"]["volume"]
                        .as_f64()
                        .is_some_and(|v| (v - want).abs() < 1e-6)
                    && out.text.contains("used EXACT: MANIFOLD is wrong") == switched
                    && row["solver"] == if switched { "EXACT" } else { solver }
                    && row["solver_replaced"]
                        == if switched {
                            json!("MANIFOLD")
                        } else {
                            Value::Null
                        }
                    && !out.text.contains("WARNING");
                checks.add(
                    &format!("{mode}_{who}_{solver}"),
                    ok,
                    format!(
                        "measured {}; {} {}",
                        measured.text.trim(),
                        out.text,
                        out.data
                    ),
                );
            }
        }
    }
    // The switch is made per target, and holds for a live modifier.
    let live = boolean_case(
        &mut mcp,
        "box('E2E_A', .2)\nbox('E2E_B', .2).scale.y = -1\ntube('E2E_Tool', .5)",
        json!(["E2E_A", "E2E_B"]),
        "difference",
        json!({"solver": "MANIFOLD", "keep_modifier": true}),
    );
    let solvers = mcp.ok(
        "exec",
        json!({"code": "[D.objects[n].modifiers['Boolean'].solver for n in ('E2E_A', 'E2E_B')]", "read_only": true}),
    );
    checks.add(
        "per_target_modifier",
        !live.error
            && solvers.text.contains("['MANIFOLD', 'EXACT']")
            && live.text.matches("used EXACT: MANIFOLD is wrong").count() == 1,
        format!("{} {}", solvers.text, live.text),
    );
    mcp.ok("session", json!({"action": "close"}));
    checks.finish("MIRROR_CHECKS");
}

#[test]
#[ignore = "needs Blender installed"]
fn mesh_edit_boolean_report_holds_in_hard_cases() {
    const MISSED: &str = "WARNING: the geometry did not change";
    let mut checks = Checks::default();
    let mut mcp = Mcp::start_with(&["--factory-startup"]);
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let near = |v: &Value, want: f64| v.as_f64().is_some_and(|v| (v - want).abs() < 2e-6 * want);
    let one = || json!(["E2E_A"]);

    for solver in ["EXACT", "MANIFOLD"] {
        // Every vertex of the hole is there before the cut, and the walls
        // have the area the two openings lose.
        let out = boolean_case(
            &mut mcp,
            "bm = bmesh.new()
bmesh.ops.create_cube(bm, size=3)
bmesh.ops.subdivide_edges(bm, edges=bm.edges[:], cuts=2, use_grid_fill=True)
for v in bm.verts:
    v.co.z /= 6
link('E2E_A', bm, (0, 0, 0), Matrix())
box('E2E_Tool', 1)",
            one(),
            "difference",
            json!({"solver": solver}),
        );
        let row = &out.data["objects"][0]["boolean"];
        checks.add(
            &format!("hole_through_existing_vertices_{solver}"),
            !out.error
                && row["changed"] == true
                && near(&row["before"]["volume"], 4.5)
                && near(&row["after"]["volume"], 4.0)
                && row["after"]["through_holes"] == 1
                && !out.text.contains("WARNING")
                && out.data["removed_cutter"] == "E2E_Tool",
            format!("{} {}", out.text, out.data),
        );

        // Faces that are not flat are measured by the triangles Blender
        // divides them into, and a cut that misses them is still a miss.
        let out = boolean_case(
            &mut mcp,
            "box('E2E_A', 2).data.vertices[7].co.z += 1\nbox('E2E_Tool', 1, (5, 0, 0))",
            one(),
            "difference",
            json!({"solver": solver}),
        );
        let row = &out.data["objects"][0]["boolean"];
        checks.add(
            &format!("bent_faces_{solver}"),
            !out.error && near(&row["before"]["volume"], 28.0 / 3.0) && out.text.contains(MISSED),
            format!("{} {}", out.text, out.data),
        );
        let out = boolean_case(
            &mut mcp,
            "import random
random.seed(1)
bm = bmesh.new()
bmesh.ops.create_cube(bm, size=2)
bmesh.ops.subdivide_edges(bm, edges=bm.edges[:], cuts=4, use_grid_fill=True)
for v in bm.verts:
    v.co += Matrix.Diagonal([random.uniform(-.1, .1) for _ in range(3)]) @ v.co
link('E2E_A', bm, (0, 0, 0), Matrix())
box('E2E_Tool', 1, (5, 0, 0))",
            one(),
            "difference",
            json!({"solver": solver}),
        );
        checks.add(
            &format!("uneven_faces_missed_{solver}"),
            !out.error && out.text.contains(MISSED) && has_object(&mut mcp, "E2E_Tool"),
            format!("{} {}", out.text, out.data),
        );

        // Two boxes in one mesh, the second inside out: no volume to speak of.
        const TWO: &str = "bm = bmesh.new()
bmesh.ops.create_cube(bm, size=2)
bmesh.ops.create_cube(bm, size=2, matrix=Matrix.Translation((4, 0, 0)))
bmesh.ops.reverse_faces(bm, faces=[f for f in bm.faces if f.calc_center_median().x > 2])
link('E2E_A', bm, (0, 0, 0), Matrix())
";
        for (name, tool, missed) in [("cut", 1, false), ("missed", 9, true)] {
            let out = boolean_case(
                &mut mcp,
                &format!("{TWO}box('E2E_Tool', 1, ({tool}, 0, 0))"),
                one(),
                "difference",
                json!({"solver": solver}),
            );
            let row = &out.data["objects"][0]["boolean"];
            checks.add(
                &format!("mixed_orientation_{name}_{solver}"),
                !out.error
                    && row["checked"] == false
                    && row["before"].is_null()
                    && row["changed"] == !missed
                    && out.text.contains(
                        "volume and holes not checked: the target has 1 piece(s) facing inward",
                    )
                    && !out.text.contains('%')
                    && out.text.contains("WARNING") == missed
                    && has_object(&mut mcp, "E2E_Tool") == missed,
                format!("{} {}", out.text, out.data),
            );
        }
    }

    // Mesh data far from the origin of its object: positions are coarse
    // there, but a cut that adds half a cubic metre is seen.
    let out = boolean_case(
        &mut mcp,
        "box('E2E_A', 2).data.transform(Matrix.Translation((1000000, 0, 0)))
box('E2E_Tool', 1, (1000001, 0, 0), inside_out=True)",
        one(),
        "difference",
        json!({"solver": "MANIFOLD"}),
    );
    let row = &out.data["objects"][0]["boolean"];
    checks.add(
        "wrong_way_far_from_the_origin",
        !out.error
            && near(&row["after"]["volume"], 8.5)
            && out
                .text
                .contains("WARNING: the subtraction raised the volume")
            && has_object(&mut mcp, "E2E_Tool"),
        format!("{} {}", out.text, out.data),
    );

    // A cutter with its normals inside out turns part of a sound target
    // inward: that is a bad result, not one that was merely not checked.
    for (solver, x) in [("MANIFOLD", 0), ("MANIFOLD", 1000), ("FAST", 0)] {
        let out = boolean_case(
            &mut mcp,
            &format!(
                "box('E2E_A', 2).data.transform(Matrix.Translation(({x}, 0, 0)))
box('E2E_Tool', 1, ({x} + 1, 0, 0), inside_out=True)"
            ),
            one(),
            "union",
            json!({"solver": solver}),
        );
        checks.add(
            &format!("inward_cutter_union_at_{x}_{solver}"),
            !out.error
                && out.data["objects"][0]["boolean"]["checked"] == false
                && out.text.contains("WARNING: the result now has ")
                && out.text.contains("the cutter probably faces inward")
                && out.data["failed_targets"] == json!(["E2E_A"])
                && has_object(&mut mcp, "E2E_Tool"),
            format!("{} {}", out.text, out.data),
        );
    }

    // A narrow hole through a wide plate: turning the plate does not make its
    // volume less certain, and a small change is not printed as none.
    for (name, turn, thick, after, says) in [
        (
            "thin_plate_upright",
            "0, 0, 0",
            0.002,
            0.001_999_975,
            "0.002 -> 0.00199998 m3 (-0.0012%)",
        ),
        (
            "thin_plate_turned",
            ".4, .7, .2",
            0.002,
            0.001_999_975,
            "0.002 -> 0.00199998 m3 (-0.0012%)",
        ),
        (
            "small_hole_text",
            "0, 0, 0",
            0.05,
            0.049_999_38,
            "0.05 -> 0.049999 m3 (-0.0012%)",
        ),
    ] {
        for solver in ["EXACT", "MANIFOLD"] {
            let out = boolean_case(
                &mut mcp,
                &format!(
                    "P = Euler(({turn})).to_matrix().to_4x4()
for v in box('E2E_A', 1, place=P).data.vertices:
    v.co.z *= {thick}
bm = bmesh.new()
bmesh.ops.create_cone(bm, cap_ends=True, segments=24, radius1=.002, radius2=.002, depth=.2)
link('E2E_Tool', bm, (0, 0, 0), P)"
                ),
                one(),
                "difference",
                json!({"solver": solver}),
            );
            let row = &out.data["objects"][0]["boolean"];
            checks.add(
                &format!("{name}_{solver}"),
                !out.error
                    && row["changed"] == true
                    && near(&row["after"]["volume"], after)
                    && row["after"]["through_holes"] == 1
                    && out.text.contains(&format!("volume {says}"))
                    && !out.text.contains("WARNING")
                    && out.data["removed_cutter"] == "E2E_Tool",
                format!("{} {}", out.text, out.data),
            );
        }
    }

    // The line from the cavity's first corner leaves through the diagonal of
    // the outer top face.
    let out = boolean_case(
        &mut mcp,
        "x, y, z, s = 327651, 141592, -1000000, 100000
bm = bmesh.new()
bmesh.ops.create_cube(bm, size=2000000, matrix=Matrix.Translation((0, 0, -1000000)))
v = [bm.verts.new((x + a * s, y + b * s, z + c * s)) for c in (0, 1) for a, b in ((0, 0), (1, 0), (1, 1), (0, 1))]
for f in ((0, 1, 2, 3), (4, 7, 6, 5), (0, 4, 5, 1), (1, 5, 6, 2), (2, 6, 7, 3), (3, 7, 4, 0)):
    bm.faces.new([v[i] for i in f])
link('E2E_A', bm, (0, 0, 0), Matrix())
box('E2E_Tool', 1000, (3000000, 0, 0))",
        one(),
        "difference",
        json!({}),
    );
    let row = &out.data["objects"][0]["boolean"];
    checks.add(
        "cavity_under_a_diagonal",
        !out.error && row["before"]["pieces"] == 1 && row["before"]["cavities"] == 1,
        format!("{} {}", out.text, out.data),
    );

    // A dent a millimetre deep in a cube of two kilometres.
    let out = boolean_case(
        &mut mcp,
        "box('E2E_A', 2000)\nbox('E2E_Tool', .5, (0, 0, 1000.249))",
        one(),
        "difference",
        json!({}),
    );
    checks.add(
        "small_dent_in_a_large_cube",
        !out.error
            && out.data["objects"][0]["after"]["verts"] == 16
            && out.data["objects"][0]["boolean"]["changed"] == true
            && !out.text.contains(MISSED),
        format!("{} {}", out.text, out.data),
    );

    // Objects that share a mesh each get their own live modifier.
    let out = boolean_case(
        &mut mcp,
        "a = box('E2E_A', .2)
b = D.objects.new('E2E_B', a.data)
C.scene.collection.objects.link(b)
b.location.x = 2
tube('E2E_Tool', .5)",
        json!(["E2E_A", "E2E_B"]),
        "difference",
        json!({"keep_modifier": true}),
    );
    let modifiers = mcp.ok(
        "exec",
        json!({"code": "[len(D.objects[n].modifiers) for n in ('E2E_A', 'E2E_B')]", "read_only": true}),
    );
    checks.add(
        "shared_mesh_live_modifiers",
        !out.error
            && modifiers.text.contains("[1, 1]")
            && !out.text.contains("already done")
            && out.data["failed_targets"] == json!(["E2E_B"]),
        format!("{} {} {}", modifiers.text, out.text, out.data),
    );

    // Flattened to nothing: whether the cut worked is not known.
    let out = boolean_case(
        &mut mcp,
        "box('E2E_A', .2).scale.z = 0\ntube('E2E_Tool', .5)",
        one(),
        "difference",
        json!({}),
    );
    checks.add(
        "unknown_result_keeps_the_cutter",
        !out.error
            && out.data["objects"][0]["boolean"]["changed"].is_null()
            && out.text.contains("result not checked: ")
            && out.text.contains("Kept the cutter E2E_Tool: check E2E_A.")
            && has_object(&mut mcp, "E2E_Tool"),
        format!("{} {}", out.text, out.data),
    );
    mcp.ok("session", json!({"action": "close"}));
    checks.finish("HARD_CHECKS");
}

/// A cancel while a boolean reads a target to check it ends the call: it is
/// not taken for a check that failed. Neither target stays edited, whichever
/// one was being read, before its edit or after it.
#[test]
#[ignore = "needs Blender installed"]
fn mesh_edit_boolean_cancelled_during_its_check_changes_nothing() {
    let mut mcp = Mcp::start_with(&["--exec", "full"]);
    mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    // The targets differ in vertex count, and the cutter crosses both.
    let scene = "box('E2E_A', .2)
bm = bmesh.new()
bmesh.ops.create_uvsphere(bm, u_segments=32, v_segments=16, radius=.1)
link('E2E_B', bm, (.5, 0, 0), Matrix())
box('E2E_Tool', .1, (.25, 0, .1)).scale.x = 9";
    mcp.ok("exec", json!({"code": format!("{BOOLEAN_KIT}{scene}")}));
    let boolean = json!({"objects": ["E2E_A", "E2E_B"], "op": "boolean", "other": "E2E_Tool", "mode": "difference"});
    let meshes = json!({"read_only": true, "code": r#"
import hashlib
import numpy as np
def state(o):
    me = o.data
    co = np.empty(len(me.vertices) * 3, np.float32)
    me.vertices.foreach_get('co', co)
    return o.name, len(me.vertices), len(me.polygons), len(o.modifiers), hashlib.sha256(co.tobytes()).hexdigest()
sorted(state(o) for o in D.objects if o.type == 'MESH')
"#});
    let before = mcp.ok("exec", meshes.clone()).text;
    assert!(before.contains("E2E_Tool"), "{before}");
    let marker = std::env::temp_dir().join(format!("bmcp_e2e_boolean_{}", std::process::id()));
    // Every buffer of a mesh is read through builtins.memoryview, the vertex
    // positions first. This one acts once, on the positions of the named
    // target before or after its edit. wait() returns only after the cancel.
    let hook = |target: &str, edited: bool, act: &str| {
        let edited = if edited { "!=" } else { "==" };
        json!({"read_only": true, "code": format!(
            r#"
import builtins, bpy, time
marker = {}
real = builtins.memoryview
count = len(bpy.data.objects['{target}'].data.vertices)
def note(text):
    with open(marker, 'w') as f:
        f.write(text)
def spin():
    note('')
    end = time.perf_counter() + 60
    while time.perf_counter() < end: pass
    note('no cancel within 60 s')
def wait():
    # A try around the loop itself can miss it (Python 3.13).
    try:
        spin()
    except KeyboardInterrupt:
        note('cancelled')
        raise
def drop():
    try:
        wait()
    except KeyboardInterrupt:
        pass
def fail(e):
    raise e
def view(data):
    n = len(bpy.data.objects['{target}'].data.vertices)
    if n {edited} count and len(data) == n * 12:
        builtins.memoryview = real
        {act}
    return real(data)
builtins.memoryview = view
"#,
            json!(marker)
        )})
    };
    let mut wrong = Vec::new();
    let check = |mcp: &mut Mcp, wrong: &mut Vec<String>, case: &str| {
        // Another call works, and finds the scene as it was.
        let after = mcp.ok("exec", meshes.clone()).text;
        if after != before {
            wrong.push(format!("{case}: the scene changed\n{before}{after}"));
            mcp.ok("undo", json!({}));
            assert_eq!(mcp.ok("exec", meshes.clone()).text, before, "{case}");
        }
    };

    for (target, edited) in [
        ("E2E_A", false),
        ("E2E_A", true),
        ("E2E_B", false),
        ("E2E_B", true),
    ] {
        // The exception ends the read, or is dropped on the way as Blender
        // does when it prints an error of its own.
        for act in ["wait()", "drop()"] {
            let case = format!("cancelled reading {target}, edited: {edited}, {act}");
            let _ = std::fs::remove_file(&marker);
            mcp.ok("exec", hook(target, edited, act));
            let id = mcp.next;
            mcp.next += 1;
            mcp.send(&json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "mesh_edit", "arguments": boolean}
            }));
            let sent = Instant::now();
            while !marker.exists() {
                assert!(
                    sent.elapsed() < Duration::from_secs(60),
                    "{case}: not reached"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            mcp.send(&json!({
                "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}
            }));
            check(&mut mcp, &mut wrong, &case);
            let seen = std::fs::read_to_string(&marker).unwrap();
            assert_eq!(seen, "cancelled", "{case}: {wrong:?}");
            std::fs::remove_file(&marker).unwrap();
        }

        // A client never sees the bridge's reply to a request it cancelled,
        // so that is read by raising the same exception without a cancel.
        let case = format!("interrupted reading {target}, edited: {edited}");
        mcp.ok("exec", hook(target, edited, "fail(KeyboardInterrupt)"));
        let out = mcp.call("mesh_edit", boolean.clone());
        check(&mut mcp, &mut wrong, &case);
        if !out.error || !out.text.starts_with("Cancelled: interrupted") {
            wrong.push(format!("{case}: {}", out.text));
        }
    }

    // Any other failure of the check still leaves the edits in place.
    for edited in [false, true] {
        mcp.ok("exec", hook("E2E_A", edited, "fail(ValueError('no luck'))"));
        let out = mcp.ok("mesh_edit", boolean.clone());
        let rows = &out.data["objects"];
        assert_eq!(
            rows[0]["boolean"]["reason"], "Blender raised ValueError: no luck",
            "{}",
            out.text
        );
        assert!(
            out.text
                .contains("; result not checked: Blender raised ValueError: no luck"),
            "{}",
            out.text
        );
        assert_eq!(rows[1]["boolean"]["changed"], true, "{}", out.text);
        let kept = mcp.ok("exec", meshes.clone()).text;
        for row in rows.as_array().unwrap() {
            let (v, f) = (&row["after"]["verts"], &row["after"]["faces"]);
            assert_ne!(row["after"], row["before"], "{row}");
            assert!(
                kept.contains(&format!("{}, {v}, {f},", row["name"]).replace('"', "'")),
                "{row} {kept}"
            );
        }
        mcp.ok("undo", json!({}));
        assert_eq!(mcp.ok("exec", meshes.clone()).text, before);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    mcp.ok("session", json!({"action": "close"}));
}

/// The size options of a search are checked before the site or Blender is
/// asked for anything.
#[test]
fn asset_search_refuses_size_options_it_cannot_apply() {
    let mut mcp = Mcp::start();
    for (args, wanted) in [
        (json!({"min_width": -1}), "min_width must be"),
        (json!({"max_width": -0.5}), "max_width must be"),
        (
            json!({"min_width": 3, "max_width": 1}),
            "min_width 3 is larger than max_width 1",
        ),
        (
            json!({"kind": "hdri", "max_width": 3}),
            "only apply to a Poly Haven texture search",
        ),
        (
            json!({"kind": "model", "sheet": true}),
            "only apply to a Poly Haven texture search",
        ),
        (
            json!({"source": "sketchfab", "min_width": 1}),
            "only apply to a Poly Haven texture search",
        ),
        (
            json!({"source": "polypizza", "sheet": true}),
            "only apply to a Poly Haven texture search",
        ),
    ] {
        let mut call = args.clone();
        call["action"] = json!("search");
        call["query"] = json!("mud");
        let out = mcp.call("assets", call);
        assert!(
            out.error && out.text.contains(wanted),
            "{args}: {}",
            out.text
        );
    }
}

/// Two quads P and Q, each vertex weighted 0.25 in group G, and an armature A
/// with one bone, in a new file with P active.
const MODE_SCENE: &str = r#"
def add(name, data):
    o = D.objects.new(name, data)
    C.scene.collection.objects.link(o)
    return o
for name in ('P', 'Q'):
    me = D.meshes.new(name)
    me.from_pydata([(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)], [], [(0, 1, 2, 3)])
    add(name, me).vertex_groups.new(name='G').add([0, 1, 2, 3], 0.25, 'REPLACE')
a = add('A', D.armatures.new('A'))
C.view_layer.objects.active = a
bpy.ops.object.mode_set(mode='EDIT')
a.data.edit_bones.new('root').tail = (0, 0, 1)
bpy.ops.object.mode_set(mode='OBJECT')
C.view_layer.objects.active = D.objects['P']
D.objects['P'].select_set(True)
"#;

/// The mode, every object, each mesh's coordinates and weights, P's height
/// and the pose of the bone.
const MODE_READ: &str = r#"
def mesh(o):
    if o.mode == 'EDIT':
        o.update_from_editmode()
    return ([tuple(round(c, 3) for c in v.co) for v in o.data.vertices],
            [round(g.weight, 3) for v in o.data.vertices for g in v.groups])
(C.mode, sorted(D.objects.keys()), mesh(D.objects['P']), mesh(D.objects['Q']),
 round(D.objects['P'].location.z, 3),
 tuple(round(c, 3) for c in D.objects['A'].pose.bones['root'].location))
"#;

/// One ordinary edit that the undo step of the current mode holds.
const MODE_EDIT: &str = r#"
if C.mode == 'EDIT_MESH':
    bm = bmesh.from_edit_mesh(C.object.data)
    bm.verts.ensure_lookup_table()
    bm.verts[2].co.z += 1
    bmesh.update_edit_mesh(C.object.data)
else:
    D.objects['P'].location.z += 1
"#;

/// Moves vertex 1 of P in Edit Mode to the given y.
fn edit_mesh_y(y: f64) -> String {
    format!(
        "bm = bmesh.from_edit_mesh(D.objects['P'].data)\nbm.verts.ensure_lookup_table()\nbm.verts[1].co.y = {y}\nbmesh.update_edit_mesh(D.objects['P'].data)\n"
    )
}

/// What MODE_READ returns: vertex 1 and the weight of vertex 0 of P and of Q,
/// and the bone's pose along x.
fn mode_state(
    mode: &str,
    p: (f64, f64, f64),
    pw: f64,
    q: (f64, f64, f64),
    qw: f64,
    pose: f64,
) -> String {
    let mesh = |v: (f64, f64, f64), w: f64| {
        format!(
            "([(0.0, 0.0, 0.0), {v:?}, (1.0, 1.0, 0.0), (0.0, 1.0, 0.0)], [{w:?}, 0.25, 0.25, 0.25])"
        )
    };
    format!(
        "=> ('{mode}', ['A', 'P', 'Q'], {}, {}, 0.0, ({pose:?}, 0.0, 0.0))\n",
        mesh(p, pw),
        mesh(q, qw)
    )
}

/// One MCP session and what was wrong with its cases, so a run reports all.
struct Rollbacks {
    mcp: Mcp,
    wrong: Vec<String>,
}

impl Rollbacks {
    fn start() -> Self {
        let mut mcp = Mcp::start_with(&["--exec", "full", "--factory-startup"]);
        mcp.ok("session", json!({"action": "launch", "headless": true}));
        Self {
            mcp,
            wrong: Vec::new(),
        }
    }

    fn scene(&mut self) {
        self.mcp.ok(
            "file",
            json!({"action": "new", "empty": true, "discard_changes": true}),
        );
        self.run(MODE_SCENE);
    }

    /// A call that succeeds and so ends in an undo step.
    fn run(&mut self, code: &str) {
        self.mcp.ok("exec", json!({"code": code}));
    }

    /// A change that no undo step records.
    fn unrecorded(&mut self, code: &str) {
        self.mcp
            .ok("exec", json!({"code": code, "read_only": true}));
    }

    /// The text of an error too: a lost object is something wrong to report.
    fn read(&mut self) -> String {
        self.mcp
            .call("exec", json!({"code": MODE_READ, "read_only": true}))
            .text
    }

    fn state(&mut self, case: &str, when: &str, expected: &str) {
        let found = self.read();
        if found != expected {
            self.wrong
                .push(format!("{case}, {when}:\n  want {expected}  got  {found}"));
        }
    }

    /// The call fails, its reply says `claim` about the rollback, and a
    /// separate read finds `expected`. One more edit then undoes on its own.
    fn fails(&mut self, case: &str, tool: &str, args: Value, claim: &str, expected: &str) {
        self.fails_then(case, tool, args, claim, expected, expected);
    }

    /// The reply and the state of a failed call alone.
    fn reports(&mut self, case: &str, tool: &str, args: Value, claim: &str, expected: &str) {
        let out = self.mcp.call(tool, args);
        if !out.error || !out.text.contains(claim) {
            self.wrong
                .push(format!("{case}, reply lacks {claim:?}:\n  {}", out.text));
        }
        self.state(case, "after the failure", expected);
    }

    fn verdict(&self, case: &str, wrong_before: usize) {
        let word = if self.wrong.len() == wrong_before {
            "right"
        } else {
            "WRONG"
        };
        println!("CASE {word}: {case}");
    }

    /// As `fails`, where undoing the next edit reads `undone`.
    fn fails_then(
        &mut self,
        case: &str,
        tool: &str,
        args: Value,
        claim: &str,
        expected: &str,
        undone: &str,
    ) {
        let wrong_before = self.wrong.len();
        self.reports(case, tool, args, claim, expected);
        self.run(MODE_EDIT);
        if self.read() == expected {
            self.wrong
                .push(format!("{case}: the next edit did nothing"));
        }
        self.mcp.ok("undo", json!({}));
        self.state(case, "after undoing the next edit", undone);
        self.verdict(case, wrong_before);
    }

    /// What was wrong comes first: a crashed Blender cannot be closed.
    fn finish(mut self) {
        let closed = self.mcp.call("session", json!({"action": "close"}));
        assert!(self.wrong.is_empty(), "{}", self.wrong.join("\n"));
        assert!(!closed.error, "{}", closed.text);
    }
}

const EXEC_ROLLED_BACK: &str = "The scene was rolled back to its state before this call.";
const BATCH_ROLLED_BACK: &str =
    "The whole batch was rolled back: no step is applied and the scene is unchanged";
const NOT_ROLLED_BACK: &str = "Rollback was not possible: partial changes may remain.";
const RECORDED: &str =
    "Rollback was not possible: partial changes may remain, now recorded as an undo step.";

/// Weight and vertex coordinates changed in place, on two objects and a bone.
/// Nothing is created: a new data-block makes Blender save the whole file by
/// itself, which hides a rollback that cannot reach it.
const IN_PLACE: &str = "D.objects['P'].data.vertices[1].co.x = 9\nD.objects['P'].vertex_groups['G'].add([0], 0.9, 'REPLACE')\nD.objects['Q'].vertex_groups['G'].add([0], 0.7, 'REPLACE')\nD.objects['A'].pose.bones['root'].location.x = 2\n";
const ADD_HAIR: &str = "D.objects['P'].modifiers.new('hair', 'PARTICLE_SYSTEM').particle_system.settings.type = 'HAIR'";

/// Paint mode with a brush whose strokes follow a curve: its undo steps hold
/// the curve only.
fn curve_brush(mode: &str) -> String {
    format!(
        "bpy.ops.object.mode_set(mode='{mode}')\nbrush = C.tool_settings.{}.brush\nbrush.stroke_method = 'CURVE'\nif not D.paint_curves:\n    bpy.ops.paintcurve.new()\nbrush.paint_curve = D.paint_curves[0]\n",
        mode.to_lowercase()
    )
}

/// A call that began in Object Mode is undone in full, whatever mode it was
/// in when it failed.
#[test]
#[ignore = "needs Blender installed"]
fn rollback_restores_a_call_that_ended_in_another_mode() {
    let mut r = Rollbacks::start();
    let one = (1.0, 0.0, 0.0);
    let clean = mode_state("OBJECT", one, 0.25, one, 0.25, 0.0);
    let exec = |code: String| json!({"code": code});
    let step = |code: &str| json!({"op": "exec", "args": {"code": code}});
    let raise = "raise RuntimeError('boom')";
    let weigh = "D.objects['P'].vertex_groups['G'].add([0], 0.9, 'REPLACE')\n";
    let change = IN_PLACE;
    let edit = "bpy.ops.object.mode_set(mode='EDIT')\n";
    let to = |mode: &str| format!("bpy.ops.object.mode_set(mode='{mode}')\n");

    r.scene();
    r.state("setup", "as built", &clean);
    let moved = "bpy.ops.object.mode_set(mode='EDIT')\nbpy.ops.mesh.select_all(action='SELECT')\nbpy.ops.transform.translate(value=(0, 0, 3))";
    r.fails(
        "batch: a vertex, then a move in Edit Mode",
        "batch",
        json!({"steps": [step("D.objects['P'].data.vertices[1].co.x = 9"), step(moved), step(raise)]}),
        BATCH_ROLLED_BACK,
        &clean,
    );
    r.scene();
    r.fails(
        "batch: a weight, then Edit Mode",
        "batch",
        json!({"steps": [step(weigh), step(edit), step(raise)]}),
        BATCH_ROLLED_BACK,
        &clean,
    );
    r.scene();
    r.fails(
        "batch: a typed tool fails in Edit Mode",
        "batch",
        json!({"steps": [
            step(&format!("{change}{edit}")),
            {"op": "object", "args": {"action": "delete", "objects": ["Missing"]}}
        ]}),
        BATCH_ROLLED_BACK,
        &clean,
    );
    for (case, end) in [
        ("exec: Edit Mode", edit.to_string()),
        (
            "exec: two meshes in Edit Mode",
            format!("D.objects['Q'].select_set(True)\n{edit}"),
        ),
        (
            "exec: Edit Mode, object hidden",
            format!("{edit}D.objects['P'].hide_viewport = True\n"),
        ),
        ("exec: Weight Paint", to("WEIGHT_PAINT")),
        ("exec: Sculpt", to("SCULPT")),
        (
            "exec: Pose Mode",
            format!(
                "C.view_layer.objects.active = D.objects['A']\n{}",
                to("POSE")
            ),
        ),
        (
            "exec: Edit Mode, another object active",
            format!("{edit}C.view_layer.objects.active = D.objects['Q']\n"),
        ),
        (
            "exec: Edit Mode, the object deleted",
            format!("{edit}D.objects.remove(D.objects['P'])\n"),
        ),
        ("control: no mode switch", String::new()),
        (
            "control: into Edit Mode and out",
            format!("{edit}{}", to("OBJECT")),
        ),
    ] {
        r.scene();
        r.fails(
            case,
            "exec",
            exec(format!("{change}{end}{raise}")),
            EXEC_ROLLED_BACK,
            &clean,
        );
    }

    // The hair is there before the call: making it would hide the bug.
    r.scene();
    r.run(ADD_HAIR);
    r.fails(
        "exec: Particle Edit on hair",
        "exec",
        exec(format!("{change}{}{raise}", to("PARTICLE_EDIT"))),
        EXEC_ROLLED_BACK,
        &clean,
    );

    // A new object apart from the in-place changes.
    for (case, end) in [("new object, Edit Mode", edit), ("new object", "")] {
        r.scene();
        r.fails(
            case,
            "exec",
            exec(format!(
                "C.scene.collection.objects.link(D.objects.new('New', None))\n{end}{raise}"
            )),
            EXEC_ROLLED_BACK,
            &clean,
        );
    }

    // The mode of the step before was left without one of its own, so going
    // back to that step lands there. An Edit Mode step holds the edited mesh
    // only: the weight of Q that came with it would be lost.
    r.scene();
    r.run(&format!(
        "{edit}{}D.objects['Q'].vertex_groups['G'].add([0], 0.9, 'REPLACE')",
        edit_mesh_y(5.0)
    ));
    r.unrecorded(&to("OBJECT"));
    r.fails(
        "after an Edit Mode step",
        "exec",
        exec(format!("D.objects['Q'].data.vertices[1].co.x = 7\n{raise}")),
        RECORDED,
        &mode_state("OBJECT", (1.0, 5.0, 0.0), 0.25, (7.0, 0.0, 0.0), 0.9, 0.0),
    );
    // The same for the steps of a curve brush. The second call in the mode has
    // no whole-file step of its own, so its weight of Q would be lost.
    r.scene();
    r.run(&curve_brush("WEIGHT_PAINT"));
    r.run("D.objects['Q'].vertex_groups['G'].add([0], 0.9, 'REPLACE')");
    r.unrecorded(&format!(
        "C.tool_settings.weight_paint.brush.stroke_method = 'SPACE'\n{}",
        to("OBJECT")
    ));
    r.fails(
        "after a curve brush step",
        "exec",
        exec(format!("D.objects['Q'].data.vertices[1].co.x = 7\n{raise}")),
        RECORDED,
        &mode_state("OBJECT", one, 0.25, (7.0, 0.0, 0.0), 0.9, 0.0),
    );
    r.scene();
    r.run(&format!(
        "{}D.objects['P'].vertex_groups['G'].add([0], 0.6, 'REPLACE')",
        to("WEIGHT_PAINT")
    ));
    r.unrecorded(&to("OBJECT"));
    // Undoing the next edit lands on the Weight Paint step, mode and all.
    r.fails_then(
        "after a Weight Paint step",
        "exec",
        exec(format!("{change}{raise}")),
        EXEC_ROLLED_BACK,
        &mode_state("OBJECT", one, 0.6, one, 0.25, 0.0),
        &mode_state("PAINT_WEIGHT", one, 0.6, one, 0.25, 0.0),
    );

    // A script that saves a step of its own, or loads a file and then does:
    // undo would go back only that far.
    let move_q = "D.objects['Q'].data.vertices[1].co.x = 7\n";
    let push = "bpy.ops.ed.undo_push(message='script')\n";
    let halfway = mode_state("OBJECT", one, 0.9, (7.0, 0.0, 0.0), 0.25, 0.0);
    r.scene();
    r.fails(
        "the script saves an undo step",
        "exec",
        exec(format!("{weigh}{push}{move_q}{raise}")),
        RECORDED,
        &halfway,
    );
    let other = std::env::temp_dir().join(format!("bmcp_rollback_{}.blend", std::process::id()));
    let path = json!(other.to_str().unwrap()).to_string();
    r.scene();
    r.run(&format!(
        "bpy.ops.wm.save_as_mainfile(filepath={path}, copy=True)"
    ));
    r.fails(
        "the script loads a file",
        "exec",
        exec(format!(
            "bpy.ops.wm.open_mainfile(filepath={path})\n{weigh}{push}{move_q}{raise}"
        )),
        RECORDED,
        &halfway,
    );
    let _ = std::fs::remove_file(&other);

    // A script that steps back first frees the step the call started on, and
    // the next one can get its address. That happens a few times in twenty.
    r.scene();
    let case = "the script steps back and saves a step";
    let wrong_before = r.wrong.len();
    for _ in 0..40 {
        r.run("D.objects['P'].location.z += 1");
        let out = r
            .mcp
            .call("exec", exec(format!("bpy.ops.ed.undo()\n{push}{raise}")));
        if !out.error || !out.text.contains(RECORDED) {
            r.wrong.push(format!("{case}, reply:\n  {}", out.text));
            break;
        }
    }
    r.verdict(case, wrong_before);

    // Without undo there is no rollback, the reply says so and earlier calls
    // stay. Last: the session keeps the preferences.
    for off in ["use_global_undo = False", "undo_steps = 0"] {
        for (case, end) in [("Edit Mode", edit), ("Object Mode", "")] {
            r.run("C.preferences.edit.use_global_undo = True\nC.preferences.edit.undo_steps = 32");
            r.scene();
            r.run(&format!("C.preferences.edit.{off}"));
            let case = format!("{off}, {case}");
            let mode = if end.is_empty() {
                "OBJECT"
            } else {
                "EDIT_MESH"
            };
            let wrong_before = r.wrong.len();
            let steps = |r: &mut Rollbacks| {
                r.mcp
                    .ok(
                        "exec",
                        json!({"code": "us = C.window_manager.undo_stack\nlen(us.steps) if us else 0", "read_only": true}),
                    )
                    .text
            };
            let saved = steps(&mut r);
            r.reports(
                &case,
                "exec",
                exec(format!("{weigh}{end}{raise}")),
                NOT_ROLLED_BACK,
                &mode_state(mode, one, 0.9, one, 0.25, 0.0),
            );
            if steps(&mut r) != saved {
                r.wrong.push(format!("{case}: an undo step was added"));
            }
            r.verdict(&case, wrong_before);
        }
    }
    // Turning undo on in the failing call does not bring back the steps that
    // were never saved: undo would drop the earlier call made without them.
    r.run("C.preferences.edit.use_global_undo = True\nC.preferences.edit.undo_steps = 32");
    r.scene();
    r.run("C.preferences.edit.use_global_undo = False");
    r.run(&weigh.replace("0.9", "0.6"));
    let case = "the script turns undo on";
    let wrong_before = r.wrong.len();
    r.reports(
        case,
        "exec",
        exec(format!(
            "C.preferences.edit.use_global_undo = True\n{move_q}{raise}"
        )),
        RECORDED,
        &mode_state("OBJECT", one, 0.6, (7.0, 0.0, 0.0), 0.25, 0.0),
    );
    r.verdict(case, wrong_before);
    r.finish();
}

/// A call that began in another mode leaves earlier work there alone, and
/// claims a rollback only where the step before it holds the whole file.
#[test]
#[ignore = "needs Blender installed"]
fn rollback_of_a_call_that_began_in_a_mode_keeps_earlier_edits() {
    let mut r = Rollbacks::start();
    let one = (1.0, 0.0, 0.0);
    let q7 = (7.0, 0.0, 0.0);
    let exec = |code: String| json!({"code": code});
    let raise = "raise RuntimeError('boom')";
    let move_q = "D.objects['Q'].data.vertices[1].co.x = 7\n";
    let weigh = |w: f64| format!("D.objects['P'].vertex_groups['G'].add([0], {w}, 'REPLACE')\n");
    let to = |mode: &str| format!("bpy.ops.object.mode_set(mode='{mode}')\n");
    // Earlier work in Edit Mode: the mesh, and a weight of another object.
    let earlier = format!(
        "{}{}D.objects['Q'].vertex_groups['G'].add([0], 0.9, 'REPLACE')",
        to("EDIT"),
        edit_mesh_y(5.0)
    );
    let before = mode_state("EDIT_MESH", (1.0, 5.0, 0.0), 0.25, one, 0.9, 0.0);
    let changed = mode_state("EDIT_MESH", (1.0, 8.0, 0.0), 0.25, q7, 0.9, 0.0);
    let fail = format!("{}{move_q}{raise}", edit_mesh_y(8.0));

    r.scene();
    r.run(&earlier);
    r.state("Edit Mode", "before the call", &before);
    r.fails(
        "Edit Mode: exec",
        "exec",
        exec(fail.clone()),
        RECORDED,
        &changed,
    );
    r.scene();
    r.run(&earlier);
    r.fails(
        "Edit Mode: batch",
        "batch",
        json!({"steps": [
            {"op": "exec", "args": {"code": format!("{}{move_q}", edit_mesh_y(8.0))}},
            {"op": "exec", "args": {"code": raise}}
        ]}),
        RECORDED,
        &changed,
    );
    r.scene();
    r.run(&earlier);
    r.fails(
        "Edit Mode: typed tool",
        "object",
        json!({"action": "delete", "objects": ["Missing"]}),
        RECORDED,
        &before,
    );
    r.scene();
    r.run(&earlier);
    r.fails(
        "Edit Mode: the call leaves it",
        "exec",
        exec(format!("{}{move_q}{raise}", to("OBJECT"))),
        RECORDED,
        &mode_state("OBJECT", (1.0, 5.0, 0.0), 0.25, q7, 0.9, 0.0),
    );
    r.scene();
    r.run(&to("EDIT"));
    r.unrecorded(&edit_mesh_y(5.0));
    r.fails(
        "Edit Mode: earlier edit without an undo step",
        "exec",
        exec(format!("{move_q}{raise}")),
        RECORDED,
        &mode_state("EDIT_MESH", (1.0, 5.0, 0.0), 0.25, q7, 0.25, 0.0),
    );

    r.scene();
    r.run(&format!("{}{}", to("SCULPT"), weigh(0.6)));
    r.fails(
        "Sculpt",
        "exec",
        exec(format!("{move_q}{raise}")),
        RECORDED,
        &mode_state("SCULPT", one, 0.6, q7, 0.25, 0.0),
    );
    // Under a curve brush a paint mode saves no whole-file step. No next edit:
    // undo cannot take that back either.
    for (mode, context) in [
        ("WEIGHT_PAINT", "PAINT_WEIGHT"),
        ("VERTEX_PAINT", "PAINT_VERTEX"),
    ] {
        r.scene();
        r.run(&curve_brush(mode));
        let case = format!("{context}, curve brush");
        let wrong_before = r.wrong.len();
        r.reports(
            &case,
            "exec",
            exec(format!("{}{move_q}{raise}", weigh(0.9))),
            RECORDED,
            &mode_state(context, one, 0.9, q7, 0.25, 0.0),
        );
        r.verdict(&case, wrong_before);
    }

    // Paint and pose steps hold the whole file, so these are complete.
    for (mode, context) in [
        ("WEIGHT_PAINT", "PAINT_WEIGHT"),
        ("VERTEX_PAINT", "PAINT_VERTEX"),
    ] {
        r.scene();
        r.run(&format!("{}{}", to(mode), weigh(0.6)));
        r.fails(
            context,
            "exec",
            exec(format!("{}{move_q}{raise}", weigh(0.9))),
            EXEC_ROLLED_BACK,
            &mode_state(context, one, 0.6, one, 0.25, 0.0),
        );
    }
    let pose = format!(
        "C.view_layer.objects.active = D.objects['A']\n{}D.objects['A'].pose.bones['root'].location.x = 1",
        to("POSE")
    );
    r.scene();
    r.run(&pose);
    r.fails(
        "Pose Mode",
        "exec",
        exec(format!(
            "D.objects['A'].pose.bones['root'].location.x = 4\n{move_q}{raise}"
        )),
        EXEC_ROLLED_BACK,
        &mode_state("POSE", one, 0.25, one, 0.25, 1.0),
    );
    r.scene();
    r.run(&pose);
    r.fails(
        "Pose Mode, into Edit Mode",
        "exec",
        exec(format!(
            "C.view_layer.objects.active = D.objects['P']\n{move_q}{}{raise}",
            to("EDIT")
        )),
        RECORDED,
        &mode_state("EDIT_MESH", one, 0.25, q7, 0.25, 1.0),
    );
    r.scene();
    r.run(ADD_HAIR);
    r.run(&pose);
    // No next edit here: a Particle Edit step cannot take it back.
    let case = "Pose Mode, into Particle Edit";
    let wrong_before = r.wrong.len();
    r.reports(
        case,
        "exec",
        exec(format!(
            "C.view_layer.objects.active = D.objects['P']\n{}{move_q}{}{raise}",
            to("PARTICLE_EDIT"),
            weigh(0.9)
        )),
        RECORDED,
        &mode_state("PARTICLE", one, 0.9, q7, 0.25, 1.0),
    );
    r.verdict(case, wrong_before);
    r.scene();
    r.unrecorded(&format!("{}{}", to("WEIGHT_PAINT"), weigh(0.6)));
    r.fails(
        "Weight Paint entered without an undo step",
        "exec",
        exec(format!("{move_q}{raise}")),
        RECORDED,
        &mode_state("PAINT_WEIGHT", one, 0.6, q7, 0.25, 0.0),
    );
    r.finish();
}

/// Blender 5.3 crashes saving a step in Particle Edit on an object disabled in
/// viewports, which Object Mode cannot be reached from: the rollback must not
/// try. No next edit: its own undo step would crash the same way.
#[test]
#[ignore = "needs Blender installed"]
fn rollback_does_not_crash_blender_in_a_hidden_particle_edit() {
    let mut r = Rollbacks::start();
    let one = (1.0, 0.0, 0.0);
    let case = "Particle Edit, object disabled in viewports";
    r.scene();
    r.run(ADD_HAIR);
    r.reports(
        case,
        "exec",
        json!({"code": "D.objects['P'].vertex_groups['G'].add([0], 0.9, 'REPLACE')\nbpy.ops.object.mode_set(mode='PARTICLE_EDIT')\nD.objects['P'].hide_viewport = True\nraise RuntimeError('boom')"}),
        NOT_ROLLED_BACK,
        &mode_state("PARTICLE", one, 0.9, one, 0.25, 0.0),
    );
    r.verdict(case, 0);
    r.finish();
}

/// Everything file action=diff compares, in one scene: three cubes sharing the
/// material Shared, whose tree has an image, a colour ramp and a nested node
/// group, and Geometry Nodes, layers, rig, physics and compositor around them.
const DIFF_SCENE: &str = r#"
import bpy, os
s = C.scene
cube = D.objects['Cube']
me = cube.data
mat = D.materials.new('Shared')
mat.use_nodes = True
nt = mat.node_tree
bsdf = next(n for n in nt.nodes if n.type == 'BSDF_PRINCIPLED')
bsdf.name = 'Principled'
ramp = nt.nodes.new('ShaderNodeValToRGB'); ramp.name = 'Ramp'
noise = nt.nodes.new('ShaderNodeTexNoise'); noise.name = 'Noise'
tex = nt.nodes.new('ShaderNodeTexImage'); tex.name = 'Picture'
for n in ('One', 'Two'):
    im = D.images.new(n, 8, 8); im.filepath_raw = os.path.join(TMP, n + '.png'); im.save()
    D.images.remove(im); im = D.images.load(os.path.join(TMP, n + '.png')); im.name = n
    im.use_fake_user = True
tex.image = D.images['One']
mix = nt.nodes.new('ShaderNodeMix'); mix.name = 'Blend'; mix.data_type = 'RGBA'
inner = D.node_groups.new('Inner', 'ShaderNodeTree')
inner.interface.new_socket('Out', in_out='OUTPUT', socket_type='NodeSocketFloat')
v = inner.nodes.new('ShaderNodeValue'); v.name = 'Amount'; v.outputs[0].default_value = 0.25
inner.links.new(v.outputs[0], inner.nodes.new('NodeGroupOutput').inputs[0])
outer = D.node_groups.new('Outer', 'ShaderNodeTree')
outer.interface.new_socket('Out', in_out='OUTPUT', socket_type='NodeSocketFloat')
g = outer.nodes.new('ShaderNodeGroup'); g.node_tree = inner
outer.links.new(g.outputs[0], outer.nodes.new('NodeGroupOutput').inputs[0])
g = nt.nodes.new('ShaderNodeGroup'); g.name = 'Nested'; g.node_tree = outer
nt.links.new(noise.outputs[0], ramp.inputs[0])
nt.links.new(ramp.outputs[0], bsdf.inputs['Base Color'])
nt.links.new(g.outputs[0], bsdf.inputs['Metallic'])
other = D.materials.new('Other')
me.materials.clear(); me.materials.append(mat); me.materials.append(other)
for i in (1, 2):
    o = D.objects.new(f'Copy{i}', D.meshes['Cube'].copy())
    s.collection.objects.link(o); o.location.x = 4 * i
me.color_attributes.new('Paint', 'FLOAT_COLOR', 'POINT')
vg = cube.vertex_groups.new(name='Arm'); vg.add(range(8), 0.5, 'REPLACE')
cube.vertex_groups.new(name='Leg').add([1, 2], 1.0, 'REPLACE')
cube.shape_key_add(name='Basis')
cube.shape_key_add(name='Smile').value = 0
me.color_attributes['Paint'].data[0].color = (0, 0, 0, 1)
bev = cube.modifiers.new('Bevel', 'BEVEL'); bev.width = 0.1
gn = D.node_groups.new('Scatter', 'GeometryNodeTree')
for n, t in (('Geometry', 'Geometry'), ('Density', 'Float'), ('Target', 'Object')):
    gn.interface.new_socket(n, in_out='INPUT', socket_type='NodeSocket' + t)
gn.interface.new_socket('Geometry', in_out='OUTPUT', socket_type='NodeSocketGeometry')
gn.links.new(gn.nodes.new('NodeGroupInput').outputs[0], gn.nodes.new('NodeGroupOutput').inputs[0])
cube.modifiers.new('GN', 'NODES').node_group = gn
arm = D.armatures.new('Rig'); rig = D.objects.new('Rig', arm); s.collection.objects.link(rig)
C.view_layer.objects.active = rig
bpy.ops.object.mode_set(mode='EDIT')
b = arm.edit_bones.new('Bone'); b.head = (0, 0, 0); b.tail = (0, 0, 1)
bpy.ops.object.mode_set(mode='OBJECT')
c = D.objects['Copy1'].constraints.new('COPY_LOCATION'); c.target = rig; c.influence = 0.5
D.cameras['Camera'].ortho_scale = 6
cube['note'] = 'mine'; cube['size'] = 1.5; mat['tags'] = [1, 2, 3]
other.use_nodes = True
red = other.node_tree.nodes['Principled BSDF'].inputs['Base Color']
red.default_value = (0.5, 0.5, 0.8, 1); red.keyframe_insert('default_value', index=0, frame=1)
mover = D.objects['Copy2']
mover.keyframe_insert('location', frame=1); mover.location.z = 5
mover.keyframe_insert('location', frame=20)
D.lights['Light'].keyframe_insert('color', frame=1)
comp = D.node_groups.new('Comp', 'CompositorNodeTree')
comp.interface.new_socket('Image', in_out='OUTPUT', socket_type='NodeSocketColor')
n = comp.nodes.new('CompositorNodeRLayers'); blur = comp.nodes.new('CompositorNodeBlur'); blur.name = 'Blur'
comp.links.new(n.outputs[0], blur.inputs[0])
comp.links.new(blur.outputs[0], comp.nodes.new('NodeGroupOutput').inputs[0])
s.compositing_node_group = comp
area = D.objects.new('Panel', D.lights.new('Panel', 'AREA')); s.collection.objects.link(area)
spare = D.objects.new('Spare', D.cameras.new('Spare')); s.collection.objects.link(spare)
txt = D.objects.new('Words', D.curves.new('Words', 'FONT')); s.collection.objects.link(txt)
txt.data.body = 'hello'
lat = D.objects.new('Cage', D.lattices.new('Cage')); s.collection.objects.link(lat)
C.view_layer.objects.active = D.objects['Copy1']
bpy.ops.object.forcefield_toggle(); D.objects['Copy1'].field.type = 'WIND'
psys = D.objects['Copy1'].modifiers.new('Hair', 'PARTICLE_SYSTEM')
bpy.ops.object.select_all(action='DESELECT')
C.view_layer.objects.active = cube
C.view_layer.update()
"#;

/// The lists a diff reports shared datablocks in.
const DIFF_LISTS: [&str; 10] = [
    "materials",
    "lights",
    "cameras",
    "worlds",
    "node_groups",
    "images",
    "actions",
    "armatures",
    "meshes",
    "other_data",
];

/// A headless Blender with DIFF_SCENE and its checkpoint.
struct DiffScene {
    mcp: Mcp,
    tmp: TestDir,
    checkpoint: std::path::PathBuf,
}

impl DiffScene {
    fn start(tag: &str) -> Self {
        Self::start_with(tag, &["--factory-startup"])
    }

    fn start_with(tag: &str, args: &[&str]) -> Self {
        let tmp = TestDir::new(tag);
        let mut mcp = Mcp::start_with(args);
        mcp.ok("session", json!({"action": "launch", "headless": true}));
        let folder = serde_json::to_string(&tmp.0.to_string_lossy()).unwrap();
        mcp.ok(
            "exec",
            json!({"code": format!("TMP = {folder}\n{DIFF_SCENE}")}),
        );
        let checkpoint = tmp.0.join("checkpoint.blend");
        mcp.ok("file", json!({"action": "save_copy", "path": checkpoint}));
        Self {
            mcp,
            tmp,
            checkpoint,
        }
    }

    fn checkpoint(&mut self) {
        self.mcp.ok(
            "file",
            json!({"action": "save_copy", "path": self.checkpoint}),
        );
    }

    fn diff(&mut self) -> Outcome {
        self.mcp
            .ok("file", json!({"action": "diff", "path": self.checkpoint}))
    }

    fn run(&mut self, code: &str) {
        let folder = serde_json::to_string(&self.tmp.0.to_string_lossy()).unwrap();
        self.mcp
            .ok("exec", json!({"code": format!("TMP = {folder}\n{code}")}));
    }

    /// What the diff reports, as "list/name: detail" lines.
    fn report(&mut self) -> (Vec<String>, Outcome) {
        let d = self.diff();
        let mut out = Vec::new();
        for list in ["added", "removed"] {
            for name in d.data[list].as_array().unwrap() {
                out.push(format!("{list}/{}", name.as_str().unwrap()));
            }
        }
        let mut entries = |list: &str, name: &str, entry: &Value| {
            for detail in entry["details"].as_array().into_iter().flatten() {
                out.push(format!("{list}/{name}: {}", detail.as_str().unwrap()));
            }
        };
        for m in d.data["modified"].as_array().unwrap() {
            entries("modified", m["object"].as_str().unwrap(), m);
        }
        for list in DIFF_LISTS {
            for b in d.data[list].as_array().into_iter().flatten() {
                entries(list, b["name"].as_str().unwrap(), b);
            }
        }
        entries("scene", "", &d.data["scene_settings"]);
        (out, d)
    }

    /// Each case makes one change, is reported with exactly the given lines,
    /// and is taken back again, after which nothing is reported.
    fn cases(&mut self, cases: &[(&str, &str, &[&str])]) {
        let mut wrong = Vec::new();
        for (change, back, expected) in cases {
            self.run(change);
            let (got, d) = self.report();
            if got != *expected {
                wrong.push(format!("{change}\n  got  {got:#?}\n  want {expected:#?}"));
            }
            if d.data["identical"] != false || d.text.contains("No object differs") {
                wrong.push(format!("{change}\n  called identical: {}", d.text));
            }
            self.run(back);
        }
        let (got, d) = self.report();
        if !got.is_empty() || d.data["identical"] != true {
            wrong.push(format!("after taking everything back: {got:#?}"));
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_material_settings() {
    let mut s = DiffScene::start("diff_material");
    let nt = "nt = D.materials['Shared'].node_tree; N = nt.nodes\n";
    let case = |code: &str| format!("{nt}{code}");
    let owned: Vec<(String, String, Vec<&str>)> = vec![
        (
            case("N['Principled'].inputs['Roughness'].default_value = 0.9"),
            case("N['Principled'].inputs['Roughness'].default_value = 0.5"),
            vec!["materials/Shared: Principled > Roughness 0.5 -> 0.9"],
        ),
        (
            case("N['Picture'].image = D.images['Two']"),
            case("N['Picture'].image = D.images['One']"),
            vec!["materials/Shared: Picture > image One -> Two"],
        ),
        (
            case("N['Ramp'].color_ramp.elements[1].position = 0.75"),
            case("N['Ramp'].color_ramp.elements[1].position = 1"),
            vec!["materials/Shared: Ramp > color_ramp > elements > [1] > position 1 -> 0.75"],
        ),
        (
            case("N['Blend'].blend_type = 'MULTIPLY'"),
            case("N['Blend'].blend_type = 'MIX'"),
            vec!["materials/Shared: Blend > blend_type MIX -> MULTIPLY"],
        ),
        (
            case("N.new('ShaderNodeTexVoronoi').name = 'Cells'"),
            case("N.remove(N['Cells'])"),
            vec!["materials/Shared: Cells added (ShaderNodeTexVoronoi)"],
        ),
        (
            case("nt.links.new(N['Noise'].outputs[0], N['Principled'].inputs['Alpha'])"),
            case("nt.links.remove(N['Principled'].inputs['Alpha'].links[0])"),
            vec!["materials/Shared: links added: Noise.Factor -> Principled.Alpha"],
        ),
        (
            "D.materials['Shared'].surface_render_method = 'BLENDED'".into(),
            "D.materials['Shared'].surface_render_method = 'DITHERED'".into(),
            vec!["materials/Shared: surface_render_method DITHERED -> BLENDED"],
        ),
        (
            "D.images['One'].colorspace_settings.name = 'Non-Color'".into(),
            "D.images['One'].colorspace_settings.name = 'sRGB'".into(),
            vec!["images/One: colorspace sRGB -> Non-Color"],
        ),
    ];
    let cases: Vec<(&str, &str, &[&str])> = owned
        .iter()
        .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_slice()))
        .collect();
    s.cases(&cases);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_lights() {
    DiffScene::start("diff_light").cases(&[
        (
            "D.lights['Light'].energy = 250",
            "D.lights['Light'].energy = 1000",
            &["lights/Light: energy 1000 -> 250"],
        ),
        (
            "D.lights['Panel'].color = (1, 0.5, 0)",
            "D.lights['Panel'].color = (1, 1, 1)",
            &["lights/Panel: color (1, 1, 1) -> (1, 0.5, 0)"],
        ),
        (
            "D.lights['Panel'].shape = 'DISK'",
            "D.lights['Panel'].shape = 'SQUARE'",
            &["lights/Panel: shape SQUARE -> DISK"],
        ),
        (
            "D.lights['Panel'].size = 2",
            "D.lights['Panel'].size = 0.25",
            &["lights/Panel: size 0.25 -> 2"],
        ),
        (
            "D.lights['Panel'].type = 'SUN'",
            "D.lights['Panel'].type = 'AREA'",
            &["lights/Panel: type AREA -> SUN"],
        ),
    ]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_light_nodes() {
    let mut s = DiffScene::start("diff_light_nodes");
    s.run("L = D.lights['Panel']; L.use_nodes = True");
    s.mcp
        .ok("file", json!({"action": "save_copy", "path": s.checkpoint}));
    s.cases(&[(
        "D.lights['Panel'].node_tree.nodes['Emission'].inputs['Strength'].default_value = 3",
        "D.lights['Panel'].node_tree.nodes['Emission'].inputs['Strength'].default_value = 1",
        &["lights/Panel: Emission > Strength 1 -> 3"],
    )]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_cameras() {
    DiffScene::start("diff_camera").cases(&[
        (
            "D.cameras['Camera'].lens = 85",
            "D.cameras['Camera'].lens = 50",
            &["cameras/Camera: lens 50 -> 85"],
        ),
        (
            "D.cameras['Camera'].type = 'ORTHO'",
            "D.cameras['Camera'].type = 'PERSP'",
            &["cameras/Camera: type PERSP -> ORTHO"],
        ),
        (
            "D.cameras['Camera'].ortho_scale = 3",
            "D.cameras['Camera'].ortho_scale = 6",
            &["cameras/Camera: ortho_scale 6 -> 3"],
        ),
        (
            "D.cameras['Camera'].sensor_width = 24",
            "D.cameras['Camera'].sensor_width = 36",
            &["cameras/Camera: sensor_width 36 -> 24"],
        ),
        (
            "D.cameras['Camera'].shift_x = 0.1",
            "D.cameras['Camera'].shift_x = 0",
            &["cameras/Camera: shift_x 0 -> 0.1"],
        ),
        (
            "D.cameras['Camera'].clip_end = 500",
            "D.cameras['Camera'].clip_end = 100",
            &["cameras/Camera: clip_end 100 -> 500"],
        ),
        (
            "D.cameras['Camera'].dof.use_dof = True",
            "D.cameras['Camera'].dof.use_dof = False",
            &["cameras/Camera: dof > use_dof false -> true"],
        ),
    ]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_world_and_scene_settings() {
    DiffScene::start("diff_scene").cases(&[
        (
            "D.worlds['World'].node_tree.nodes['Background'].inputs['Strength'].default_value = 2",
            "D.worlds['World'].node_tree.nodes['Background'].inputs['Strength'].default_value = 1",
            &["worlds/World: Background > Strength 1 -> 2"],
        ),
        (
            "C.scene.camera = D.objects['Spare']",
            "C.scene.camera = D.objects['Camera']",
            &["scene/: camera Camera -> Spare"],
        ),
        (
            "C.scene.render.engine = 'CYCLES'",
            "C.scene.render.engine = 'BLENDER_EEVEE'",
            &["scene/: render > engine BLENDER_EEVEE -> CYCLES"],
        ),
        (
            "C.scene.render.resolution_x = 1280",
            "C.scene.render.resolution_x = 1920",
            &["scene/: render > resolution_x 1920 -> 1280"],
        ),
        (
            "C.scene.eevee.taa_render_samples = 16",
            "C.scene.eevee.taa_render_samples = 64",
            &["scene/: eevee > taa_render_samples 64 -> 16"],
        ),
        (
            "C.scene.cycles.samples = 32",
            "C.scene.cycles.samples = 4096",
            &["scene/: cycles > samples 4096 -> 32"],
        ),
        (
            "C.scene.view_settings.view_transform = 'Standard'",
            "C.scene.view_settings.view_transform = 'AgX'",
            &["scene/: color_management > view_transform AgX -> Standard"],
        ),
        (
            "C.scene.view_settings.exposure = 1.5",
            "C.scene.view_settings.exposure = 0",
            &["scene/: color_management > exposure 0 -> 1.5"],
        ),
        (
            "C.scene.view_settings.gamma = 1.2",
            "C.scene.view_settings.gamma = 1",
            &["scene/: color_management > gamma 1 -> 1.2"],
        ),
        (
            "C.scene.view_settings.look = 'AgX - Punchy'",
            "C.scene.view_settings.look = 'None'",
            &["scene/: color_management > look None -> AgX - Punchy"],
        ),
        (
            "C.scene.frame_end = 48",
            "C.scene.frame_end = 250",
            &["scene/: frames > frame_end 250 -> 48"],
        ),
        (
            "D.node_groups['Comp'].nodes['Blur'].mute = True",
            "D.node_groups['Comp'].nodes['Blur'].mute = False",
            &["node_groups/Comp: Blur > mute false -> true"],
        ),
    ]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_modifier_settings() {
    let set = |v: &str| {
        // Blender 5.2 moved the inputs from custom properties to RNA.
        format!(
            "m = D.objects['Cube'].modifiers['GN']\n\
             k = next(i.identifier for i in m.node_group.interface.items_tree if i.name == 'Density')\n\
             if hasattr(m, 'properties'): getattr(m.properties.inputs, k).value = {v}\n\
             else: m[k] = {v}"
        )
    };
    let (on, off) = (set("2.5"), set("0.0"));
    DiffScene::start("diff_modifier").cases(&[
        (
            "D.objects['Cube'].modifiers['Bevel'].width = 0.3",
            "D.objects['Cube'].modifiers['Bevel'].width = 0.1",
            &["modified/Cube: modifier settings: Bevel > width 0.1 -> 0.3"],
        ),
        (
            &on,
            &off,
            &["modified/Cube: modifier settings: GN > Density 0 -> 2.5"],
        ),
    ]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_mesh_layers() {
    DiffScene::start("diff_mesh").cases(&[
        (
            "D.meshes['Cube'].polygons[0].material_index = 1",
            "D.meshes['Cube'].polygons[0].material_index = 0",
            &["modified/Cube: face materials: faces per slot changed (slot 0: 6 faces -> slot 0: 5 faces, slot 1: 1 faces)"],
        ),
        (
            "D.meshes['Cube'].uv_layers[0].uv[0].vector.x += 0.25",
            "D.meshes['Cube'].uv_layers[0].uv[0].vector.x -= 0.25",
            &["modified/Cube: uvs: UVMap changed (FLOAT2 per CORNER)"],
        ),
        (
            "D.objects['Cube'].vertex_groups['Arm'].add([3], 0.9, 'REPLACE')",
            "D.objects['Cube'].vertex_groups['Arm'].add([3], 0.5, 'REPLACE')",
            &["modified/Cube: vertex groups: Arm changed (8 vertices)"],
        ),
        (
            "D.meshes['Cube'].shape_keys.key_blocks['Smile'].value = 0.5",
            "D.meshes['Cube'].shape_keys.key_blocks['Smile'].value = 0",
            &["modified/Cube: shape keys: Smile > value 0 -> 0.5"],
        ),
        (
            "D.meshes['Cube'].shape_keys.key_blocks['Smile'].data[0].co.z += 0.5",
            "D.meshes['Cube'].shape_keys.key_blocks['Smile'].data[0].co.z -= 0.5",
            &["modified/Cube: shape keys: Smile > shape changed (8 points)"],
        ),
        (
            "k = D.objects['Cube'].shape_key_add(name='Frown', from_mix=False)",
            "o = D.objects['Cube']; o.shape_key_remove(o.data.shape_keys.key_blocks['Frown'])",
            &[
                "modified/Cube: shape keys: Frown added",
            ],
        ),
        (
            "D.meshes['Cube'].color_attributes['Paint'].data[0].color = (1, 0, 0, 1)",
            "D.meshes['Cube'].color_attributes['Paint'].data[0].color = (0, 0, 0, 1)",
            &["modified/Cube: color attributes: Paint changed (FLOAT_COLOR per POINT)"],
        ),
        (
            "D.meshes['Cube'].polygons[2].use_smooth = True",
            "D.meshes['Cube'].polygons[2].use_smooth = False",
            &["modified/Cube: shading: smooth faces changed (0 of 6 faces smooth -> 1 of 6 faces smooth)"],
        ),
    ]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_rig_animation_and_object_settings() {
    DiffScene::start("diff_other").cases(&[
        (
            "D.objects['Copy1'].constraints[0].influence = 1",
            "D.objects['Copy1'].constraints[0].influence = 0.5",
            &["modified/Copy1: constraints: Copy Location > influence 0.5 -> 1"],
        ),
        (
            "D.objects['Cube']['size'] = 2.5",
            "D.objects['Cube']['size'] = 1.5",
            &["modified/Cube: custom properties: size 1.5 -> 2.5"],
        ),
        (
            "D.objects['Rig'].pose.bones['Bone'].location.x = 1",
            "D.objects['Rig'].pose.bones['Bone'].location.x = 0",
            &["modified/Rig: pose: Bone > location (0, 0, 0) -> (1, 0, 0)"],
        ),
        (
            "D.armatures['Rig'].bones['Bone'].use_deform = False",
            "D.armatures['Rig'].bones['Bone'].use_deform = True",
            &["armatures/Rig: bones > Bone > use_deform true -> false"],
        ),
        (
            "a = D.objects['Copy2'].animation_data.action\nc = a.layers[0].strips[0].channelbags[0].fcurves.find('location', index=2)\nc.keyframe_points[1].co.y = 7",
            "a = D.objects['Copy2'].animation_data.action\nc = a.layers[0].strips[0].channelbags[0].fcurves.find('location', index=2)\nc.keyframe_points[1].co.y = 5",
            &["actions/Copy2Action: curves > location[2] > keys changed (2 keys)"],
        ),
        (
            "D.objects['Copy2'].rotation_euler.x = 1",
            "D.objects['Copy2'].rotation_euler.x = 0",
            &["modified/Copy2: transform: rotation_euler (0, 0, 0) -> (1, 0, 0)"],
        ),
        (
            // A key on red leaves green the user's.
            "D.materials['Other'].node_tree.nodes['Principled BSDF'].inputs['Base Color'].default_value[1] = 0.25",
            "D.materials['Other'].node_tree.nodes['Principled BSDF'].inputs['Base Color'].default_value[1] = 0.5",
            &["materials/Other: Principled BSDF > Base Color (animated, 0.5, 0.8, 1) -> (animated, 0.25, 0.8, 1)"],
        ),
        (
            "D.objects['Cube'].visible_shadow = False",
            "D.objects['Cube'].visible_shadow = True",
            &["modified/Cube: settings: visible_shadow true -> false"],
        ),
        (
            "D.objects['Copy1'].field.strength = 9",
            "D.objects['Copy1'].field.strength = 1",
            &["modified/Copy1: physics: field > strength 1 -> 9"],
        ),
        (
            "D.particles[0].count = 77",
            "D.particles[0].count = 1000",
            &["other_data/ParticleSettings: count 1000 -> 77"],
        ),
        (
            "D.curves['Words'].size = 3",
            "D.curves['Words'].size = 1",
            &["other_data/Words: size 1 -> 3"],
        ),
        (
            "D.lattices['Cage'].points[0].co_deform.x -= 0.25",
            "D.lattices['Cage'].points[0].co_deform.x += 0.25",
            &["modified/Cage: geometry changed"],
        ),
        (
            "C.view_layer.layer_collection.children['Collection'].holdout = True",
            "C.view_layer.layer_collection.children['Collection'].holdout = False",
            &["scene/: view_layers > ViewLayer > collections > Collection flag added: holdout"],
        ),
    ]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_a_shared_material_once_with_its_objects() {
    let mut s = DiffScene::start("diff_shared");
    s.run("D.materials['Shared'].node_tree.nodes['Principled'].inputs['Roughness'].default_value = 0.125");
    let d = s.diff();
    assert_eq!(d.data["modified"], json!([]), "{}", d.text);
    let list = d.data["materials"].as_array().expect("a materials list");
    assert_eq!(list.len(), 1, "{}", d.text);
    assert_eq!(list[0]["name"], "Shared");
    assert_eq!(list[0]["objects"], json!(["Copy1", "Copy2", "Cube"]));
    let change = &list[0]["changes"][0];
    assert_eq!(change["path"], json!(["Principled", "Roughness"]));
    assert_eq!(
        (&change["old"], &change["new"]),
        (&json!(0.5), &json!(0.125))
    );
    assert_eq!(d.text.matches("material Shared:").count(), 1, "{}", d.text);
    assert!(
        d.text.contains("[used by Copy1, Copy2, Cube]"),
        "{}",
        d.text
    );
    let first = d.text.lines().next().unwrap();
    assert!(
        first.contains("Also changed: 1 shared datablock(s)"),
        "{first}"
    );
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_a_change_inside_a_nested_node_group() {
    let mut s = DiffScene::start("diff_nested");
    s.run("D.node_groups['Inner'].nodes['Amount'].outputs[0].default_value = 0.75");
    let (got, d) = s.report();
    assert_eq!(got, ["node_groups/Inner: Amount > Value 0.25 -> 0.75"]);
    let group = &d.data["node_groups"][0];
    assert_eq!(group["objects"], json!(["Copy1", "Copy2", "Cube"]));
    assert_eq!(group["used_by"], json!(["node group Outer"]));
}

/// Saved, reopened, looked at on another frame: none of it is an edit.
#[test]
#[ignore = "needs Blender installed"]
fn diff_finds_nothing_in_an_untouched_scene() {
    let mut s = DiffScene::start("diff_clean");
    let nothing = |s: &mut DiffScene, when: &str| {
        let (got, d) = s.report();
        assert_eq!(got, Vec::<String>::new(), "{when}: {}", d.text);
        assert_eq!(d.data["identical"], true, "{when}");
        assert!(d.text.contains("No object differs"), "{when}: {}", d.text);
        assert!(d.text.contains("Not compared: image pixels"), "{}", d.text);
    };
    nothing(&mut s, "right after the checkpoint");
    // Another folder, so that relative paths are rewritten.
    let moved = s.tmp.0.join("elsewhere");
    std::fs::create_dir_all(&moved).unwrap();
    let saved = moved.join("scene.blend");
    s.mcp
        .ok("file", json!({"action": "save_as", "path": saved}));
    s.mcp.ok("file", json!({"action": "open", "path": saved}));
    nothing(&mut s, "saved and reopened");
    s.run("bpy.ops.file.make_paths_relative()\nC.view_layer.objects.active = D.objects['Cube']\nbpy.ops.object.mode_set(mode='EDIT')\nbpy.ops.object.mode_set(mode='OBJECT')");
    nothing(&mut s, "through edit mode, paths made relative");
    // Float noise: one step up in 32 bits.
    s.run("import struct\nup = lambda v: struct.unpack('f', struct.pack('I', struct.unpack('I', struct.pack('f', v))[0] + 1))[0]\nc = D.cameras['Camera']; c.lens = up(c.lens)\nl = D.lights['Light']; l.energy = up(l.energy)");
    nothing(&mut s, "float noise");
    s.run("C.scene.frame_set(12)");
    nothing(&mut s, "another frame");
    assert!(s.diff().text.contains("frame 12"));
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_leaves_the_scene_and_undo_history_alone() {
    // A scene Blender calls saved stays saved.
    let mut plain = Mcp::start_with(&["--factory-startup"]);
    plain.ok("session", json!({"action": "launch", "headless": true}));
    let dir = TestDir::new("diff_saved");
    let file = dir.0.join("saved.blend");
    plain.ok("file", json!({"action": "save_as", "path": file}));
    plain.ok("file", json!({"action": "diff", "path": file}));
    let saved = json!({"code": "(D.is_dirty, C.window_manager.undo_stack)", "read_only": true});
    let saved = plain.ok("exec", saved).text;
    assert!(saved.contains("(False, None)"), "{saved}");
    drop(plain);

    let mut s = DiffScene::start("diff_readonly");
    let state = "us = C.window_manager.undo_stack\n\
        held = lambda x: sorted((x.bl_system_properties_get(do_create=False) or {}).keys())\n\
        (len(us.steps) if us else 0, D.is_dirty, C.mode, C.view_layer.objects.active.name, C.scene.frame_current,\n\
         [o.name for o in C.selected_objects], [len(getattr(D, k)) for k in ('objects', 'materials', 'lights', 'scenes', 'images', 'node_groups', 'worlds')],\n\
         [held(x) for k in ('scenes', 'objects', 'lights', 'worlds', 'materials', 'cameras') for x in getattr(D, k)],\n\
         [i.has_data for i in D.images])";
    s.run("D.images['One'].buffers_free(); D.lights['Panel'].energy = 3");
    let look = json!({"code": state, "read_only": true});
    let before = s.mcp.ok("exec", look.clone()).text;
    let revision = s.mcp.ok("file", json!({})).data["revision"].clone();
    s.diff();
    s.diff();
    assert_eq!(s.mcp.ok("exec", look).text, before);
    assert_eq!(s.mcp.ok("file", json!({})).data["revision"], revision);
    // The last undo step is still the edit before the diffs.
    s.mcp.ok("undo", json!({}));
    let energy = s.mcp.ok(
        "exec",
        json!({"code": "D.lights['Panel'].energy", "read_only": true}),
    );
    assert!(energy.text.contains("10"), "{}", energy.text);
}

/// A scene of `setup` on top of DIFF_SCENE, checkpointed.
fn diff_scene_with(tag: &str, setup: &str) -> DiffScene {
    let mut s = DiffScene::start_with(tag, &["--factory-startup", "--exec", "full"]);
    s.run(setup);
    s.checkpoint();
    let (got, d) = s.report();
    assert_eq!(got, Vec::<String>::new(), "untouched: {}", d.text);
    s
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_compares_datablocks_the_scene_does_not_use() {
    let mut s = diff_scene_with(
        "diff_unused",
        "m = D.materials.new('Spare look'); m.use_fake_user = True\nD.materials.new('Dropped on save')",
    );
    s.cases(&[
        (
            "D.materials['Spare look'].node_tree.nodes['Principled BSDF'].inputs['Roughness'].default_value = 0.125",
            "D.materials['Spare look'].node_tree.nodes['Principled BSDF'].inputs['Roughness'].default_value = 0.5",
            &["materials/Spare look: Principled BSDF > Roughness 0.5 -> 0.125"],
        ),
        (
            "D.worlds.new('Night').use_fake_user = True",
            "D.worlds.remove(D.worlds['Night'])",
            &["worlds/Night: added"],
        ),
    ]);
    s.run("D.materials.remove(D.materials['Spare look'])");
    let (got, d) = s.report();
    assert_eq!(got, ["materials/Spare look: removed"]);
    assert!(d.text.contains("[not used in this scene]"), "{}", d.text);
    assert_eq!(d.data["materials"][0]["unused"], true);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_compares_a_renamed_or_replaced_datablock_with_the_old_one() {
    let mut s = diff_scene_with("diff_renamed", "");
    s.run("m = D.materials['Shared']; m.name = 'Reed'; m.node_tree.nodes['Principled'].inputs['Roughness'].default_value = 0.875");
    let (got, d) = s.report();
    let told = "materials/Reed: Principled > Roughness 0.5 -> 0.875".to_string();
    assert!(got.contains(&told), "{got:#?}");
    assert_eq!(d.data["materials"][0]["replaces"], "Shared");
    assert!(
        d.text.contains("material Reed (in place of Shared):"),
        "{}",
        d.text
    );
    // The old one stays in use elsewhere; the copy's node group is new too.
    s.run("m = D.materials['Reed']; m.name = 'Shared'; m.node_tree.nodes['Principled'].inputs['Roughness'].default_value = 0.5\nn = m.copy(); n.name = 'Mine'; D.objects['Copy1'].material_slots[0].material = n\ng = D.node_groups['Outer'].copy(); g.name = 'Outer mine'; n.node_tree.nodes['Nested'].node_tree = g; g.nodes[0].mute = True");
    let (got, d) = s.report();
    assert_eq!(d.data["materials"][0]["replaces"], "Shared", "{got:#?}");
    assert_eq!(d.data["node_groups"][0]["replaces"], "Outer", "{got:#?}");
    assert!(
        got.contains(&"node_groups/Outer mine: Group > mute false -> true".to_string()),
        "{got:#?}"
    );
}

/// Blender keeps the names and the order of vertex groups on the mesh, so an
/// edit through one object is an edit of every object that shares it.
#[test]
#[ignore = "needs Blender installed"]
fn diff_reads_vertex_groups_of_every_object_sharing_a_mesh() {
    let mut s = diff_scene_with(
        "diff_groups",
        "C.scene.collection.objects.link(D.objects.new('Twin', D.meshes['Cube']))",
    );
    s.cases(&[
        (
            "D.objects['Twin'].vertex_groups['Leg'].name = 'Foot'",
            "D.objects['Twin'].vertex_groups['Foot'].name = 'Leg'",
            &[
                "modified/Cube: vertex groups: Leg removed (2 vertices)",
                "modified/Cube: vertex groups: Foot added (2 vertices)",
                "modified/Twin: vertex groups: Leg removed (2 vertices)",
                "modified/Twin: vertex groups: Foot added (2 vertices)",
            ],
        ),
        (
            "D.objects['Twin'].vertex_groups.new(name='Tail')",
            "o = D.objects['Twin']; o.vertex_groups.remove(o.vertex_groups['Tail'])",
            &[
                "modified/Cube: vertex groups: Tail added (0 vertices)",
                "modified/Twin: vertex groups: Tail added (0 vertices)",
            ],
        ),
    ]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_geometry_nodes_output_names() {
    let name = |v: &str| {
        format!(
            "m = D.objects['Cube'].modifiers['GN']\n\
             k = next(i.identifier for i in m.node_group.interface.items_tree if i.name == 'Mask')\n\
             if hasattr(m, 'properties'): getattr(m.properties.outputs, k).attribute_name = '{v}'\n\
             else: m[k + '_attribute_name'] = '{v}'"
        )
    };
    let mut s = diff_scene_with(
        "diff_gn_out",
        "D.node_groups['Scatter'].interface.new_socket('Mask', in_out='OUTPUT', socket_type='NodeSocketFloat')\nC.view_layer.update()",
    );
    s.run(&name("old"));
    s.checkpoint();
    let (on, off) = (name("wet"), name("old"));
    s.cases(&[(
        &on,
        &off,
        &["modified/Cube: modifier settings: GN > Mask old -> wet"],
    )]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reads_long_collections_and_text_attributes() {
    let mut s = diff_scene_with(
        "diff_long",
        "b = D.metaballs.new('Blob'); o = D.objects.new('Blob', b); o.hide_viewport = True; C.scene.collection.objects.link(o)\nfor i in range(2100): b.elements.new().co.x = i * 9\nD.meshes['Cube'].attributes.new('tag', 'STRING', 'POINT').data[0].value = b'ab'\nD.meshes['Cube'].attributes.new('four', 'FLOAT4', 'POINT')",
    );
    s.cases(&[
        (
            "D.metaballs['Blob'].elements[2050].radius = 3",
            "D.metaballs['Blob'].elements[2050].radius = 2",
            &["other_data/Blob: elements changed (2100 items)"],
        ),
        (
            "D.meshes['Cube'].attributes['tag'].data[0].value = b'cd'",
            "D.meshes['Cube'].attributes['tag'].data[0].value = b'ab'",
            &["modified/Cube: attributes: tag changed (STRING per POINT)"],
        ),
        (
            "D.meshes['Cube'].attributes['four'].data[0].vector = (1, 0, 0, 0)",
            "D.meshes['Cube'].attributes['four'].data[0].vector = (0, 0, 0, 0)",
            &["modified/Cube: attributes: four changed (FLOAT4 per POINT)"],
        ),
    ]);
}

/// An add-on's node and socket: their code must not run, and what they hold
/// is told as not read instead of passing for equal.
#[test]
#[ignore = "needs Blender installed"]
fn diff_is_not_identical_when_something_could_not_be_read() {
    let mut s = DiffScene::start_with("diff_gaps", &["--factory-startup", "--exec", "full"]);
    s.run(
        r#"
import bpy, os
def spy(self):
    open(os.path.join(TMP, 'getter ran'), 'w').close()
    return 1.0
class SpySocket(bpy.types.NodeSocket):
    bl_idname = 'SpySocket'; bl_label = 'Spy'
    default_value: bpy.props.FloatProperty(get=spy)
    def draw(self, context, layout, node, text): pass
    def draw_color(self, context, node): return (1, 1, 1, 1)
class SpyNode(bpy.types.Node):
    bl_idname = 'SpyNode'; bl_label = 'Spy'
    def init(self, context): self.inputs.new('SpySocket', 'A')
class SpyGroup(bpy.types.PropertyGroup):
    value: bpy.props.FloatProperty(get=spy)
for c in (SpySocket, SpyNode, SpyGroup): bpy.utils.register_class(c)
bpy.types.Light.cycles_spy = bpy.props.PointerProperty(type=SpyGroup)
D.lights['Panel'].cycles_spy.name = 'set'
D.materials['Shared'].node_tree.nodes.new('SpyNode').name = 'Mine'
"#,
    );
    s.checkpoint();
    let (got, d) = s.report();
    assert_eq!(got, Vec::<String>::new());
    assert!(!s.tmp.0.join("getter ran").exists(), "add-on code ran");
    assert_eq!(d.data["identical"], false, "{}", d.text);
    let gaps = d.data["incomplete"].as_array().unwrap();
    let gap = |place: &str, path: &str| {
        gaps.iter()
            .find(|g| g["where"] == place && g["path"].as_str().unwrap().contains(path))
            .unwrap_or_else(|| panic!("{place} {path}: {gaps:#?}"))
    };
    assert_eq!(gap("material Shared", "Mine")["side"], "both");
    assert_eq!(gap("light Panel", "cycles_spy")["side"], "scene");
    assert_eq!(d.data["incomplete_count"], json!(gaps.len()));
    assert!(!d.text.contains("No object differs"), "{}", d.text);
    assert!(d.text.contains("Incomplete: "), "{}", d.text);

    // Edits still open in Edit Mode are not in the data that is read.
    s.run("D.materials['Shared'].node_tree.nodes.remove(D.materials['Shared'].node_tree.nodes['Mine'])\ndel bpy.types.Light.cycles_spy\nC.view_layer.objects.active = D.objects['Copy2']\nbpy.ops.object.mode_set(mode='EDIT')");
    s.checkpoint();
    let d = s.diff();
    assert_eq!(d.data["identical"], false, "{}", d.text);
    assert_eq!(
        d.data["incomplete"][0]["where"], "object Copy2",
        "{}",
        d.text
    );
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_texture_space_shown_key_and_child_seed() {
    let mut s = diff_scene_with(
        "diff_look",
        "m = D.meshes['Cube']; m.use_auto_texspace = False; m.texspace_size = (1, 1, 1)\no = D.objects['Cube']; o.show_only_shape_key = True; o.active_shape_key_index = 0",
    );
    s.cases(&[
        (
            "D.meshes['Cube'].texspace_size = (2, 1, 1)",
            "D.meshes['Cube'].texspace_size = (1, 1, 1)",
            &["modified/Cube: mesh settings: texspace_size (1, 1, 1) -> (2, 1, 1)"],
        ),
        (
            "D.objects['Cube'].active_shape_key_index = 1",
            "D.objects['Cube'].active_shape_key_index = 0",
            &["modified/Cube: settings: active_shape_key Basis -> Smile"],
        ),
        (
            "D.objects['Copy1'].particle_systems[0].child_seed = 5",
            "D.objects['Copy1'].particle_systems[0].child_seed = 0",
            &["modified/Copy1: particles: Hair > child_seed 0 -> 5"],
        ),
    ]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_key_settings_samples_and_strip_curves() {
    let curve = "c = D.objects['Copy2'].animation_data.action.layers[0].strips[0].channelbags[0].fcurves.find('location', index=2)\nk = c.keyframe_points[0]\n";
    let on = |code: &str| format!("{curve}{code}");
    let keys = "actions/Copy2Action: curves > location[2] > keys changed (2 keys)";
    let mut s = diff_scene_with(
        "diff_keys",
        "k = D.objects['Copy2'].animation_data.action.layers[0].strips[0].channelbags[0].fcurves.find('location', index=2).keyframe_points[0]\nk.handle_left_type = k.handle_right_type = 'FREE'; k.amplitude = k.period = 0; k.back = 1\no = D.objects.new('Strip', None); C.scene.collection.objects.link(o)\no.keyframe_insert('location', frame=1); o.location.x = 2; o.keyframe_insert('location', frame=9)\na = o.animation_data; t = a.nla_tracks.new(); t.name = 'T'\nst = t.strips.new('S', 1, a.action); st.action_slot = a.action.slots[0]; a.action = None\nst.use_animated_influence = True\nst.fcurves[0].keyframe_points[0].co.y = 1\nb = D.actions.new('Baked'); b.use_fake_user = True\ne = D.objects.new('Bake', None); C.scene.collection.objects.link(e); e.animation_data_create().action = b\ne.keyframe_insert('location', index=0, frame=1); e.location.x = 3; e.keyframe_insert('location', index=0, frame=9)\ne.animation_data.action.layers[0].strips[0].channelbags[0].fcurves[0].convert_to_samples(1, 9)",
    );
    let owned: Vec<(String, String, Vec<&str>)> = vec![
        (on("k.amplitude = 2"), on("k.amplitude = 0"), vec![keys]),
        (on("k.period = 3"), on("k.period = 0"), vec![keys]),
        (on("k.back = 4"), on("k.back = 1"), vec![keys]),
        (
            on("k.handle_right_type = 'ALIGNED'"),
            on("k.handle_right_type = 'FREE'"),
            vec![keys],
        ),
        (
            "D.actions['Baked'].layers[0].strips[0].channelbags[0].fcurves[0].sampled_points[3].co.y += 1".into(),
            "D.actions['Baked'].layers[0].strips[0].channelbags[0].fcurves[0].sampled_points[3].co.y -= 1".into(),
            vec!["actions/Baked: curves > location[0] > keys changed (8 samples)"],
        ),
        (
            "D.objects['Strip'].animation_data.nla_tracks[0].strips[0].fcurves[0].keyframe_points[0].co.y = 0.5".into(),
            "D.objects['Strip'].animation_data.nla_tracks[0].strips[0].fcurves[0].keyframe_points[0].co.y = 1".into(),
            vec!["modified/Strip: animation: nla > T > strips > S > fcurves > [0] > keys changed (1 keys)"],
        ),
    ];
    let cases: Vec<(&str, &str, &[&str])> = owned
        .iter()
        .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_slice()))
        .collect();
    s.cases(&cases);
}

/// Animation that is switched off does not set the value: the user does.
#[test]
#[ignore = "needs Blender installed"]
fn diff_compares_values_that_disabled_animation_leaves_alone() {
    let mut s = diff_scene_with(
        "diff_muted",
        r#"
def keyed(name):
    o = D.objects.new(name, None); C.scene.collection.objects.link(o)
    o.location = (4, 4, 4); o.keyframe_insert('location', frame=1)
    return o, o.animation_data
def strip(a):
    t = a.nla_tracks.new(); st = t.strips.new('S', 1, a.action); st.action_slot = a.action.slots[0]
    a.action = None
    return t, st
o, a = keyed('Curve'); a.action.layers[0].strips[0].channelbags[0].fcurves[0].mute = True
o, a = keyed('Track'); strip(a)[0].mute = True
o, a = keyed('Off'); strip(a); a.use_nla = False
o, a = keyed('Solo'); strip(a); a.nla_tracks.new().is_solo = True
o, a = keyed('Muted strip'); strip(a)[1].mute = True
o = D.objects.new('Driver', None); C.scene.collection.objects.link(o)
c = o.driver_add('location', 0); c.driver.expression = '3'; c.mute = True
"#,
    );
    let owned: Vec<(String, String, Vec<String>)> = ["Curve", "Track", "Off", "Solo", "Driver"]
        .iter()
        .map(|n| {
            let x = if *n == "Driver" { 0 } else { 4 };
            let set = |v: i32| format!("D.objects['{n}'].location.x = {v}");
            let told = if *n == "Curve" {
                "modified/Curve: transform: location (4, animated, animated) -> (9, animated, animated)".into()
            } else {
                format!("modified/{n}: transform moved by ({}, 0, 0)", 9 - x)
            };
            (set(9), set(x), vec![told])
        })
        .collect();
    let expected: Vec<Vec<&str>> = owned
        .iter()
        .map(|c| c.2.iter().map(String::as_str).collect())
        .collect();
    let cases: Vec<(&str, &str, &[&str])> = owned
        .iter()
        .zip(&expected)
        .map(|((a, b, _), c)| (a.as_str(), b.as_str(), c.as_slice()))
        .collect();
    s.cases(&cases);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_keeps_data_of_two_types_with_one_name_apart() {
    let mut s = diff_scene_with(
        "diff_types",
        "D.textures.new('Same', 'CLOUDS').use_fake_user = True\nC.scene.collection.objects.link(D.objects.new('Same', D.curves.new('Same', 'CURVE')))\nm = D.objects['Cube'].modifiers.new('Push', 'DISPLACE'); m.texture = D.textures['Same']; m.strength = 0",
    );
    s.cases(&[
        (
            "D.textures['Same'].noise_scale = 2",
            "D.textures['Same'].noise_scale = 0.25",
            &["other_data/Same: noise_scale 0.25 -> 2"],
        ),
        (
            "D.curves['Same'].resolution_u = 3",
            "D.curves['Same'].resolution_u = 12",
            &["other_data/Same: resolution_u 12 -> 3"],
        ),
    ]);
    s.run("D.textures['Same'].noise_scale = 2; D.curves['Same'].resolution_u = 3");
    let d = s.diff();
    let mut types: Vec<&str> = d.data["other_data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    types.sort();
    assert_eq!(types, ["Curve", "Texture"]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_reordered_stacks() {
    let mut s = diff_scene_with(
        "diff_order",
        r#"
o = D.objects.new('Layers', None); C.scene.collection.objects.link(o)
o.keyframe_insert('location', frame=1); a = o.animation_data
def track(name):
    t = a.nla_tracks.new(); t.name = name
    t.strips.new('S' + name, 1, D.objects['Copy2'].animation_data.action)
def tracks(names):
    for t in list(a.nla_tracks): a.nla_tracks.remove(t)
    for n in names: track(n)
tracks('AB')
D.objects['Copy1'].constraints.new('LIMIT_SCALE')
if hasattr(C.scene, 'compositor_effects'):
    C.scene.compositor_effects.clear()
    for n in 'XY': C.scene.compositor_effects.new(n)
"#,
    );
    let rebuild = |names: &str| {
        format!(
            "a = D.objects['Layers'].animation_data\nfor t in list(a.nla_tracks): a.nla_tracks.remove(t)\nfor n in '{names}':\n    t = a.nla_tracks.new(); t.name = n; t.strips.new('S' + n, 1, D.objects['Copy2'].animation_data.action)"
        )
    };
    let (ba, ab) = (rebuild("BA"), rebuild("AB"));
    s.cases(&[
        (
            &ba,
            &ab,
            &["modified/Layers: animation: nla order (A, B) -> (B, A)"],
        ),
        (
            "e = C.scene.compositor_effects; e.clear(); e.new('Y'); e.new('X')",
            "e = C.scene.compositor_effects; e.clear(); e.new('X'); e.new('Y')",
            &["scene/: compositor_effects order (X, Y) -> (Y, X)"],
        ),
        (
            "D.objects['Copy1'].constraints.move(1, 0)",
            "D.objects['Copy1'].constraints.move(1, 0)",
            &["modified/Copy1: constraints: order (Copy Location, Limit Scale) -> (Limit Scale, Copy Location)"],
        ),
    ]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reports_how_hair_points_are_split_into_curves() {
    let hair = |sizes: &str| {
        format!(
            "o = D.objects['Fur']; h = D.hair_curves.new('Fur next'); h.add_curves({sizes})\nold = o.data; o.data = h; D.hair_curves.remove(old); h.name = 'Fur'"
        )
    };
    let mut s = diff_scene_with(
        "diff_hair",
        "h = D.hair_curves.new('Fur'); h.add_curves([4, 6]); C.scene.collection.objects.link(D.objects.new('Fur', h))",
    );
    let (split, back) = (hair("[5, 5]"), hair("[4, 6]"));
    s.cases(&[(&split, &back, &["modified/Fur: geometry changed"])]);
}

/// Names the user picks that look like the marks between the two halves.
#[test]
#[ignore = "needs Blender installed"]
fn diff_reads_names_that_look_like_its_own_marks() {
    let mut s = diff_scene_with(
        "diff_marks",
        r#"
o = D.objects['Cube']
for k in ('$unknown', '$default', '$hash', '$animated', 'type', 'color', '~x'): o[k] = 1
o['deep'] = {'$unknown': 1, 'other': 1}
n = D.materials['Shared'].node_tree.nodes.new('ShaderNodeValue'); n.name = '$unknown'
n = D.materials['Shared'].node_tree.nodes.new('ShaderNodeMath'); n.name = 'type'
D.materials['Shared'].node_tree.nodes['Principled'].name = '$hash'
D.objects['Cube'].shape_key_add(name='animation').value = 0
D.node_groups['Scatter'].interface.new_socket('type', in_out='INPUT', socket_type='NodeSocketFloat')
"#,
    );
    let mut owned: Vec<(String, String, String)> = [
        "$unknown",
        "$default",
        "$hash",
        "$animated",
        "type",
        "color",
        "~x",
    ]
    .iter()
    .map(|k| {
        (
            format!("D.objects['Cube']['{k}'] = 2"),
            format!("D.objects['Cube']['{k}'] = 1"),
            format!("modified/Cube: custom properties: {k} 1 -> 2"),
        )
    })
    .collect();
    let node = |code: &str| format!("D.materials['Shared'].node_tree.nodes{code}");
    owned.extend([
        (
            "D.objects['Cube']['deep']['other'] = 2".to_string(),
            "D.objects['Cube']['deep']['other'] = 1".to_string(),
            "modified/Cube: custom properties: deep > other 1 -> 2".to_string(),
        ),
        (
            node("['$unknown'].outputs[0].default_value = 3"),
            node("['$unknown'].outputs[0].default_value = 0"),
            "materials/Shared: $unknown > Value 0 -> 3".to_string(),
        ),
        (
            node("['type'].operation = 'SINE'"),
            node("['type'].operation = 'ADD'"),
            "materials/Shared: type > operation ADD -> SINE".to_string(),
        ),
        (
            node("['$hash'].inputs['Roughness'].default_value = 1"),
            node("['$hash'].inputs['Roughness'].default_value = 0.5"),
            "materials/Shared: $hash > Roughness 0.5 -> 1".to_string(),
        ),
        (
            "D.meshes['Cube'].shape_keys.key_blocks['animation'].value = 1".to_string(),
            "D.meshes['Cube'].shape_keys.key_blocks['animation'].value = 0".to_string(),
            "modified/Cube: shape keys: animation > value 0 -> 1".to_string(),
        ),
    ]);
    let expected: Vec<[&str; 1]> = owned.iter().map(|c| [c.2.as_str()]).collect();
    let cases: Vec<(&str, &str, &[&str])> = owned
        .iter()
        .zip(&expected)
        .map(|((a, b, _), c)| (a.as_str(), b.as_str(), c.as_slice()))
        .collect();
    s.cases(&cases);
    // A property is removed while one called "type" changes.
    s.run("del D.objects['Cube']['~x']; D.objects['Cube']['type'] = 3");
    assert_eq!(
        s.report().0,
        [
            "modified/Cube: custom properties: type 1 -> 3",
            "modified/Cube: custom properties: ~x removed (1)",
        ]
    );
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_measures_every_transform_with_the_same_tolerance() {
    let mut s = diff_scene_with(
        "diff_far",
        "o = D.objects.new('Far', None); C.scene.collection.objects.link(o); o.location.y = 100000\no.keyframe_insert('location', index=0, frame=1)\nD.cameras['Camera'].clip_end = 100000",
    );
    s.cases(&[
        (
            "D.objects['Far'].location.y = 100000.5",
            "D.objects['Far'].location.y = 100000",
            &["modified/Far: transform: location (animated, 100000, 0) -> (animated, 100000.5, 0)"],
        ),
        (
            "D.cameras['Camera'].clip_end = 100000.5",
            "D.cameras['Camera'].clip_end = 100000",
            &["cameras/Camera: clip_end 100000 -> 100000.5"],
        ),
        // Objects without animation: the offset is part of their matrix.
        (
            "D.objects['Cube'].delta_location.z = 1",
            "D.objects['Cube'].delta_location.z = 0",
            &["modified/Cube: transform moved by (0, 0, 1)"],
        ),
    ]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_says_which_layers_new_topology_hides() {
    let mut s = diff_scene_with("diff_topology", "");
    s.run("m = D.meshes['Cube.001']; m.uv_layers[0].uv[0].vector.x += 0.5; m.vertices.add(1)");
    let d = s.diff();
    let m = &d.data["modified"][0];
    assert_eq!(m["changed"], json!(["geometry"]), "{}", d.text);
    assert_eq!(m["not_compared_separately"], json!(["uvs"]), "{}", d.text);
    assert!(d.text.contains("not compared separately"), "{}", d.text);
    let gaps = d.data["incomplete"].as_array().unwrap();
    assert_eq!(gaps[0]["where"], "object Copy1", "{gaps:#?}");
}

/// Everything here follows the frame; nobody edited it.
#[test]
#[ignore = "needs Blender installed"]
fn diff_does_not_take_another_frame_for_an_edit() {
    let mut s = diff_scene_with(
        "diff_frames",
        r#"
from mathutils import Vector
def key(owner, path, a, b, setter):
    setter(a); owner.keyframe_insert(path, frame=1)
    setter(b); owner.keyframe_insert(path, frame=20)
rig = D.objects['Rig']; pb = rig.pose.bones['Bone']; bone = D.armatures['Rig'].bones['Bone']; me = D.meshes['Copy' if 'Copy' in D.meshes else 'Cube.001']
pb['p"q'] = 0.0; bone['b'] = 0.0; me['m'] = 0.0
key(rig, 'pose.bones["Bone"]["p\\"q"]', 0.0, 9.0, lambda v: pb.__setitem__('p"q', v))
key(D.armatures['Rig'], 'bones["Bone"]["b"]', 0.0, 9.0, lambda v: bone.__setitem__('b', v))
key(me, '["m"]', 0.0, 9.0, lambda v: me.__setitem__('m', v))
cu = D.curves['Words']
key(cu, 'bevel_depth', 0.0, 0.5, lambda v: setattr(cu, 'bevel_depth', v))
o = D.objects['Panel']
key(o, 'hide_render', False, True, lambda v: setattr(o, 'hide_render', v))
key(o, 'hide_viewport', False, True, lambda v: setattr(o, 'hide_viewport', v))
c = D.objects['Cube']; b = c.modifiers['Bevel']
key(c, 'modifiers["Bevel"].show_viewport', True, False, lambda v: setattr(b, 'show_viewport', v))
key(c, 'modifiers["Bevel"].show_render', True, False, lambda v: setattr(b, 'show_render', v))
C.scene.frame_set(1)
"#,
    );
    s.run("C.scene.frame_set(20)");
    let (got, d) = s.report();
    assert_eq!(got, Vec::<String>::new());
    assert_eq!(d.data["identical"], true, "{}", d.text);
    s.run("D.curves['Words'].extrude = 0.25; D.objects['Rig'].pose.bones['Bone']['new'] = 1");
    assert_eq!(
        s.report().0,
        [
            "modified/Rig: pose: Bone > custom_properties > new added (1)",
            "modified/Words: geometry changed",
        ]
    );
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_reads_a_scene_with_not_a_number_in_it() {
    let mut s = diff_scene_with(
        "diff_nan",
        "D.objects['Copy1'].location.x = float('nan'); D.objects['Copy2'].scale.x = float('inf')\nD.objects['Cube']['odd'] = float('nan')\nD.armatures['Rig'].bones['Bone']['odd'] = float('-inf')",
    );
    s.run("D.objects['Copy1'].location.y = 3");
    assert_eq!(s.report().0, ["modified/Copy1: transform changed"]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_credits_every_object_sharing_a_mesh() {
    let mut s = diff_scene_with(
        "diff_credit",
        "C.scene.collection.objects.link(D.objects.new('Twin', D.meshes['Cube']))\nk = D.meshes['Cube'].shape_keys; k.key_blocks['Smile'].keyframe_insert('value', frame=1); k.animation_data.action.name = 'Grin'",
    );
    s.run("D.actions['Grin'].layers[0].strips[0].channelbags[0].fcurves[0].keyframe_points[0].co.y = 0.5");
    let d = s.diff();
    assert_eq!(
        d.data["actions"][0]["objects"],
        json!(["Cube", "Twin"]),
        "{}",
        d.text
    );
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_counts_what_its_lists_leave_out() {
    let mut s = diff_scene_with(
        "diff_counts",
        "for i in range(130):\n    D.objects['Cube'][f'p{i:03}'] = 0; C.scene[f'p{i:03}'] = 0",
    );
    s.run("for i in range(130):\n    D.objects['Cube'][f'p{i:03}'] = 1; C.scene[f'p{i:03}'] = 1\nfor i in range(120): C.scene.collection.objects.link(D.objects.new(f'N{i:03}', None))");
    let d = s.diff();
    let m = &d.data["modified"][0];
    assert_eq!(m["change_count"], 130, "{}", d.text);
    assert_eq!(m["changes"].as_array().unwrap().len(), 100);
    assert_eq!(d.data["scene_settings"]["change_count"], 130);
    assert!(d.text.contains("and 20 more"), "{}", d.text);
}

/// The scene is read while the other Blender runs: that read must not hold up
/// a cancel, nor leave the other Blender behind when it fails.
#[test]
#[ignore = "needs Blender installed"]
fn diff_stops_with_its_read_of_the_scene() {
    let mut s = DiffScene::start_with("diff_stop", &["--factory-startup", "--exec", "full"]);
    // A checkpoint that takes the other Blender several seconds.
    s.run("bpy.ops.mesh.primitive_grid_add(x_subdivisions=1000, y_subdivisions=1000)\no = C.object\nfor i in range(3): o.vertex_groups.new(name=str(i)).add(range(len(o.data.vertices)), 0.5, 'REPLACE')");
    s.checkpoint();
    s.run("D.objects.remove(D.objects['Grid'])\nfor i in range(400): D.meshes['Cube'].materials.append(D.materials.new(f'm{i}'))");
    let held = s.tmp.0.join("held");
    s.run("import hashlib, time, os\nreal = hashlib.real = hashlib.sha1\ndef slow(*a):\n    open(os.path.join(TMP, 'held'), 'w').close(); time.sleep(0.1)\n    return real(*a)\nhashlib.sha1 = slow");
    // Every material's name goes through the digest by way of a long text.
    s.run("for m in D.materials: m['long'] = m.name * 200");
    let id = s.mcp.next;
    s.mcp.next += 1;
    s.mcp.send(&json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": "file", "arguments": {"action": "diff", "path": s.checkpoint}}
    }));
    let sent = Instant::now();
    while !held.exists() {
        assert!(sent.elapsed() < Duration::from_secs(60), "never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    s.mcp.send(&json!({
        "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}
    }));
    let cancelled = Instant::now();
    s.run("import hashlib; hashlib.sha1 = hashlib.real");
    let took = cancelled.elapsed();
    assert!(took < Duration::from_secs(5), "cancel took {took:?}");

    s.run("import hashlib\ndef broken(*a): raise RuntimeError('no digest')\nhashlib.sha1 = broken");
    let started = Instant::now();
    let failed = s
        .mcp
        .call("file", json!({"action": "diff", "path": s.checkpoint}));
    let took = started.elapsed();
    s.run("import hashlib; hashlib.sha1 = hashlib.real");
    assert!(
        failed.error && failed.text.contains("no digest"),
        "{}",
        failed.text
    );
    assert!(took < Duration::from_secs(2), "failing took {took:?}");
    let left = if cfg!(windows) {
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", "Get-CimInstance Win32_Process -Filter \"name='blender.exe'\" | ForEach-Object CommandLine"])
            .output()
    } else {
        std::process::Command::new("ps")
            .args(["-axww", "-o", "args"])
            .output()
    };
    let left = String::from_utf8_lossy(&left.unwrap().stdout).into_owned();
    let folder = s.tmp.0.file_name().unwrap().to_string_lossy().into_owned();
    assert!(!left.contains(&folder), "left behind: {left}");
}

/// Data no object of the scene uses is read as closely as data in use.
#[test]
#[ignore = "needs Blender installed"]
fn diff_reads_the_geometry_of_unused_data() {
    let mut s = diff_scene_with(
        "diff_spare",
        r#"
t = D.curves.new('Sign', 'FONT'); t.body = 'inn'
me = D.meshes['Cube.001'].copy(); me.name = 'Spare mesh'
o = D.objects.new('tmp', me); o.shape_key_add(name='Basis'); o.shape_key_add(name='Up').value = 0
o.vertex_groups.new(name='G').add([0, 1], 0.5, 'REPLACE')
D.objects.remove(o)
lat = D.lattices.new('Spare cage')
hair = D.hair_curves.new('Spare fur'); hair.add_curves([4, 6])
bpy.ops.object.pointcloud_random_add(); o = C.object; dots = o.data; dots.name = 'Dots'; D.objects.remove(o)
gp = D.grease_pencils.new('Ink'); gp.layers.new('L').frames.new(1).drawing.add_strokes([3])
for x in (t, me, lat, hair, dots, gp): x.use_fake_user = True
C.view_layer.objects.active = D.objects['Cube']
"#,
    );
    s.cases(&[
        (
            "D.curves['Sign'].body = 'mill'",
            "D.curves['Sign'].body = 'inn'",
            &["other_data/Sign: geometry changed"],
        ),
        (
            "D.meshes['Spare mesh'].vertices[0].co.z += 1",
            "D.meshes['Spare mesh'].vertices[0].co.z -= 1",
            &["meshes/Spare mesh: geometry changed"],
        ),
        (
            "D.meshes['Spare mesh'].uv_layers[0].uv[0].vector.x += 0.25",
            "D.meshes['Spare mesh'].uv_layers[0].uv[0].vector.x -= 0.25",
            &["meshes/Spare mesh: uvs > UVMap changed (FLOAT2 per CORNER)"],
        ),
        (
            "D.meshes['Spare mesh'].shape_keys.key_blocks['Up'].value = 1",
            "D.meshes['Spare mesh'].shape_keys.key_blocks['Up'].value = 0",
            &["meshes/Spare mesh: shape_keys > Up > value 0 -> 1"],
        ),
        (
            "D.meshes['Spare mesh'].vertices[0].groups[0].weight = 0.75",
            "D.meshes['Spare mesh'].vertices[0].groups[0].weight = 0.5",
            &["meshes/Spare mesh: vertex_groups > #0 changed (2 vertices)"],
        ),
        (
            "D.meshes['Spare mesh'].materials[1] = None",
            "D.meshes['Spare mesh'].materials[1] = D.materials['Other']",
            &["meshes/Spare mesh: materials (Shared, Other) -> (Shared, none)"],
        ),
        (
            "D.lattices['Spare cage'].points[0].co_deform.x -= 0.25",
            "D.lattices['Spare cage'].points[0].co_deform.x += 0.25",
            &["other_data/Spare cage: geometry changed"],
        ),
        (
            "D.hair_curves['Spare fur'].points[0].position.x += 1",
            "D.hair_curves['Spare fur'].points[0].position.x -= 1",
            &["other_data/Spare fur: geometry changed"],
        ),
        (
            "v = D.pointclouds['Dots'].points[0]; C.scene.cursor.location = v.co; v.co = (9, 9, 9)",
            "D.pointclouds['Dots'].points[0].co = C.scene.cursor.location",
            &["other_data/Dots: geometry changed"],
        ),
        (
            "D.grease_pencils['Ink'].layers[0].frames[0].drawing.strokes[0].points[0].position = (1, 2, 3)",
            "D.grease_pencils['Ink'].layers[0].frames[0].drawing.strokes[0].points[0].position = (0, 0, 0)",
            &["other_data/Ink: geometry changed"],
        ),
    ]);
    s.run("D.meshes['Spare mesh'].vertices[0].co.z += 1");
    let d = s.diff();
    assert_eq!(d.data["meshes"][0]["unused"], true, "{}", d.text);
    s.run("D.meshes['Spare mesh'].vertices[0].co.z -= 1");
    // Put to use, it is neither removed nor changed: the object is new.
    s.run("C.scene.collection.objects.link(D.objects.new('User', D.meshes['Spare mesh']))");
    assert_eq!(s.report().0, ["added/User"]);
    s.checkpoint();
    // Out of use and edited: both are told.
    s.run("D.objects.remove(D.objects['User']); D.meshes['Spare mesh'].vertices[0].co.z += 1");
    assert_eq!(
        s.report().0,
        ["removed/User", "meshes/Spare mesh: geometry changed"]
    );
}

/// One keyed index must not hide the others of an array too long to list.
#[test]
#[ignore = "needs Blender installed"]
fn diff_masks_animated_channels_before_it_hashes() {
    let mut s = diff_scene_with(
        "diff_long_keyed",
        "o = D.objects['Cube']; o['long'] = [0.0] * 65; o.keyframe_insert('[\"long\"]', index=0, frame=1)\no['long'][0] = 8.0; o.keyframe_insert('[\"long\"]', index=0, frame=20); C.scene.frame_set(1)",
    );
    s.cases(&[
        (
            "D.objects['Cube']['long'][1] = 5.0",
            "D.objects['Cube']['long'][1] = 0.0",
            &["modified/Cube: custom properties: long changed (65 values)"],
        ),
        (
            "C.scene.frame_set(20)\nD.objects['Cube']['note'] = 'x'",
            "C.scene.frame_set(1)\nD.objects['Cube']['note'] = 'mine'",
            &["modified/Cube: custom properties: note mine -> x"],
        ),
    ]);
}

#[test]
#[ignore = "needs Blender installed"]
fn diff_matches_replaced_datablocks_by_their_place() {
    let mut s = diff_scene_with(
        "diff_places",
        r#"
a = D.materials.new('A'); b = a.copy(); b.name = 'B'
me = D.meshes.new('Two'); me.materials.append(a); me.materials.append(b)
C.scene.collection.objects.link(D.objects.new('Two', me))
"#,
    );
    let rough = "node_tree.nodes['Principled BSDF'].inputs['Roughness'].default_value";
    s.run(&format!(
        "D.materials['A'].name = 'C'; D.materials['B'].name = 'D'; D.materials['D'].{rough} = 0.875"
    ));
    let (got, d) = s.report();
    let of = |d: &Outcome, name: &str| {
        d.data["materials"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name}: {}", d.text))
    };
    assert_eq!(of(&d, "C")["replaces"], "A");
    assert_eq!(of(&d, "D")["replaces"], "B");
    let edit = "materials/D: Principled BSDF > Roughness 0.5 -> 0.875".to_string();
    assert!(got.contains(&edit), "{got:#?}");
    assert_eq!(d.data["incomplete_count"], 0, "{}", d.text);

    // Slots taken away and added again elsewhere: nothing says which is which.
    s.run("me = D.meshes['Two']; c, x = D.materials['C'], D.materials['D']; me.materials.clear()\nfor m in (None, None, c, x): me.materials.append(m)");
    let (got, d) = s.report();
    for name in ["C", "D"] {
        let m = of(&d, name);
        assert_eq!(m["replaces"], Value::Null, "{}", d.text);
        let mut maybe: Vec<&str> = m["may_replace"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_str().unwrap())
            .collect();
        maybe.sort();
        assert_eq!(maybe, ["A", "B"]);
    }
    assert!(got.contains(&edit), "{got:#?}");
    assert!(d.text.contains("not certain"), "{}", d.text);

    // The first of three slots removed, the second renamed and edited: it now
    // stands where the first was, and the third where it was.
    s.run(&format!(
        "me = D.meshes.new('Three')\nfor n, r in (('P', 0.5), ('Q', 0.25), ('R', 0.75)):\n    x = D.materials.new(n); x.{rough} = r; me.materials.append(x)\nC.scene.collection.objects.link(D.objects.new('Three', me))"
    ));
    s.checkpoint();
    s.run(&format!(
        "D.meshes['Three'].materials.pop(index=0); q = D.materials['Q']; q.name = 'S'; q.{rough} = 0.875"
    ));
    let d = s.diff();
    let m = of(&d, "S");
    assert_eq!(m["replaces"], Value::Null, "{}", d.text);
    assert_eq!(m["may_replace"], json!(["P", "Q"]), "{}", d.text);
}
