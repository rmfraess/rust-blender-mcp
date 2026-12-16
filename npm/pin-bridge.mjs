// Pins the bridge checksums of a finished GitHub release in the server crate:
//   node npm/pin-bridge.mjs <version>
// Run it after the release workflow and before `cargo publish`.
import { writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const version = process.argv[2];
if (!version) throw new Error("usage: node npm/pin-bridge.mjs <version>");
const url = `https://github.com/EL4CTEO/rust-blender-mcp/releases/download/v${version}/SHA256SUMS`;
const reply = await fetch(url);
if (!reply.ok) throw new Error(`${url}: HTTP ${reply.status}`);
const pins = (await reply.text()).split("\n").filter((line) => /^[0-9a-f]{64} [ *]bmcp_bridge-/.test(line));
if (pins.length !== 5) throw new Error(`expected 5 bridge checksums, found ${pins.length}`);
const file = path.join(path.dirname(fileURLToPath(import.meta.url)), "..", "crates", "server", "src", "bridge.sha256");
writeFileSync(file, `# ${version}\n${pins.join("\n")}\n`);
console.log(`pinned ${pins.length} checksums of v${version} in ${file}`);
