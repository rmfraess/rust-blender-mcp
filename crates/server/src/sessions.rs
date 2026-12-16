//! Finds, launches and tracks Blender instances.

use crate::client::{CallError, Client};
use anyhow::{Context, anyhow, bail};
use bmcp_proto::{ExecPolicy, InstanceFile, Op, TCP_LISTEN_ENV, app_dir, instances_dir};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

#[derive(Clone, Debug)]
pub struct Config {
    pub policy: ExecPolicy,
    pub read_only: bool,
    pub blender: Option<PathBuf>,
    pub pid: Option<u32>,
    pub factory_startup: bool,
    /// Talk to this bridge over TCP instead of discovering local instances.
    pub remote: Option<Remote>,
    /// Make launched instances also listen on TCP at this address.
    pub tcp_listen: Option<String>,
    /// Credentials of the asset libraries that need them.
    pub asset_keys: crate::assets::AssetKeys,
}

/// A bridge reached over TCP.
#[derive(Clone)]
pub struct Remote {
    pub addr: String,
    pub token: String,
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Remote")
            .field("addr", &self.addr)
            .field("token", &"<redacted>")
            .finish()
    }
}

pub struct Sessions {
    pub cfg: Config,
    active: Mutex<Option<Arc<Client>>>,
    lifecycle: Mutex<()>,
    children: std::sync::Mutex<Vec<tokio::process::Child>>,
    /// Open connections by pid. A headless instance exits 2 s after its last
    /// connection drops, so each one is held here while another is active.
    kept: Mutex<HashMap<u32, Arc<Client>>>,
}

tokio::task_local! {
    static ROUTE: Option<u32>;
}

/// Runs one tool call for the instance it names, instead of the active one.
pub async fn routed<F: Future>(pid: Option<u32>, call: F) -> F::Output {
    ROUTE.scope(pid, call).await
}

/// The instance the current tool call names, if it names one.
pub fn routed_pid() -> Option<u32> {
    ROUTE.try_with(|pid| *pid).ok().flatten()
}

pub const BRIDGE_MODULE: &str = "bmcp_bridge";

/// Every instance file currently on disk, newest first, interactive before headless.
pub fn discover() -> Vec<InstanceFile> {
    let mut found: Vec<InstanceFile> = std::fs::read_dir(instances_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read(e.path()).ok())
        .filter_map(|b| serde_json::from_slice(&b).ok())
        .collect();
    found.sort_by_key(|i: &InstanceFile| (i.headless, std::cmp::Reverse(i.started_unix)));
    found
}

/// Whether `next` may replace the active instance `lost` without being asked:
/// the same process again, or the user's window closed and opened again.
fn takes_over(lost: &InstanceFile, next: &InstanceFile) -> bool {
    next.pid == lost.pid
        || (!lost.headless && !next.headless && next.started_unix > lost.started_unix)
}

fn forget(info: &InstanceFile) {
    let _ = std::fs::remove_file(instances_dir().join(format!("{}.json", info.pid)));
}

#[cfg(target_os = "macos")]
fn macos_bundle_version(bundle: &Path) -> Option<Vec<u32>> {
    // plutil reads both binary and XML property lists without launching Blender.
    let result = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleShortVersionString", "raw", "-o", "-"])
        .arg(bundle.join("Contents/Info.plist"))
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    std::str::from_utf8(&result.stdout)
        .ok()?
        .trim()
        .split('.')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()
}

fn bundled_blenders(root: &Path, executable: &str) -> Vec<(Vec<u32>, PathBuf)> {
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let bundle = entry.path();
            let exe = bundle.join(executable);
            if !name.to_lowercase().starts_with("blender") || !exe.is_file() {
                return None;
            }
            #[cfg(target_os = "macos")]
            if let Some(version) = macos_bundle_version(&bundle) {
                return Some((version, exe));
            }
            let version = name
                .split(|c: char| !c.is_ascii_digit())
                .filter_map(|p| p.parse().ok())
                .collect();
            Some((version, exe))
        })
        .collect()
}

