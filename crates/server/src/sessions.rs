//! Finds, launches and tracks Blender instances.

use crate::client::{CallError, Client};
use anyhow::{Context, anyhow, bail};
use bmcp_proto::{ExecPolicy, InstanceFile, Op, TCP_LISTEN_ENV, app_dir, instances_dir};
use interprocess::ConnectWaitMode;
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
/// Records that cannot be read are skipped here; `discover_in` reports them.
pub fn discover() -> Vec<InstanceFile> {
    discover_in(&instances_dir()).found
}

/// A discovery record, or the instances folder, that could not be read. It
/// names the file only: what the file holds is never repeated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable {
    /// The file name; None for the instances folder itself.
    pub file: Option<String>,
    pub reason: String,
}

/// What reading an instances folder found.
#[derive(Debug, Default)]
pub struct Discovery {
    /// The records that could be read, in `discover` order.
    pub found: Vec<InstanceFile>,
    pub unreadable: Vec<Unreadable>,
}

/// Reads every instance file in `dir`. A folder that does not exist holds no
/// instances; one that cannot be listed is reported, not taken as empty.
pub fn discover_in(dir: &Path) -> Discovery {
    let mut out = Discovery::default();
    let folder = |reason: String| Unreadable { file: None, reason };
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            out.unreadable.push(folder(format!(
                "the instances folder could not be listed ({e})"
            )));
            return out;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                out.unreadable.push(folder(format!(
                    "an entry of the instances folder could not be read ({e})"
                )));
                continue;
            }
        };
        match read_record(&entry) {
            Ok(info) => out.found.push(info),
            Err(reason) => out.unreadable.push(Unreadable {
                file: Some(entry.file_name().to_string_lossy().into_owned()),
                reason,
            }),
        }
    }
    out.found
        .sort_by_key(|i: &InstanceFile| (i.headless, std::cmp::Reverse(i.started_unix)));
    out.unreadable.sort_by(|a, b| a.file.cmp(&b.file));
    out
}

/// Reads one instance file. Only regular files (or links to them) are
/// opened, so a pipe or device placed in the folder cannot block discovery.
/// Errors describe the failure, never the bytes read.
fn read_record(entry: &std::fs::DirEntry) -> Result<InstanceFile, String> {
    let path = entry.path();
    let kind = entry
        .file_type()
        .map_err(|e| format!("could not be inspected ({e})"))?;
    let regular = if kind.is_symlink() {
        std::fs::metadata(&path)
            .map_err(|e| format!("could not be followed ({e})"))?
            .is_file()
    } else {
        kind.is_file()
    };
    if !regular {
        return Err("is not a regular file".into());
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("could not be read ({e})"))?;
    serde_json::from_slice(&bytes).map_err(|e| {
        format!(
            "is not a valid instance record ({:?} error at line {}, column {})",
            e.classify(),
            e.line(),
            e.column()
        )
    })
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

/// What a look at an instance file found. Looking sends nothing to Blender,
/// deletes no file and ends no process. It tells whether the socket the file
/// names is reachable; it does not prove which process serves it, nor that
/// the process that wrote the file has exited.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Liveness {
    /// Its bridge socket accepted a connection.
    Live,
    /// Nothing listens on its bridge socket: the Blender that wrote the file
    /// exited, or stopped its bridge, without removing it.
    Stale(String),
    /// Could not be checked, so it is neither used nor called stale.
    Inaccessible(String),
}

impl Liveness {
    pub fn status(&self) -> &'static str {
        match self {
            Liveness::Live => "live",
            Liveness::Stale(_) => "stale",
            Liveness::Inaccessible(_) => "inaccessible",
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Liveness::Live => None,
            Liveness::Stale(why) | Liveness::Inaccessible(why) => Some(why),
        }
    }
}

/// The whole time a probe, or a survey of every record, may take, retries
/// included.
const PROBE_WAIT: Duration = Duration::from_millis(500);

/// The pause between two attempts on a busy socket.
const PROBE_RETRY: Duration = Duration::from_millis(20);

