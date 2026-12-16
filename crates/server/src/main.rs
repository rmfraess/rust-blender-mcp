mod assets;
mod client;
mod images;
mod jobs;
mod order;
mod post;
mod review;
mod schema;
mod sessions;
mod setup;
mod texsets;
mod tools;

use anyhow::Context;
use bmcp_proto::{ExecPolicy, Op};
use clap::{Args, Parser, Subcommand};
use rmcp::ServiceExt;
use sessions::{Config, Remote, Sessions};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "rust-blender-mcp",
    version,
    about = "MCP server for Blender, written in Rust"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    opts: Opts,
}

#[derive(Args, Clone)]
struct Opts {
    /// What Python scripts may do: off, guarded or full.
    #[arg(
        long = "exec",
        env = "BMCP_EXEC",
        default_value = "guarded",
        global = true,
        value_parser = exec_policy
    )]
    exec: ExecPolicy,
    /// Refuse every operation that changes the scene or writes files.
    #[arg(
        long,
        env = "BMCP_READ_ONLY",
        global = true,
        action = clap::ArgAction::SetTrue,
        value_parser = clap::builder::FalseyValueParser::new()
    )]
    read_only: bool,
    /// Path to the Blender executable used when launching instances.
    #[arg(
        long,
        env = "BLENDER_PATH",
        global = true,
        value_parser = clap::builder::OsStringValueParser::new()
    )]
    blender: Option<std::ffi::OsString>,
    /// Only talk to the Blender process with this pid.
    #[arg(long, global = true)]
    pid: Option<u32>,
    /// Start launched Blender instances with --factory-startup (skips user addons and startup file).
    #[arg(
        long,
        env = "BMCP_FACTORY_STARTUP",
        global = true,
        action = clap::ArgAction::SetTrue,
        value_parser = clap::builder::FalseyValueParser::new()
    )]
    factory_startup: bool,
    /// Talk to a Blender bridge over TCP (host:port) instead of local
    /// instances, e.g. across the LAN or through an SSH tunnel. The bridge
    /// listens when Blender runs with BMCP_TCP_LISTEN set.
    #[arg(long, env = "BMCP_CONNECT", global = true, value_name = "HOST:PORT")]
    connect: Option<String>,
    /// Token of the remote bridge: the "token" field of its instance file.
    #[arg(long, env = "BMCP_TOKEN", global = true, hide_env_values = true)]
    token: Option<String>,
    /// Make the Blender instances this server launches also listen on TCP at
    /// this address (port 0 picks a free port).
    #[arg(long, env = "BMCP_TCP_LISTEN", global = true, value_name = "HOST:PORT")]
    tcp_listen: Option<String>,
    /// Sketchfab API token (https://sketchfab.com/settings/password), needed
    /// to import Sketchfab models. Searching works without one.
    #[arg(
        long,
        env = "BMCP_SKETCHFAB_TOKEN",
        global = true,
        hide_env_values = true
    )]
    sketchfab_token: Option<String>,
    /// Poly Pizza API key (https://poly.pizza/settings/api), needed to search
    /// and import Poly Pizza models.
    #[arg(
        long,
        env = "BMCP_POLYPIZZA_KEY",
        global = true,
        hide_env_values = true
    )]
    polypizza_key: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the MCP server on stdio (the default).
    Serve,
    /// List running Blender instances.
    Instances,
    /// Install the Blender extension that hosts the bridge and enable it.
    Install {
        /// Only write the extension zip to this path instead of installing it.
        #[arg(long)]
        zip: Option<PathBuf>,
    },
    /// Remove the Blender extension.
    Uninstall,
    /// Check Blender, the extension, the bridge and running instances.
    Doctor,
    /// Start an interactive Blender with the bridge loaded, without installing anything.
    Launch {
        /// A .blend file to open.
        file: Option<String>,
    },
    /// Send one raw operation as JSON and print the reply (for debugging).
    Call {
        /// For example: '{"Exec":{"code":"1+1"}}' or '"Ping"'
        op: String,
        /// Launch a headless Blender if none is running.
        #[arg(long)]
        launch: bool,
        /// Write returned images here, composed as the MCP tool would.
        #[arg(long)]
        save: Option<PathBuf>,
    },
}

