//! install and doctor: put the bridge into Blender and check the setup.

use crate::client::Client;
use crate::sessions::{bridge_library, discover, find_blender, module_file_name, platform};
use anyhow::{Context, bail};
use bmcp_proto::{ExecPolicy, Op, app_dir};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

const MANIFEST: &str = include_str!("../extension/blender_manifest.toml");
const LOADER: &str = include_str!("../extension/__init__.py");
pub const EXTENSION_ID: &str = "rust_blender_mcp";

/// Packs the loader, the manifest and the native bridge into an extension zip.
pub fn build_extension_zip(dest: &Path) -> anyhow::Result<()> {
    let bridge = std::fs::read(bridge_library()?).context("reading the bridge library")?;
    let file =
        std::fs::File::create(dest).with_context(|| format!("creating {}", dest.display()))?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let manifest = MANIFEST.replace("PLATFORM", platform()).replace(
        "version = \"0.1.0\"",
        &format!("version = \"{}\"", env!("CARGO_PKG_VERSION")),
    );
    for (name, bytes) in [
        ("blender_manifest.toml", manifest.as_bytes()),
        ("__init__.py", LOADER.as_bytes()),
        (module_file_name(), bridge.as_slice()),
    ] {
        zip.start_file(name, options)?;
        zip.write_all(bytes)?;
    }
    zip.finish()?;
    Ok(())
}

/// Copies this executable and the bridge library to a stable per-user
/// directory, so the MCP client keeps working when the build tree changes.
fn stable_copy() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let bin = app_dir().join("bin");
    if exe.parent() == Some(bin.as_path()) {
        return Ok(exe);
    }
    std::fs::create_dir_all(&bin)?;
    for src in [exe.clone(), bridge_library()?] {
        let dest = bin.join(src.file_name().context("file name")?);
        if dest.exists() && std::fs::remove_file(&dest).is_err() {
            // In use (a server is running from here): move it aside instead.
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            std::fs::rename(&dest, dest.with_extension(format!("old-{stamp}")))
                .with_context(|| format!("replacing {}", dest.display()))?;
        }
        std::fs::copy(&src, &dest).with_context(|| format!("copying to {}", dest.display()))?;
    }
    Ok(bin.join(exe.file_name().context("file name")?))
}

fn run(blender: &Path, args: &[&str]) -> anyhow::Result<(bool, String)> {
    let mut cmd = Command::new(blender);
    for var in crate::assets::KEY_VARS {
        cmd.env_remove(var);
    }
    let out = cmd
        .args(args)
        .output()
        .with_context(|| format!("running {}", blender.display()))?;
    Ok((
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    ))
}

/// False for the entry of a Blender that was killed and so never removed it;
/// the entry is deleted too.
fn still_running(info: &bmcp_proto::InstanceFile) -> bool {
    let probe = info.clone();
    let gone = std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return false;
        };
        rt.block_on(async {
            match crate::client::Client::connect(probe, bmcp_proto::ExecPolicy::Off, true).await {
                Ok(_) => false,
                Err(e) => e.downcast_ref::<std::io::Error>().is_some_and(|io| {
                    matches!(
                        io.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    )
                }),
            }
        })
    })
    .join()
    .unwrap_or(false);
    if gone {
        let _ =
            std::fs::remove_file(bmcp_proto::instances_dir().join(format!("{}.json", info.pid)));
    }
    !gone
}

pub fn install(blender: Option<&Path>, zip_only: Option<PathBuf>) -> anyhow::Result<()> {
    if let Some(dest) = zip_only {
        build_extension_zip(&dest)?;
        println!(
            "Wrote {}. Install it in Blender with Edit > Preferences > Get Extensions > Install from Disk.",
            dest.display()
        );
        return Ok(());
    }
    let blender = find_blender(blender)?;
    let loaded: Vec<u32> = discover()
        .iter()
        .filter(|i| !i.headless && still_running(i))
        .map(|i| i.pid)
        .collect();
    if !loaded.is_empty() {
        bail!(
            "Blender is running with the bridge loaded (pid {loaded:?}). Close it first: the native module cannot be replaced while in use."
        );
    }
    let dir = app_dir().join("extension");
    std::fs::create_dir_all(&dir)?;
    let zip = dir.join(format!("{EXTENSION_ID}-{}.zip", env!("CARGO_PKG_VERSION")));
    build_extension_zip(&zip)?;
    println!("Installing into {} ...", blender.display());
    let zip_s = zip.to_string_lossy().to_string();
    let (ok, log) = run(
        &blender,
        &[
            "--command",
            "extension",
            "install-file",
            "-r",
            "user_default",
            "--enable",
            &zip_s,
        ],
    )?;
    // Blender prints "Installed" or "Reinstalled" with the id on success. It
    // may also print harmless notices (a locked old copy it moved aside).
    let confirmed = log
        .lines()
        .any(|l| l.contains("nstalled") && l.contains(EXTENSION_ID));
    if !ok || !confirmed {
        bail!("Blender could not install the extension:\n{}", log.trim());
    }
    let exe = stable_copy()?;
    println!("Installed and enabled \"Blender MCP (Rust)\". It starts with Blender.\n");
    println!(
        "Register the server with your MCP client. Claude Code:\n  claude mcp add --scope user blender -- \"{}\"\n",
        exe.display()
    );
    println!(
        "Any other client (JSON config):\n  {{\"mcpServers\": {{\"blender\": {{\"command\": {}}}}}}}",
        serde_json::to_string(&exe.to_string_lossy())?
    );
    Ok(())
}