/// Whether `pipe` has the form the bridge gives its socket, `bmcp-<pid>-<hex>`.
/// The random part makes the name unique to one bridge start, so a pid the
/// system gave to another process since cannot make an old file look live.
fn is_bridge_pipe(pipe: &str, pid: u32) -> bool {
    pipe.strip_prefix(&format!("bmcp-{pid}-"))
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Sorts a failed connection to a bridge socket.
fn classify_connect_error(e: &std::io::Error) -> Liveness {
    match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            Liveness::Stale(format!("nothing listens on its bridge socket ({e})"))
        }
        std::io::ErrorKind::PermissionDenied => {
            Liveness::Inaccessible(format!("its bridge socket refused access ({e})"))
        }
        _ => Liveness::Inaccessible(format!("its bridge socket could not be checked ({e})")),
    }
}

/// One connection attempt that returns `TimedOut` for a busy socket.
#[cfg(windows)]
async fn connect_once(pipe: String, _wait: Duration) -> std::io::Result<()> {
    use interprocess::os::windows::named_pipe::{pipe_mode, tokio::DuplexPipeStream};
    // The path `socket_name` makes of a namespaced name. The local-socket
    // connect ignores its wait mode on Windows and would wait for a busy pipe
    // on a blocking thread that outlives the probe; a zero wait never starts it.
    DuplexPipeStream::<pipe_mode::Bytes>::connect_by_path_with_wait_mode(
        format!(r"\\.\pipe\{pipe}").as_str(),
        ConnectWaitMode::Timeout(Duration::ZERO),
    )
    .await
    .map(drop)
}

/// One connection attempt, waiting at most `wait`; `TimedOut` if busy.
#[cfg(not(windows))]
async fn connect_once(pipe: String, wait: Duration) -> std::io::Result<()> {
    use interprocess::local_socket::{ConnectOptions, tokio::Stream};
    let Stream::UdSocket(stream) = ConnectOptions::new()
        .name(bmcp_proto::socket_name(&pipe)?)
        .wait_mode(ConnectWaitMode::Timeout(wait))
        .connect_tokio()
        .await?;
    // Linux refuses a nonblocking connect to a full accept queue with EAGAIN.
    // interprocess takes that as in progress and waits until the socket is
    // writable, which an unconnected one is at once: only a peer proves the
    // connection. Other systems return an error for a full queue.
    if cfg!(any(target_os = "linux", target_os = "android")) && stream.inner().peer_addr().is_err()
    {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

/// Checks whether the bridge an instance file names still listens. It
/// connects to the bridge socket and drops the connection before the
/// handshake. The bridge counts a client only after the handshake, so a
/// headless instance's idle exit is neither started nor reset by it. Nothing
/// is sent, the file stays and no process is ended.
pub async fn probe(info: &InstanceFile) -> Liveness {
    probe_by(info, Instant::now() + PROBE_WAIT).await
}

/// `probe`, finished by `deadline` whatever the retries.
pub async fn probe_by(info: &InstanceFile, deadline: Instant) -> Liveness {
    probe_with(info, deadline, connect_once).await
}

async fn probe_with<F, Fut>(info: &InstanceFile, deadline: Instant, connect: F) -> Liveness
where
    F: Fn(String, Duration) -> Fut,
    Fut: Future<Output = std::io::Result<()>>,
{
    if !is_bridge_pipe(&info.pipe, info.pid) {
        // The name stays out of the reason: it could be a misplaced token.
        return Liveness::Inaccessible(format!(
            "its socket name is not a bridge socket of pid {}",
            info.pid
        ));
    }
    let mut busy = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return match busy {
                // Busy until the end: it exists, but could not be checked.
                Some(e) => classify_connect_error(&e),
                None => Liveness::Inaccessible(
                    "its bridge socket did not answer before the probe deadline".into(),
                ),
            };
        }
        match tokio::time::timeout(left, connect(info.pipe.clone(), left)).await {
            Ok(Ok(())) => return Liveness::Live,
            // Busy: a live bridge opens its next pipe instance right away.
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::TimedOut => {
                busy = Some(e);
                let left = deadline.saturating_duration_since(Instant::now());
                tokio::time::sleep(left.min(PROBE_RETRY)).await;
            }
            Ok(Err(e)) => return classify_connect_error(&e),
            Err(_) => {
                return Liveness::Inaccessible(
                    "its bridge socket did not answer before the probe deadline".into(),
                );
            }
        }
    }
}