/// An empty BMCP_EXEC is an unset one.
fn exec_policy(value: &str) -> Result<ExecPolicy, String> {
    if value.trim().is_empty() {
        Ok(ExecPolicy::Guarded)
    } else {
        value.parse()
    }
}

fn nonblank(value: &Option<String>) -> Option<String> {
    value.clone().filter(|v| !v.trim().is_empty())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // MCP client configs often set a variable to "" to mean unset.
    let blender = cli
        .opts
        .blender
        .clone()
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    let remote = match (nonblank(&cli.opts.connect), cli.opts.token.clone()) {
        (Some(addr), Some(token)) if !token.is_empty() => Some(Remote { addr, token }),
        (Some(_), _) => anyhow::bail!(
            "--connect needs --token (or BMCP_TOKEN): the token field of the remote bridge's instance file"
        ),
        (None, _) => None,
    };
    let cfg = Config {
        policy: cli.opts.exec,
        read_only: cli.opts.read_only,
        blender: blender.clone(),
        pid: cli.opts.pid,
        factory_startup: cli.opts.factory_startup,
        remote,
        tcp_listen: cli.opts.tcp_listen.clone().filter(|a| !a.trim().is_empty()),
        asset_keys: assets::AssetKeys {
            sketchfab: nonblank(&cli.opts.sketchfab_token),
            polypizza: nonblank(&cli.opts.polypizza_key),
        },
    };
    let sessions = Arc::new(Sessions::new(cfg));
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            let service = tools::BlenderServer::new(sessions)
                .serve(order::stamped(rmcp::transport::stdio()))
                .await?;
            service.waiting().await?;
        }
        Command::Install { zip } => setup::install(blender.as_deref(), zip)?,
        Command::Uninstall => setup::uninstall(blender.as_deref())?,
        Command::Doctor => setup::doctor(blender.as_deref(), cli.opts.exec).await?,
        Command::Launch { file } => {
            let client = sessions.launch(false, file.as_deref(), false).await?;
            println!(
                "Blender {} is running (pid {}){}.",
                client.ack.blender_version,
                client.info.pid,
                client
                    .info
                    .tcp
                    .as_deref()
                    .map(|a| format!(", also on tcp {a}"))
                    .unwrap_or_default()
            );
        }
        Command::Instances => {
            let found = sessions::discover();
            if found.is_empty() {
                println!("No Blender instance is running.");
            }
            for i in found {
                println!(
                    "pid {} | Blender {} | {} | pipe {}{}",
                    i.pid,
                    i.blender_version,
                    if i.headless {
                        "headless"
                    } else {
                        "interactive"
                    },
                    i.pipe,
                    i.tcp
                        .as_deref()
                        .map(|a| format!(" | tcp {a}"))
                        .unwrap_or_default()
                );
            }
        }
        Command::Call { op, launch, save } => {
            let op: Op = serde_json::from_str(&op).context("parsing the operation JSON")?;
            let client = match sessions.client().await {
                Ok(c) => c,
                Err(_) if launch => sessions.launch(true, None, false).await?,
                Err(e) => return Err(e),
            };
            let started = std::time::Instant::now();
            match client.call(op, None).await {
                Ok(reply) => {
                    println!("{}", reply.text);
                    for b in &reply.blobs {
                        println!("[blob {} {} {} bytes]", b.name, b.mime, b.bytes.len());
                    }
                    if let (Some(path), false) = (save, reply.blobs.is_empty()) {
                        let tiles: Vec<(String, Vec<u8>)> =
                            reply.blobs.into_iter().map(|b| (b.name, b.bytes)).collect();
                        let jpeg = if tiles.len() == 1 {
                            images::preview(&tiles[0].1, 2048)?
                        } else {
                            images::contact_sheet(&tiles, 2048)?
                        };
                        std::fs::write(&path, &jpeg)?;
                        println!("[saved {} bytes to {}]", jpeg.len(), path.display());
                    }
                }
                Err(client::CallError::Failed(f)) => anyhow::bail!("{:?}: {}", f.kind, f.message),
                Err(client::CallError::Transport(m)) => anyhow::bail!("{m}"),
            }
            eprintln!("({:.1} ms)", started.elapsed().as_secs_f64() * 1000.0);
        }
    }
    Ok(())
}