pub fn uninstall(blender: Option<&Path>) -> anyhow::Result<()> {
    let blender = find_blender(blender)?;
    let (ok, log) = run(
        &blender,
        &["--command", "extension", "remove", EXTENSION_ID],
    )?;
    if !ok || log.contains("Error") {
        bail!("Blender could not remove the extension:\n{}", log.trim());
    }
    println!("Removed the extension from {}.", blender.display());
    Ok(())
}

pub async fn doctor(blender: Option<&Path>, policy: ExecPolicy) -> anyhow::Result<()> {
    let mut problems = 0;
    let mut check = |ok: bool, label: &str, detail: String| {
        println!("[{}] {label}: {detail}", if ok { " ok " } else { "FAIL" });
        if !ok {
            problems += 1;
        }
    };
    println!(
        "rust-blender-mcp {} (exec policy: {policy:?})",
        env!("CARGO_PKG_VERSION")
    );
    match find_blender(blender) {
        Ok(path) => {
            let version = run(&path, &["--version"])
                .map(|(_, out)| out.lines().next().unwrap_or("").to_string())
                .unwrap_or_default();
            check(true, "Blender", format!("{} ({version})", path.display()));
            let listed = run(&path, &["--command", "extension", "list"])
                .map(|(_, out)| out)
                .unwrap_or_default();
            let installed = listed.contains(EXTENSION_ID);
            let disabled = installed
                && run(
                    &path,
                    &[
                        "--background",
                        "--python-expr",
                        "import bpy; print('BMCP_ENABLED', any(k.endswith('.rust_blender_mcp') for k in bpy.context.preferences.addons.keys()))",
                    ],
                )
                .is_ok_and(|(_, out)| out.contains("BMCP_ENABLED False"));
            check(
                installed && !disabled,
                "extension",
                if disabled {
                    "installed but disabled: enable it in Edit > Preferences > Add-ons".into()
                } else if installed {
                    "installed".into()
                } else {
                    "not installed; run: rust-blender-mcp install".into()
                },
            );
        }
        Err(e) => check(false, "Blender", format!("{e:#}")),
    }
    match bridge_library() {
        Ok(p) => check(true, "bridge library", p.display().to_string()),
        Err(e) => check(false, "bridge library", format!("{e:#}")),
    }
    let instances = discover();
    if instances.is_empty() {
        println!("[info] no Blender instance is running right now");
    }
    for info in instances {
        let label = format!("instance pid {}", info.pid);
        match Client::connect(info.clone(), policy, true).await {
            Ok(client) => {
                let started = std::time::Instant::now();
                let pong = client.call(Op::Ping, None).await.is_ok();
                check(
                    pong,
                    &label,
                    format!(
                        "Blender {} {}, bridge {}, ping {:.1} ms",
                        client.ack.blender_version,
                        if client.ack.headless {
                            "headless"
                        } else {
                            "interactive"
                        },
                        client.ack.bridge_version,
                        started.elapsed().as_secs_f64() * 1000.0
                    ),
                );
            }
            Err(e) => {
                // The process is gone and left its entry behind.
                let stale = e.downcast_ref::<std::io::Error>().is_some_and(|io| {
                    matches!(
                        io.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    )
                });
                if stale {
                    let _ = std::fs::remove_file(
                        bmcp_proto::instances_dir().join(format!("{}.json", info.pid)),
                    );
                    println!(
                        "[info] removed the entry of pid {}, which is no longer running",
                        info.pid
                    );
                } else {
                    check(false, &label, format!("{e:#}"));
                }
            }
        }
    }
    if problems > 0 {
        bail!("{problems} problem(s) found");
    }
    println!("Everything looks good.");
    Ok(())
}