/// Probes every record at once against one deadline. The states keep the
/// order of `found`.
pub async fn probe_all(found: &[InstanceFile], deadline: Instant) -> Vec<Liveness> {
    let mut states = vec![Liveness::Inaccessible("its probe did not finish".into()); found.len()];
    let mut probes = tokio::task::JoinSet::new();
    for (index, info) in found.iter().cloned().enumerate() {
        probes.spawn(async move { (index, probe_by(&info, deadline).await) });
    }
    while let Some(done) = probes.join_next().await {
        if let Ok((index, state)) = done {
            states[index] = state;
        }
    }
    states
}

/// What `survey` found: every readable record with what its probe found, in
/// `discover` order, and what could not be read.
#[derive(Debug, Default)]
pub struct Survey {
    pub instances: Vec<(InstanceFile, Liveness)>,
    pub unreadable: Vec<Unreadable>,
}

/// Reads the instances folder and probes every record, within `PROBE_WAIT`
/// for all the probes together. Changes nothing on disk.
pub async fn survey() -> Survey {
    let Discovery { found, unreadable } = discover_in(&instances_dir());
    let states = probe_all(&found, Instant::now() + PROBE_WAIT).await;
    Survey {
        instances: found.into_iter().zip(states).collect(),
        unreadable,
    }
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
        let launched = self
            .children
            .lock()
            .unwrap()
            .iter()
            .any(|child| child.id() == Some(pid));
        if !launched {
            if let Some(info) = discover().into_iter().find(|i| i.pid == pid)
                && let Liveness::Stale(why) = probe(&info).await
            {
                bail!(
                    "Blender pid {pid} has no live bridge: its instance file is stale ({why}). \
                     Nothing was closed and the file was left in place."
                );
            }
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

#[cfg(test)]
mod liveness_tests {
    use super::*;
    use bmcp_proto::socket_name;
    use interprocess::local_socket::ListenerOptions;

    fn file(pid: u32, pipe: &str) -> InstanceFile {
        InstanceFile {
            pid,
            pipe: pipe.into(),
            token: String::new(),
            blender_version: "5.3.0".into(),
            bridge_version: "0".into(),
            headless: true,
            started_unix: 0,
            capabilities: Vec::new(),
            tcp: None,
        }
    }

    /// A socket name no other test or run uses.
    fn unique_pipe(pid: u32) -> String {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!(
            "bmcp-{pid}-{:x}{:x}{:x}",
            std::process::id(),
            nanos,
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// A fresh folder under the temporary directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(unique_pipe(std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Denies this account one right on `path` until dropped (Windows ACL).
    #[cfg(windows)]
    struct Denied(PathBuf, String);

    #[cfg(windows)]
    impl Denied {
        fn new(path: &Path, right: &str) -> Self {
            let out = std::process::Command::new("whoami")
                .args(["/user", "/fo", "csv", "/nh"])
                .output()
                .unwrap();
            let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let sid = line
                .rsplit(',')
                .next()
                .unwrap()
                .trim_matches('"')
                .to_string();
            assert!(sid.starts_with("S-1-"), "{line}");
            let who = format!("*{sid}");
            let status = std::process::Command::new("icacls")
                .arg(path)
                .args(["/deny", &format!("{who}:({right})")])
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
            Self(path.to_path_buf(), who)
        }
    }

    #[cfg(windows)]
    impl Drop for Denied {
        fn drop(&mut self) {
            let _ = std::process::Command::new("icacls")
                .arg(&self.0)
                .args(["/remove:d", &self.1])
                .stdout(Stdio::null())
                .status();
        }
    }

    fn record_bytes(pid: u32) -> Vec<u8> {
        serde_json::to_vec(&file(pid, &unique_pipe(pid))).unwrap()
    }

    #[test]
    fn reads_no_records_from_a_missing_folder() {
        let dir = TempDir::new();
        let found = discover_in(&dir.0.join("missing"));
        assert!(
            found.found.is_empty() && found.unreadable.is_empty(),
            "{found:?}"
        );
    }

    #[test]
    fn reports_records_it_cannot_use_without_their_contents() {
        let dir = TempDir::new();
        std::fs::write(dir.0.join("1.json"), record_bytes(1)).unwrap();
        // Valid JSON of the wrong shape: serde would quote the value.
        std::fs::write(
            dir.0.join("2.json"),
            br#"{"pid": "SECRET-VALUE", "pipe": "SECRET-VALUE", "token": "SECRET-VALUE"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.0.join("3.json"),
            br#"{"pid": 3, "token": "SECRET-VALUE"#,
        )
        .unwrap();
        std::fs::write(dir.0.join("4.json"), b"").unwrap();
        std::fs::create_dir(dir.0.join("5.json")).unwrap();
        let found = discover_in(&dir.0);
        assert_eq!(found.found.len(), 1, "{found:?}");
        assert_eq!(found.found[0].pid, 1);
        let files: Vec<_> = found.unreadable.iter().map(|u| u.file.clone()).collect();
        let names = ["2.json", "3.json", "4.json", "5.json"].map(|n| Some(n.to_string()));
        assert_eq!(files, names);
        for u in &found.unreadable {
            assert!(!u.reason.contains("SECRET"), "{u:?}");
        }
        assert!(
            found.unreadable[0]
                .reason
                .contains("not a valid instance record")
        );
        assert!(found.unreadable[3].reason.contains("not a regular file"));
        // Reading changed nothing in the folder.
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 5);
    }

    #[test]
    fn reports_a_folder_it_cannot_list() {
        let dir = TempDir::new();
        let not_a_folder = dir.0.join("file");
        std::fs::write(&not_a_folder, b"x").unwrap();
        let found = discover_in(&not_a_folder);
        assert!(found.found.is_empty());
        assert_eq!(found.unreadable.len(), 1, "{found:?}");
        assert_eq!(found.unreadable[0].file, None);
        assert!(found.unreadable[0].reason.contains("could not be listed"));
    }

    #[cfg(windows)]
    #[test]
    fn reports_access_denied_on_a_record_and_on_the_folder() {
        let dir = TempDir::new();
        let record = dir.0.join("7.json");
        std::fs::write(&record, record_bytes(7)).unwrap();
        {
            let _denied = Denied::new(&record, "RD");
            let found = discover_in(&dir.0);
            assert!(found.found.is_empty(), "{found:?}");
            assert_eq!(found.unreadable.len(), 1, "{found:?}");
            assert_eq!(found.unreadable[0].file.as_deref(), Some("7.json"));
            assert!(
                found.unreadable[0].reason.contains("could not be read"),
                "{found:?}"
            );
        }
        {
            let _denied = Denied::new(&dir.0, "RD");
            // An elevated account may list the folder anyway.
            if std::fs::read_dir(&dir.0).is_ok() {
                eprintln!("skipped: this account lists folders it is denied");
                return;
            }
            let found = discover_in(&dir.0);
            assert!(found.found.is_empty(), "{found:?}");
            assert_eq!(found.unreadable.len(), 1, "{found:?}");
            assert_eq!(found.unreadable[0].file, None);
            assert!(
                found.unreadable[0].reason.contains("could not be listed"),
                "{found:?}"
            );
        }
        assert_eq!(discover_in(&dir.0).found.len(), 1);
    }

    #[test]
    fn sorts_connect_errors_into_stale_and_inaccessible() {
        use std::io::{Error, ErrorKind};
        for kind in [ErrorKind::NotFound, ErrorKind::ConnectionRefused] {
            let state = classify_connect_error(&Error::from(kind));
            assert_eq!(state.status(), "stale", "{kind:?}: {state:?}");
        }
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::TimedOut,
            ErrorKind::WouldBlock,
            ErrorKind::Other,
        ] {
            let state = classify_connect_error(&Error::from(kind));
            assert_eq!(state.status(), "inaccessible", "{kind:?}: {state:?}");
        }
        let denied = classify_connect_error(&Error::from(ErrorKind::PermissionDenied));
        assert!(
            denied.reason().unwrap().contains("refused access"),
            "{denied:?}"
        );
    }

    #[test]
    fn accepts_only_the_bridge_socket_name_of_the_same_pid() {
        assert!(is_bridge_pipe("bmcp-42-0a1b2c3d4e5f", 42));
        assert!(!is_bridge_pipe("bmcp-42-0a1b2c3d4e5f", 4));
        assert!(!is_bridge_pipe("bmcp-4-20a1b2c3d4e5f", 42));
        assert!(!is_bridge_pipe("bmcp-42-", 42));
        assert!(!is_bridge_pipe("bmcp-42-xyz", 42));
        assert!(!is_bridge_pipe("other-42-0a1b", 42));
        assert!(!is_bridge_pipe("", 42));
    }

    fn timed_out() -> std::io::Error {
        std::io::Error::from(std::io::ErrorKind::TimedOut)
    }

    /// How late a busy machine may finish a probe.
    const SLACK: Duration = Duration::from_millis(250);

    /// How early a coarse timer may end one: Windows timers tick every ~16 ms.
    const EARLY: Duration = Duration::from_millis(20);

    #[tokio::test]
    async fn keeps_one_deadline_across_retries() {
        let pid = std::process::id();
        let info = file(pid, &unique_pipe(pid));
        // Every attempt takes 420 ms and finds the socket busy: two full ones
        // would run past the deadline and its slack.
        let slow = |_: String, _: Duration| async {
            tokio::time::sleep(Duration::from_millis(420)).await;
            Err::<(), _>(timed_out())
        };
        let started = Instant::now();
        let state = probe_with(&info, started + PROBE_WAIT, slow).await;
        let took = started.elapsed();
        assert_eq!(state.status(), "inaccessible", "{state:?}");
        assert!(took + EARLY >= PROBE_WAIT, "gave up early: {took:?}");
        assert!(took < PROBE_WAIT + SLACK, "ran past the deadline: {took:?}");

        // An attempt that never returns is cut off at the same deadline.
        let started = Instant::now();
        let hang = |_: String, _: Duration| std::future::pending::<std::io::Result<()>>();
        let state = probe_with(&info, started + PROBE_WAIT, hang).await;
        assert!(
            started.elapsed() < PROBE_WAIT + SLACK,
            "{:?}",
            started.elapsed()
        );
        assert!(
            state.reason().unwrap().contains("did not answer"),
            "{state:?}"
        );

        // Each attempt may wait only for what is left.
        let waits = std::sync::Mutex::new(Vec::new());
        let record = |_: String, wait: Duration| {
            waits.lock().unwrap().push(wait);
            async { Err::<(), _>(timed_out()) }
        };
        let started = Instant::now();
        probe_with(&info, started + PROBE_WAIT, record).await;
        let waits = waits.into_inner().unwrap();
        assert!(waits.len() > 1, "{waits:?}");
        assert!(waits.windows(2).all(|w| w[1] < w[0]), "{waits:?}");
        assert!(waits[0] <= PROBE_WAIT, "{waits:?}");

        // A deadline already past makes no attempt.
        let calls = AtomicU64::new(0);
        let count = |_: String, _: Duration| {
            calls.fetch_add(1, Ordering::Relaxed);
            async { Ok(()) }
        };
        let state = probe_with(&info, Instant::now(), count).await;
        assert_eq!(state.status(), "inaccessible", "{state:?}");
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn retries_a_busy_socket_until_it_answers() {
        let pid = std::process::id();
        let info = file(pid, &unique_pipe(pid));
        let calls = AtomicU64::new(0);
        let busy_twice = |_: String, _: Duration| {
            let n = calls.fetch_add(1, Ordering::Relaxed);
            async move { if n < 2 { Err(timed_out()) } else { Ok(()) } }
        };
        let state = probe_with(&info, Instant::now() + PROBE_WAIT, busy_twice).await;
        assert_eq!(state, Liveness::Live);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn probes_a_listening_socket_as_live_and_leaves_it_listening() {
        let pid = std::process::id();
        let pipe = unique_pipe(pid);
        let listener = ListenerOptions::new()
            .name(socket_name(&pipe).unwrap())
            .create_tokio()
            .unwrap();
        // Like the bridge, accept every connection (a Windows pipe answers
        // busy while its only instance is taken).
        let accepting = tokio::spawn(async move {
            use interprocess::local_socket::traits::tokio::Listener as _;
            while let Ok(stream) = listener.accept().await {
                drop(stream);
            }
        });
        let info = file(pid, &pipe);
        assert_eq!(probe(&info).await, Liveness::Live);
        // The listener is still there: the same socket answers again.
        assert_eq!(probe(&info).await, Liveness::Live);
        accepting.abort();
    }

    #[tokio::test]
    async fn probes_a_socket_nobody_listens_on_as_stale() {
        // The pid of this live process: a live pid alone does not make it live.
        let pid = std::process::id();
        let state = probe(&file(pid, &unique_pipe(pid))).await;
        assert_eq!(state.status(), "stale", "{state:?}");
        // Once its listener is gone, a socket that answered is stale too.
        let pipe = unique_pipe(pid);
        let listener = ListenerOptions::new()
            .name(socket_name(&pipe).unwrap())
            .create_tokio()
            .unwrap();
        assert_eq!(probe(&file(pid, &pipe)).await, Liveness::Live);
        drop(listener);
        let state = probe(&file(pid, &pipe)).await;
        assert_eq!(state.status(), "stale", "{state:?}");
    }

    #[tokio::test]
    async fn does_not_trust_a_socket_name_of_another_form() {
        let pid = std::process::id();
        // Even a listening socket is not taken for this pid's bridge.
        let pipe = unique_pipe(pid + 1);
        let listener = ListenerOptions::new()
            .name(socket_name(&pipe).unwrap())
            .create_tokio()
            .unwrap();
        let state = probe(&file(pid, &pipe)).await;
        assert_eq!(state.status(), "inaccessible", "{state:?}");
        assert!(
            state.reason().unwrap().contains("not a bridge socket"),
            "{state:?}"
        );
        drop(listener);
        // The rejected value is not repeated: it could be a misplaced token.
        let state = probe(&file(pid, "SECRET-VALUE")).await;
        assert_eq!(state.status(), "inaccessible", "{state:?}");
        assert!(!state.reason().unwrap().contains("SECRET"), "{state:?}");
    }

    /// Linux refuses a nonblocking connect to a full accept queue and leaves
    /// the socket unconnected but writable. That is busy, not live, until the
    /// server accepts.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn probes_a_full_accept_queue_as_inaccessible() {
        use tokio::net::{UnixSocket, UnixStream};
        let pid = std::process::id();
        let pipe = unique_pipe(pid);
        // The abstract address `socket_name` gives, with the shortest queue.
        let path = format!("\0{pipe}");
        let socket = UnixSocket::new_stream().unwrap();
        socket.bind(&path).unwrap();
        let listener = socket.listen(0).unwrap();
        let mut queued = Vec::new();
        let refused = loop {
            match UnixStream::connect(&path).await {
                Ok(stream) => queued.push(stream),
                Err(e) => break e,
            }
            assert!(queued.len() < 16, "the queue never filled");
        };
        assert_eq!(refused.kind(), std::io::ErrorKind::WouldBlock);
        let state = probe(&file(pid, &pipe)).await;
        assert_eq!(state.status(), "inaccessible", "{state:?}");
        assert!(
            state.reason().unwrap().contains("could not be checked"),
            "{state:?}"
        );
        // Accepting makes room: the same socket is live.
        let _accepted = listener.accept().await.unwrap();
        assert_eq!(probe(&file(pid, &pipe)).await, Liveness::Live);
    }

    /// A pipe that is busy only until its server accepts, as a live bridge's
    /// is between two connections, is live: the probe tries again.
    #[cfg(windows)]
    #[tokio::test]
    async fn probes_a_briefly_busy_pipe_as_live() {
        use interprocess::local_socket::{Stream as SyncStream, prelude::*};
        let pid = std::process::id();
        let pipe = unique_pipe(pid);
        let listener = ListenerOptions::new()
            .name(socket_name(&pipe).unwrap())
            .create_sync()
            .unwrap();
        let holder = SyncStream::connect(socket_name(&pipe).unwrap()).unwrap();
        // Accepting takes the held instance and opens the next one.
        let accepting = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let first = listener.accept().unwrap();
            let second = listener.accept().unwrap();
            drop((first, second));
        });
        assert_eq!(probe(&file(pid, &pipe)).await, Liveness::Live);
        drop(holder);
        accepting.join().unwrap();
    }

    /// A Windows pipe whose only instance is taken answers busy: it exists,
    /// so it is not stale, but it could not be checked.
    #[cfg(windows)]
    fn busy_pipe(pid: u32) -> (String, impl Drop) {
        use interprocess::local_socket::{Stream as SyncStream, prelude::*};
        let pipe = unique_pipe(pid);
        let listener = ListenerOptions::new()
            .name(socket_name(&pipe).unwrap())
            .create_sync()
            .unwrap();
        let holder = SyncStream::connect(socket_name(&pipe).unwrap()).unwrap();
        (pipe, Box::new((holder, listener)))
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn probes_a_busy_pipe_as_inaccessible_by_the_deadline() {
        let pid = std::process::id();
        let (pipe, _busy) = busy_pipe(pid);
        let started = Instant::now();
        let state = probe(&file(pid, &pipe)).await;
        assert_eq!(state.status(), "inaccessible", "{state:?}");
        // Retried until the deadline, then reported as busy.
        assert!(
            state.reason().unwrap().contains("could not be checked"),
            "{state:?}"
        );
        assert!(
            started.elapsed() < PROBE_WAIT + SLACK,
            "{:?}",
            started.elapsed()
        );
    }

    /// Every record is probed against one deadline, in its own order.
    #[tokio::test]
    async fn probes_all_records_at_once_in_order() {
        let pid = std::process::id();
        let live = unique_pipe(pid);
        let listener = ListenerOptions::new()
            .name(socket_name(&live).unwrap())
            .create_tokio()
            .unwrap();
        let accepting = tokio::spawn(async move {
            use interprocess::local_socket::traits::tokio::Listener as _;
            while let Ok(stream) = listener.accept().await {
                drop(stream);
            }
        });
        let found = vec![
            file(pid, &unique_pipe(pid)),
            file(pid, &live),
            file(pid, &unique_pipe(pid + 1)),
        ];
        let expected = vec!["stale", "live", "inaccessible"];
        // Busy pipes exist only on Windows; shadowing keeps the lists
        // immutable elsewhere.
        #[cfg(windows)]
        let busy: Vec<_> = (0..3).map(|_| busy_pipe(pid)).collect();
        #[cfg(windows)]
        let (found, expected) = {
            let (mut found, mut expected) = (found, expected);
            for (pipe, _) in &busy {
                found.push(file(pid, pipe));
                expected.push("inaccessible");
            }
            (found, expected)
        };
        let started = Instant::now();
        let states = probe_all(&found, started + PROBE_WAIT).await;
        let took = started.elapsed();
        let got: Vec<_> = states.iter().map(|s| s.status()).collect();
        assert_eq!(got, expected, "{states:?}");
        // Busy pipes take the whole wait, but only once for all of them.
        assert!(took < PROBE_WAIT + SLACK, "{took:?}");
        accepting.abort();
    }
}