/// Locates the Blender executable: explicit path, BLENDER_PATH, the newest
/// install in the standard location, then PATH.
pub fn find_blender(explicit: Option<&Path>) -> anyhow::Result<PathBuf> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        bail!("Blender not found at {}", p.display());
    }
    let candidates = if cfg!(windows) {
        ["ProgramFiles", "ProgramW6432"]
            .into_iter()
            .filter_map(std::env::var_os)
            .flat_map(|dir| {
                bundled_blenders(
                    &PathBuf::from(dir).join("Blender Foundation"),
                    "blender.exe",
                )
            })
            .collect()
    } else if cfg!(target_os = "macos") {
        bundled_blenders(Path::new("/Applications"), "Contents/MacOS/Blender")
    } else {
        bundled_blenders(Path::new("/opt"), "blender")
    };
    if let Some((_, exe)) = candidates.into_iter().max() {
        return Ok(exe);
    }
    let name = if cfg!(windows) {
        "blender.exe"
    } else {
        "blender"
    };
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|d| d.join(name))
                .find(|p| p.is_file())
        })
        .ok_or_else(|| anyhow!("Blender not found. Pass --blender or set BLENDER_PATH."))
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn ranks_macos_blender_bundles_by_their_installed_versions() {
    let root = std::env::temp_dir().join(format!("bmcp_blender_discovery_{}", std::process::id()));
    let executable = "Contents/MacOS/Blender";
    for (name, version) in [
        ("Blender.app", "5.3.0"),
        ("Blender 5.2.5.app", "5.2.5"),
        ("Blender 9.0.0.app", "5.2.0"),
    ] {
        let bundle = root.join(name);
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::write(bundle.join(executable), []).unwrap();
        std::fs::write(
            bundle.join("Contents/Info.plist"),
            format!(
                r#"<plist version="1.0"><dict><key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>"#
            ),
        )
        .unwrap();
    }
    let selected = bundled_blenders(&root, executable).into_iter().max();
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(
        selected,
        Some((vec![5, 3, 0], root.join("Blender.app").join(executable)))
    );
}

/// Name of this platform in release assets and in the extension manifest.
pub fn platform() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "windows-x64",
        ("windows", _) => "windows-arm64",
        ("macos", "aarch64") => "macos-arm64",
        ("macos", _) => "macos-x64",
        (_, "aarch64") => "linux-arm64",
        _ => "linux-x64",
    }
}

/// SHA-256 of the released bridge libraries, in `sha256sum` format under a
/// `# <version>` line. `npm/pin-bridge.mjs` fills it in before the crate is
/// published.
const BRIDGE_PINS: &str = include_str!("bridge.sha256");

