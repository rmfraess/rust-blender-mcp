//! Wire protocol shared by the MCP server and the in-Blender bridge.
//!
//! Frames are a little-endian u32 length followed by a MessagePack body.
//! The connection is multiplexed: every request carries an id and the bridge
//! may interleave progress events with final results.

pub mod args;
pub mod files;
pub mod keys;
pub mod render;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
use std::path::PathBuf;

pub use args::*;

pub const PROTO_VERSION: u32 = 1;
/// Upper bound for one frame (512 MiB): large enough for bulk mesh data.
pub const MAX_FRAME: usize = 512 << 20;
/// Largest frame accepted before a peer has authenticated: a Hello is tiny.
pub const HELLO_MAX_FRAME: usize = 64 << 10;
pub const APP_DIR: &str = "rust-blender-mcp";
/// Features this bridge offers beyond the base protocol, announced in the
/// handshake and the instance file so a server can tell what an older bridge
/// lacks.
pub const BRIDGE_CAPABILITIES: &[&str] = &["batch", "revisions"];
/// Environment variable that makes the bridge also listen on TCP, e.g.
/// `127.0.0.1:19876` (or port 0 for any free port). Unset: local socket only.
pub const TCP_LISTEN_ENV: &str = "BMCP_TCP_LISTEN";

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("encode: {0}")]
    Encode(#[from] rmp_serde::encode::Error),
    #[error("decode: {0}")]
    Decode(#[from] rmp_serde::decode::Error),
    #[error("frame of {0} bytes exceeds the limit")]
    TooLarge(usize),
}

/// How much the bridge lets scripts do. Chosen by the client at handshake and
/// enforced inside Blender at run time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExecPolicy {
    /// No arbitrary Python at all.
    Off,
    /// Restricted builtins, import allowlist, denied attributes.
    #[default]
    Guarded,
    /// Unrestricted Python.
    Full,
}

