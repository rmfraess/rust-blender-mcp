//! The Poly Haven texture search of the built server against the real site.
//! No Blender; it needs the internet, so it is ignored by default:
//!
//!     cargo test -p rust-blender-mcp --test live_polyhaven -- --ignored

use base64::Engine;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// Just enough of an MCP client to call one tool at a time.
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    fn start(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rust-blender-mcp"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("server starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut mcp = Self {
            child,
            stdin,
            stdout,
            next: 1,
        };
        mcp.request("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "live", "version": "0"}}));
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
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).unwrap();
            assert!(read > 0, "the server closed before replying to {method}");
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == json!(id) {
                return reply;
            }
        }
    }

    /// The content blocks of an assets call that succeeded.
    fn assets(&mut self, args: Value) -> Vec<Value> {
        let reply = self.request("tools/call", json!({"name": "assets", "arguments": args}));
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        reply["result"]["content"].as_array().unwrap().clone()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// The text of a reply that has no picture.
fn only_text(content: &[Value]) -> &str {
    assert_eq!(content.len(), 1, "{content:?}");
    content[0]["text"].as_str().unwrap()
}

/// The id and first dimension of each texture line of a search reply.
fn texture_widths(text: &str) -> Vec<(String, f64)> {
    text.lines()
        .filter_map(|line| {
            let mut columns = line.split(" | ");
            let id = columns.next()?.to_string();
            let width = columns.next()?.split_once(" x ")?.0.parse().ok()?;
            Some((id, width))
        })
        .collect()
}

#[test]
#[ignore = "needs the internet"]
fn texture_search_gives_sizes_filters_and_a_sheet() {
    // Search stays open to a read-only server and to one with a remote
    // Blender, which need not even be there.
    for args in [
        &[][..],
        &["--read-only", "--connect", "127.0.0.1:9", "--token", "none"][..],
    ] {
        let mut mcp = Mcp::start(args);
        let content = mcp.assets(json!({"action": "search", "query": "mud", "sheet": true}));
        assert_eq!(content.len(), 2, "{content:?}");
        let text = content[0]["text"].as_str().unwrap();
        let first: Vec<&str> = text.lines().next().unwrap().split(" | ").collect();
        assert_eq!(first[1], "1", "{text}");
        assert!(text.contains("Poly Haven (polyhaven.com)"), "{text}");
        assert!(text.contains("first 16 of the 20 lines"), "{text}");
        assert_eq!(content[1]["mimeType"], "image/jpeg");
        let jpeg = base64::engine::general_purpose::STANDARD
            .decode(content[1]["data"].as_str().unwrap())
            .unwrap();
        let sheet = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).unwrap();
        assert!(sheet.width() > 1000 && sheet.height() > 1000);

        let search = json!({"action": "search", "query": "mud", "limit": 100});
        let all = texture_widths(only_text(&mcp.assets(search.clone())));
        assert!(all.iter().any(|(id, _)| id == "snow_field_aerial"));
        let mut narrow = search;
        narrow["max_width"] = json!(3);
        let narrow = texture_widths(only_text(&mcp.assets(narrow)));
        assert!(!narrow.iter().any(|(id, _)| id == "snow_field_aerial"));
        let wanted: Vec<_> = all.into_iter().filter(|(_, w)| *w <= 3.0).collect();
        assert_eq!(narrow, wanted);

        let none = mcp
            .assets(json!({"action": "search", "query": "mud", "min_width": 5000, "sheet": true}));
        let none = only_text(&none);
        assert!(
            none.contains("none with a width of at least 5000 m"),
            "{none}"
        );
    }
}