fn pinned_sha256<'a>(pins: &'a str, version: &str, asset: &str) -> Option<&'a str> {
    let mut lines = pins.lines();
    if lines.next()?.strip_prefix("# ")? != version {
        return None;
    }
    lines.find_map(|line| {
        let (hash, name) = line.split_once(' ')?;
        (name.trim_start_matches([' ', '*']) == asset).then_some(hash)
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Path of the bridge library: next to this executable when it ships with
/// it, otherwise the one of this version from the GitHub release, fetched
/// once (a `cargo install` builds the server only) and loaded only if it
/// matches the checksum pinned in this build.
pub fn bridge_library() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("executable has no parent directory")?;
    let names: &[&str] = if cfg!(windows) {
        &["bmcp_bridge.dll", "bmcp_bridge.pyd"]
    } else if cfg!(target_os = "macos") {
        &["libbmcp_bridge.dylib", "bmcp_bridge.so"]
    } else {
        &["libbmcp_bridge.so", "bmcp_bridge.so"]
    };
    if let Some(found) = names.iter().map(|n| dir.join(n)).find(|p| p.is_file()) {
        return Ok(found);
    }
    let version = env!("CARGO_PKG_VERSION");
    let ext = if cfg!(windows) { "pyd" } else { "so" };
    let asset = format!("bmcp_bridge-{}.{ext}", platform());
    let pin = pinned_sha256(BRIDGE_PINS, version, &asset).with_context(|| {
        format!(
            "no bridge library next to {}, and this build has no checksum for {asset}, so it \
             will not download one. Build it from the source of this version with \
             `cargo build --release -p bmcp-bridge` and copy target/release/{} next to the server",
            exe.display(),
            names[0]
        )
    })?;
    let cached = app_dir()
        .join("download")
        .join(version)
        .join(module_file_name());
    if std::fs::read(&cached).is_ok_and(|bytes| sha256_hex(&bytes) == pin) {
        return Ok(cached);
    }
    let url = format!(
        "{}/releases/download/v{version}/{asset}",
        env!("CARGO_PKG_REPOSITORY")
    );
    eprintln!("Fetching the Blender bridge: {url}");
    let fetch = || -> anyhow::Result<()> {
        let mut bytes = Vec::new();
        ureq::get(&url)
            .call()?
            .body_mut()
            .as_reader()
            .read_to_end(&mut bytes)?;
        let got = sha256_hex(&bytes);
        anyhow::ensure!(
            got == pin,
            "the download has SHA-256 {got}, the release has {pin}: refusing to load it"
        );
        std::fs::create_dir_all(cached.parent().context("parent")?)?;
        let part = cached.with_extension(format!("{}.part", std::process::id()));
        std::fs::write(&part, &bytes)?;
        std::fs::rename(&part, &cached)?;
        Ok(())
    };
    fetch().with_context(|| {
        format!(
            "no bridge library next to {} and {url} could not be used",
            exe.display()
        )
    })?;
    Ok(cached)
}

pub fn module_file_name() -> &'static str {
    if cfg!(windows) {
        "bmcp_bridge.pyd"
    } else {
        "bmcp_bridge.so"
    }
}

/// Copies `src` to `dst` through a temporary name, so that servers starting at
/// the same time never see, or load, a half-written file.
fn publish_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    static COPIES: AtomicU64 = AtomicU64::new(0);
    let part = dst.with_extension(format!(
        "{}-{}.part",
        std::process::id(),
        COPIES.fetch_add(1, Ordering::Relaxed)
    ));
    let copied = std::fs::copy(src, &part).and_then(|_| std::fs::rename(&part, dst));
    if copied.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    // Losing the race is success: the winner's file is complete.
    match copied {
        Err(_) if dst.is_file() => Ok(()),
        other => other,
    }
}

/// Copies the bridge into a private directory Blender can import it from.
/// Windows locks a loaded module, so a changed build gets a fresh directory.
pub(crate) fn runtime_bridge_dir() -> anyhow::Result<PathBuf> {
    let src = bridge_library()?;
    let meta = std::fs::metadata(&src)?;
    let stamp = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let dir = app_dir().join("bridge").join(format!(
        "{}-{}-{}",
        env!("CARGO_PKG_VERSION"),
        meta.len(),
        stamp.unwrap_or(0)
    ));
    let dst = dir.join(module_file_name());
    if !dst.is_file() {
        std::fs::create_dir_all(&dir)?;
        publish_copy(&src, &dst).with_context(|| format!("copying bridge to {}", dst.display()))?;
    }
    Ok(dir)
}

impl Drop for Sessions {
    /// The headless instances this server started die with it: take their
    /// entries out of the instance list too.
    fn drop(&mut self) {
        if let Ok(children) = self.children.lock() {
            for pid in children.iter().filter_map(|c| c.id()) {
                let _ = std::fs::remove_file(instances_dir().join(format!("{pid}.json")));
            }
        }
    }
}