impl std::str::FromStr for ExecPolicy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "guarded" | "safe" => Ok(Self::Guarded),
            "full" => Ok(Self::Full),
            other => Err(format!(
                "unknown exec policy '{other}' (off, guarded, full)"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub proto: u32,
    pub token: String,
    pub client: String,
    pub policy: ExecPolicy,
    /// Reject every operation that modifies the scene or the disk.
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloAck {
    pub ok: bool,
    pub error: Option<String>,
    pub blender_version: String,
    pub bridge_version: String,
    pub headless: bool,
    pub pid: u32,
    /// See BRIDGE_CAPABILITIES. Empty from bridges that predate it.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Written by the bridge into the instances directory so servers can find it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceFile {
    pub pid: u32,
    pub pipe: String,
    pub token: String,
    pub blender_version: String,
    pub bridge_version: String,
    pub headless: bool,
    pub started_unix: u64,
    /// See BRIDGE_CAPABILITIES. Empty from bridges that predate it.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Address of the optional TCP listener (enabled with BMCP_TCP_LISTEN),
    /// as actually bound: the real port when port 0 was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp: Option<String>,
}

// One message is decoded, handled and dropped: boxing the request would only
// add an allocation.
#[allow(
    clippy::large_enum_variant,
    reason = "decoded, handled and dropped: boxing only adds an allocation"
)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientMsg {
    Request {
        id: u64,
        op: Op,
    },
    /// Interrupts the request if it is running, drops it if it is queued.
    Cancel {
        id: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BridgeMsg {
    Progress {
        id: u64,
        fraction: f32,
        message: String,
    },
    Done {
        id: u64,
        result: Result<Reply, Failure>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailKind {
    /// The user's script raised.
    Python,
    /// Blocked by the exec policy or read-only mode.
    Denied,
    /// Bad arguments.
    Invalid,
    Cancelled,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Failure {
    pub kind: FailKind,
    pub message: String,
}

impl Failure {
    pub fn new(kind: FailKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Blob {
    pub name: String,
    pub mime: String,
    #[serde(with = "serde_bytes")]
    pub bytes: Vec<u8>,
}

/// Result of an operation: text meant for the model, optional structured data
/// for the server, and binary attachments (images, geometry).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Reply {
    pub text: String,
    #[serde(default)]
    pub data: Option<serde_json::Value>,
    #[serde(default)]
    pub blobs: Vec<Blob>,
}

impl Reply {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Default::default()
        }
    }
}

pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, ProtoError> {
    let mut buf = vec![0u8; 4];
    rmp_serde::encode::write_named(&mut buf, msg)?;
    let len = buf.len() - 4;
    if len > MAX_FRAME {
        return Err(ProtoError::TooLarge(len));
    }
    buf[..4].copy_from_slice(&(len as u32).to_le_bytes());
    Ok(buf)
}

pub fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, ProtoError> {
    Ok(rmp_serde::from_slice(body)?)
}

pub fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> Result<(), ProtoError> {
    w.write_all(&encode(msg)?)?;
    w.flush()?;
    Ok(())
}

pub fn read_frame<R: Read, T: DeserializeOwned>(r: &mut R) -> Result<T, ProtoError> {
    read_frame_limited(r, MAX_FRAME)
}

/// Like read_frame with a smaller size cap. The buffer grows as bytes arrive,
/// so a peer that announces a huge frame and sends nothing costs no memory.
pub fn read_frame_limited<R: Read, T: DeserializeOwned>(
    r: &mut R,
    max: usize,
) -> Result<T, ProtoError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > max.min(MAX_FRAME) {
        return Err(ProtoError::TooLarge(len));
    }
    let mut body = Vec::with_capacity(len.min(16 << 20));
    let got = r.by_ref().take(len as u64).read_to_end(&mut body)?;
    if got != len {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    decode(&body)
}

/// Local socket name for a pipe id: a named pipe on Windows, an abstract or
/// file socket elsewhere.
pub fn socket_name(pipe: &str) -> io::Result<interprocess::local_socket::Name<'static>> {
    use interprocess::local_socket::{
        GenericFilePath, GenericNamespaced, NameType, ToFsName, ToNsName,
    };
    if GenericNamespaced::is_supported() {
        pipe.to_string().to_ns_name::<GenericNamespaced>()
    } else {
        std::env::temp_dir()
            .join(format!("{pipe}.sock"))
            .to_fs_name::<GenericFilePath>()
    }
}

pub fn app_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(APP_DIR)
}

pub fn instances_dir() -> PathBuf {
    app_dir().join("instances")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let msg = BridgeMsg::Done {
            id: 7,
            result: Ok(Reply {
                text: "ok".into(),
                data: Some(serde_json::json!({"a": [1, 2.5, "x"], "b": null})),
                blobs: vec![Blob {
                    name: "v".into(),
                    mime: "image/png".into(),
                    bytes: vec![1, 2, 3],
                }],
            }),
        };
        let buf = encode(&msg).unwrap();
        let back: BridgeMsg = read_frame(&mut &buf[..]).unwrap();
        match back {
            BridgeMsg::Done { id, result: Ok(r) } => {
                assert_eq!(id, 7);
                assert_eq!(r.blobs[0].bytes, vec![1, 2, 3]);
                assert_eq!(r.data.unwrap()["a"][1], 2.5);
            }
            _ => panic!("wrong variant"),
        }
        let req = ClientMsg::Request {
            id: 1,
            op: Op::Exec(ExecArgs {
                code: "1+1".into(),
                ..Default::default()
            }),
        };
        let buf = encode(&req).unwrap();
        let _: ClientMsg = read_frame(&mut &buf[..]).unwrap();
    }

    #[test]
    fn batch_survives_the_wire() {
        let req = ClientMsg::Request {
            id: 3,
            op: Op::Batch(BatchArgs {
                steps: vec![BatchStep {
                    op: "object".into(),
                    args: serde_json::json!({"action": "create", "kind": "cube", "location": [1, 2.5, -3]})
                        .as_object()
                        .cloned()
                        .unwrap(),
                    id: Some("a".into()),
                }],
                expected_revision: Some(7),
                ..Default::default()
            }),
        };
        let buf = encode(&req).unwrap();
        let ClientMsg::Request {
            op: Op::Batch(a), ..
        } = read_frame(&mut &buf[..]).unwrap()
        else {
            panic!("wrong variant");
        };
        assert!(a.atomic && a.expected_revision == Some(7));
        let Op::Object(o) = a.steps[0].to_op().unwrap() else {
            panic!("wrong op");
        };
        assert_eq!(o.location, Some([1.0, 2.5, -3.0]));
    }

    #[test]
    fn new_object_and_modifier_fields_default_to_legacy_behaviour() {
        let o: ObjectArgs =
            serde_json::from_value(serde_json::json!({"action": "apply", "objects": ["A"]}))
                .unwrap();
        assert!(o.shared_policy.is_none() && o.props.is_empty() && o.unset.is_empty());
        assert!(!o.yaw_only && !o.collection_instance);
        let o: ObjectArgs =
            serde_json::from_value(serde_json::json!({"action": "custom_props"})).unwrap();
        assert_eq!(o.action, ObjectAction::CustomProps);

        let m: ModifierArgs =
            serde_json::from_value(serde_json::json!({"action": "list"})).unwrap();
        assert!(m.objects.is_empty() && m.viewport.is_none() && m.render.is_none());
        assert!(!Op::Modifier(m).mutates());
        let m: ModifierArgs =
            serde_json::from_value(serde_json::json!({"objects": ["A"], "type": "BEVEL"})).unwrap();
        assert_eq!(m.action, ModifierAction::Add);
        assert!(Op::Modifier(m).mutates());
    }

    #[test]
    fn look_args_stay_compatible() {
        let old: LookArgs = serde_json::from_str(r#"{"shading": "xray"}"#).unwrap();
        assert_eq!(old.shading, Shading::Xray);
        assert!(!old.labels && old.crop.is_none() && old.clip.is_none());
        let new: LookArgs = serde_json::from_str(
            r#"{"view": "compare", "shading": "face_orientation", "labels": true,
                "crop": [0.25, 0.25, 0.75, 0.75], "clip": [0.1, 50]}"#,
        )
        .unwrap();
        assert_eq!(new.view, LookView::Compare);
        assert_eq!(new.shading, Shading::FaceOrientation);
        assert_eq!(new.crop, Some([0.25, 0.25, 0.75, 0.75]));
        assert_eq!(new.clip, Some([0.1, 50.0]));
        for (s, v) in [
            ("material_id", Shading::MaterialId),
            ("uv_checker", Shading::UvChecker),
            ("clay", Shading::Clay),
            ("wireframe", Shading::Wireframe),
        ] {
            let a: LookArgs = serde_json::from_value(serde_json::json!({"shading": s})).unwrap();
            assert_eq!(a.shading, v);
        }
    }

    #[test]
    fn older_shapes_still_parse() {
        let old = r#"{"pid": 1, "pipe": "p", "token": "t", "blender_version": "5.2",
                      "bridge_version": "0.2.3", "headless": true, "started_unix": 0}"#;
        let info: InstanceFile = serde_json::from_str(old).unwrap();
        assert!(info.tcp.is_none());
        assert!(!serde_json::to_string(&info).unwrap().contains("tcp"));
        let dup: ObjectArgs =
            serde_json::from_str(r#"{"action": "duplicate", "objects": ["A"], "linked": true}"#)
                .unwrap();
        assert_eq!(dup.linked, Some(true));
        let scatter: ObjectArgs =
            serde_json::from_str(r#"{"action": "scatter", "objects": ["A"], "surface": ["B"]}"#)
                .unwrap();
        assert_eq!(scatter.action, ObjectAction::Scatter);
        assert_eq!(
            (scatter.linked, scatter.count, scatter.seed),
            (None, None, None)
        );
    }

    #[test]
    fn limited_reader_caps_size_and_survives_lying_headers() {
        let hello = Hello {
            proto: PROTO_VERSION,
            token: "t".into(),
            client: "test".into(),
            policy: ExecPolicy::default(),
            read_only: false,
        };
        let buf = encode(&hello).unwrap();
        let ok: Hello = read_frame_limited(&mut &buf[..], HELLO_MAX_FRAME).unwrap();
        assert_eq!(ok.token, "t");
        // A header announcing more than the cap is refused before any read.
        let big = (HELLO_MAX_FRAME as u32 + 1).to_le_bytes();
        assert!(matches!(
            read_frame_limited::<_, Hello>(&mut &big[..], HELLO_MAX_FRAME),
            Err(ProtoError::TooLarge(_))
        ));
        // A header announcing a frame that never arrives is an error, not a hang
        // or a giant allocation.
        let mut liar = (MAX_FRAME as u32).to_le_bytes().to_vec();
        liar.extend_from_slice(b"abc");
        assert!(read_frame::<_, Hello>(&mut &liar[..]).is_err());
    }

    #[test]
    fn inventory_dedupe_and_delete_dry_runs_only_read() {
        let file = |v: serde_json::Value| Op::File(serde_json::from_value(v).unwrap());
        let plan = file(serde_json::json!({"action": "dedupe", "dry_run": true}));
        assert!(!plan.mutates());
        let run = file(serde_json::json!({"action": "dedupe", "kinds": ["meshes"]}));
        assert!(run.mutates());
        let Op::File(a) = &run else { unreachable!() };
        assert_eq!(
            (a.action, a.kinds.as_slice()),
            (FileAction::Dedupe, &["meshes".to_string()][..])
        );

        let object =
            |v: serde_json::Value| Op::Object(Box::new(serde_json::from_value(v).unwrap()));
        let look =
            object(serde_json::json!({"action": "delete", "objects": ["A"], "dry_run": true}));
        assert!(!look.mutates());
        let gone = object(serde_json::json!({"action": "delete", "objects": ["A"],
                                             "include_children": true, "mode": "unlink"}));
        assert!(gone.mutates());
        // dry_run belongs to delete: any other action still counts as a change.
        assert!(
            object(serde_json::json!({"action": "proxy", "objects": ["A"], "dry_run": true}))
                .mutates()
        );

        let scene: SceneArgs =
            serde_json::from_value(serde_json::json!({"instances": true, "limit": 5})).unwrap();
        assert!(scene.instances && !Op::Scene(scene).mutates());
        let measure: MeasureArgs = serde_json::from_value(serde_json::json!(
            {"action": "check", "profile": "heavy", "top": 5, "max_subdiv": 3}
        ))
        .unwrap();
        let check = measure.to_check();
        assert_eq!(
            (check.profile, check.top, check.max_subdiv),
            (CheckProfile::Heavy, Some(5), Some(3))
        );
        assert!(!Op::Measure(measure).mutates());
        // A plan written for the old check tool still reaches the heavy profile.
        let step = BatchStep {
            op: "check".into(),
            args: serde_json::json!({"profile": "heavy", "top": 3})
                .as_object()
                .cloned()
                .unwrap(),
            id: None,
        };
        let Ok(Op::Measure(m)) = step.to_op() else {
            panic!("check steps become measure")
        };
        assert_eq!(
            (m.action, m.to_check().top),
            (MeasureAction::Check, Some(3))
        );

        // In a batch, a planning dedupe reads only; a real one changes the scene.
        let batch = |dry: bool| {
            Op::Batch(BatchArgs {
                steps: vec![BatchStep {
                    op: "file".into(),
                    args: serde_json::json!({"action": "dedupe", "dry_run": dry})
                        .as_object()
                        .cloned()
                        .unwrap(),
                    id: None,
                }],
                ..Default::default()
            })
        };
        assert!(!batch(true).mutates() && batch(false).mutates());

        // Older shapes keep their meaning.
        let old: ObjectArgs =
            serde_json::from_value(serde_json::json!({"action": "delete", "objects": ["A"]}))
                .unwrap();
        assert!(!old.dry_run && !old.include_children && old.mode.is_none());
        let old: FileArgs = serde_json::from_value(serde_json::json!({"action": "purge"})).unwrap();
        assert!(old.kinds.is_empty());
        let old: SceneArgs =
            serde_json::from_value(serde_json::json!({"fields": ["loc"]})).unwrap();
        assert!(!old.instances);
    }
}