impl Sessions {
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            active: Mutex::new(None),
            lifecycle: Mutex::new(()),
            children: Default::default(),
            kept: Default::default(),
        }
    }

    /// The one connection to a local instance, made on first use. Every path
    /// takes it from here, and the lock is held across the connect, so an
    /// instance never has two and its calls arrive in the order they were made.
    async fn held(&self, info: InstanceFile) -> anyhow::Result<Arc<Client>> {
        let mut kept = self.kept.lock().await;
        kept.retain(|_, c| !c.is_closed());
        if let Some(client) = kept.get(&info.pid) {
            return Ok(client.clone());
        }
        let pid = info.pid;
        // Bounded: the other instances wait on this lock meanwhile.
        let client = tokio::time::timeout(Duration::from_secs(10), self.connect(info))
            .await
            .with_context(|| {
                format!("Blender pid {pid} did not accept a connection within 10 s")
            })??;
        kept.insert(pid, client.clone());
        Ok(client)
    }

    /// The connection to one instance, leaving the active one as it is.
    async fn instance(&self, pid: u32) -> anyhow::Result<Arc<Client>> {
        self.check_pid(pid)?;
        self.check_local("address an instance by pid")?;
        let known = self.kept.lock().await.get(&pid).cloned();
        if let Some(client) = known.filter(|c| !c.is_closed()) {
            return Ok(client);
        }
        let info = discover()
            .into_iter()
            .find(|i| i.pid == pid)
            .ok_or_else(|| anyhow!("no instance with pid {pid}"))?;
        self.held(info).await
    }

    async fn connect(&self, info: InstanceFile) -> anyhow::Result<Arc<Client>> {
        Client::connect(info, self.cfg.policy, self.cfg.read_only).await
    }

    /// Refuses lifecycle actions that only make sense for local instances.
    fn check_local(&self, what: &str) -> anyhow::Result<()> {
        if let Some(r) = &self.cfg.remote {
            bail!(
                "This server is connected to the remote Blender bridge at {} and cannot {what}. Remove --connect to manage local instances.",
                r.addr
            );
        }
        Ok(())
    }

    async fn connect_remote(&self, r: &Remote) -> anyhow::Result<Arc<Client>> {
        let client = Client::connect_tcp(&r.addr, &r.token, self.cfg.policy, self.cfg.read_only)
            .await
            .map_err(|e| anyhow!("no reachable Blender bridge at {} ({e:#}).", r.addr))?;
        if let Some(pid) = self.cfg.pid
            && pid != client.info.pid
        {
            bail!(
                "The Blender at {} has pid {}, not the pinned {pid}.",
                r.addr,
                client.info.pid
            );
        }
        Ok(client)
    }

    /// The connection tools should use, connecting on demand.
    pub async fn client(&self) -> anyhow::Result<Arc<Client>> {
        if let Some(pid) = routed_pid() {
            return self.instance(pid).await;
        }
        let mut active = self.active.lock().await;
        if let Some(c) = active.as_ref().filter(|c| !c.is_closed()) {
            return Ok(c.clone());
        }
        // A closed client stays here until another instance is chosen: it
        // remembers which Blender the calls so far were meant for.
        let lost = active.as_ref().map(|c| c.info.clone());
        if let Some(r) = &self.cfg.remote {
            let client = self.connect_remote(r).await?;
            *active = Some(client.clone());
            return Ok(client);
        }
        let mut last_err = None;
        for info in discover() {
            if self.cfg.pid.is_some_and(|p| p != info.pid)
                || lost.as_ref().is_some_and(|l| !takes_over(l, &info))
            {
                continue;
            }
            match self.held(info.clone()).await {
                Ok(c) => {
                    *active = Some(c.clone());
                    return Ok(c);
                }
                Err(e) => {
                    // A leftover file from a Blender that is gone.
                    let gone = e.downcast_ref::<std::io::Error>().is_some_and(|io| {
                        matches!(
                            io.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        )
                    });
                    if gone {
                        forget(&info);
                    }
                    last_err = Some(e);
                }
            }
        }
        if let Some(lost) = lost {
            bail!(
                "Blender pid {}, the active instance, is gone. Calls do not move to another \
                 Blender on their own: choose one with session action=use (action=list shows \
                 them) or start one with action=launch.",
                lost.pid
            );
        }
        match last_err {
            Some(e) => Err(anyhow!("no reachable Blender instance ({e:#}).")),
            None => match self.cfg.pid {
                Some(pid) => Err(anyhow!("no Blender instance found for pid {pid}.")),
                None => Err(anyhow!("no Blender instance found.")),
            },
        }
    }

    pub async fn active_pid(&self) -> Option<u32> {
        self.active
            .lock()
            .await
            .as_ref()
            .filter(|c| !c.is_closed())
            .map(|c| c.info.pid)
    }

    pub async fn select(&self, pid: u32) -> anyhow::Result<Arc<Client>> {
        self.check_pid(pid)?;
        if self.cfg.remote.is_some() {
            let client = self.client().await?;
            if client.info.pid != pid {
                self.check_local("switch to another instance")?;
            }
            return Ok(client);
        }
        let mut active = self.active.lock().await;
        if let Some(client) = active
            .as_ref()
            .filter(|c| c.info.pid == pid && !c.is_closed())
        {
            return Ok(client.clone());
        }
        let client = self.instance(pid).await?;
        *active = Some(client.clone());
        Ok(client)
    }

    fn check_pid(&self, pid: u32) -> anyhow::Result<()> {
        if let Some(pinned) = self.cfg.pid
            && pinned != pid
        {
            bail!("This server is pinned to Blender pid {pinned}.");
        }
        Ok(())
    }

    pub async fn close(&self, pid: Option<u32>) -> anyhow::Result<u32> {
        self.check_local("close it")?;
        let _lifecycle = self.lifecycle.lock().await;
        let pid = match (pid, routed_pid()) {
            // Never guessed: the wrong one would lose another agent's scene.
            (Some(pid), Some(named)) if pid != named => {
                bail!("pid {pid} is not the instance this call names ({named}).")
            }
            (Some(pid), _) | (None, Some(pid)) => pid,
            (None, None) => self
                .active_pid()
                .await
                .context("No active Blender to close.")?,
        };
        self.check_pid(pid)?;
        if !self
            .children
            .lock()
            .unwrap()
            .iter()
            .any(|child| child.id() == Some(pid))
        {
            bail!(
                "This server can only close headless Blender instances it launched (pid {pid} is not one)."
            );
        }
        let client = match self.active.lock().await.as_ref() {
            Some(c) if c.info.pid == pid && !c.is_closed() => c.clone(),
            _ => self
                .instance(pid)
                .await
                .context("Blender is no longer available.")?,
        };
        match client.call(Op::Shutdown, None).await {
            Ok(_) => {}
            Err(CallError::Failed(failure)) => bail!("{}", failure.message),
            Err(CallError::Transport(message)) => bail!("{message}"),
        }
        let mut child = {
            let mut children = self.children.lock().unwrap();
            let index = children.iter().position(|c| c.id() == Some(pid)).unwrap();
            children.swap_remove(index)
        };
        let mut active = self.active.lock().await;
        if active.as_ref().is_some_and(|c| c.info.pid == pid) {
            *active = None;
        }
        drop(active);
        self.kept.lock().await.remove(&pid);
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .context("Blender accepted shutdown but took too long to exit.")??;
        forget(&client.info);
        Ok(pid)
    }

    /// Starts Blender with the bridge loaded and makes it the active instance.
    pub async fn launch(
        &self,
        headless: bool,
        file: Option<&str>,
        factory_startup: bool,
    ) -> anyhow::Result<Arc<Client>> {
        self.check_local("launch a local instance")?;
        let _lifecycle = self.lifecycle.lock().await;
        if let Some(pid) = self.cfg.pid {
            bail!(
                "This server is pinned to Blender pid {pid}. Remove --pid to launch a new instance."
            );
        }
        if let Some(f) = file
            && !Path::new(f).is_file()
        {
            bail!("file not found: {f}");
        }
        let blender = find_blender(self.cfg.blender.as_deref())?;
        let dir = tokio::task::spawn_blocking(runtime_bridge_dir).await??;
        let dir_literal = serde_json::to_string(&dir.to_string_lossy())?;
        let expr = if headless {
            // The extension does not serve in background mode: inject a bridge
            // and block on it.
            format!(
                "import sys; [m.stop() for n, m in list(sys.modules.items()) if n.endswith('.{BRIDGE_MODULE}') and hasattr(m, 'stop')]; sys.__dict__.pop('_bmcp_bridge_pipe', None); sys.path.insert(0, {dir_literal}); import {BRIDGE_MODULE}; {BRIDGE_MODULE}.serve_forever()"
            )
        } else {
            // With the extension installed its bridge is already serving, and
            // replacing it would cut the connection made to it: inject one
            // only when there is none.
            format!(
                "import sys; any(n.endswith('.{BRIDGE_MODULE}') for n in sys.modules) or (sys.path.insert(0, {dir_literal}), __import__('{BRIDGE_MODULE}').start())"
            )
        };
        let mut cmd = tokio::process::Command::new(&blender);
        for var in crate::assets::KEY_VARS {
            cmd.env_remove(var);
        }
        if headless {
            cmd.arg("--background");
        }
        if factory_startup || self.cfg.factory_startup {
            cmd.arg("--factory-startup");
        }
        if let Some(f) = file {
            cmd.arg(f);
        }
        cmd.args(["--python-exit-code", "1", "--python-expr"])
            .arg(expr);
        if let Some(addr) = &self.cfg.tcp_listen {
            cmd.env(TCP_LISTEN_ENV, addr);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Headless instances belong to this server; interactive ones to the user.
        cmd.kill_on_drop(headless);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("starting {}", blender.display()))?;
        let pid = child.id().context("Blender exited immediately")?;
        let deadline = Instant::now() + Duration::from_secs(90);
        let info = loop {
            if let Some(info) = discover().into_iter().find(|i| i.pid == pid) {
                break info;
            }
            if let Some(status) = child.try_wait()? {
                bail!("Blender exited during startup ({status})");
            }
            if Instant::now() > deadline {
                bail!("Blender did not start the bridge within 90 s");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let client = self.held(info).await?;
        // Headless instances are this server's to clean up; an interactive
        // one is the user's and outlives it.
        if headless {
            let mut children = self.children.lock().unwrap();
            children.retain_mut(|c| !matches!(c.try_wait(), Ok(Some(_))));
            children.push(child);
        }
        *self.active.lock().await = Some(client.clone());
        Ok(client)
    }
}

#[cfg(test)]
#[test]
fn reads_the_pinned_checksum_of_this_version_only() {
    let pins = "# 1.2.3\nabc  bmcp_bridge-linux-x64.so\ndef *bmcp_bridge-windows-x64.pyd\n";
    let find = |version, asset| pinned_sha256(pins, version, asset);
    assert_eq!(find("1.2.3", "bmcp_bridge-linux-x64.so"), Some("abc"));
    assert_eq!(find("1.2.3", "bmcp_bridge-windows-x64.pyd"), Some("def"));
    assert_eq!(find("1.2.3", "bmcp_bridge-macos-x64.so"), None);
    assert_eq!(find("1.2.4", "bmcp_bridge-linux-x64.so"), None);
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[cfg(test)]
#[test]
fn concurrent_bridge_copies_all_succeed_and_leave_one_file() {
    let dir = std::env::temp_dir().join(format!("bmcp_publish_copy_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (src, dst) = (dir.join("src.bin"), dir.join("bridge.so"));
    let bytes = vec![7u8; 4 << 20];
    std::fs::write(&src, &bytes).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| publish_copy(&src, &dst).unwrap());
        }
    });
    assert_eq!(std::fs::read(&dst).unwrap(), bytes);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    std::fs::remove_dir_all(&dir).unwrap();
}
